# 10 — Replay 与 Backfill

本章详解三类跨流程的"修补 / 实验"机制：`replay` / `backfill` / `rebuild-report`。

这三个子命令是 W6+ 引入的"回放与产物治理"骨架（见 W6 handoff），目的是让线上已发生的
错误、产物丢失、prompt 升级都能在不破坏既有数据的前提下重做。

## 1. 边界

本章覆盖：
- 三个子命令的语义边界、相互区别
- `raw_artifacts` 的留档策略（retention policy × stage）
- `replay --kind ∈ {feed, html, ai}` 的输入输出
- `backfill --target ∈ {extract, ai}` 的状态机影响
- `rebuild-report` 的"按 publish_record 字节相等重建"保证

**不覆盖**：
- 各 stage 的内部状态机 → [./08-state-machines.md](./08-state-machines.md)
- `reindex`（版本化规则升级，不属"重做线上"范畴）→ [./05-storage.md](./05-storage.md) §8
- raw_artifacts 表 schema → [./05-storage.md](./05-storage.md) §9
- prompt_version / output_schema_version 语义 → [./03-ai.md](./03-ai.md) §3.2

## 2. 三机制的分工

| 机制 | 输入 | 副作用 | 用途 |
|---|---|---|---|
| `replay` | 单个 `raw_artifacts` 行 | **无**（dry-run 形式） | 离线复现一次解析 / 抓取 / AI 调用 |
| `backfill` | 时间窗口 + 目标段 | 重置状态机让相应阶段重跑 | 重做曾失败的 extract / 重跑新 prompt |
| `rebuild-report` | 单个 `publish_records.id` | 仅重新渲染 + 写本地/远端 | 渲染模板修复后字节相等重建 |

三者**互不替代**：
- `replay` 不写入业务表，只回答"如果重来一次，会得到什么"
- `backfill` 写入业务表（重置状态、插入 ai 任务），但不绕过状态机
- `rebuild-report` 写文件，不动 `publish_records` 行本身（snapshot 仍冻结）

## 3. raw_artifacts 留档策略

入口：[`crates/runtime/src/artifact.rs::ArtifactWriter`](../../crates/runtime/src/artifact.rs)。

`[artifact].retention_policy` 有五档，作用于 ingest / extract 的原文；AI 原始响应是有意的例外：

| policy | `feed_payload`（ingest）/ `html_payload`（extract） | `ai_raw_response`（ai-run） |
|---|---|---|
| `always` | 每次抓取都写 | 每次模型尝试都写 |
| `on_failure` | 仅失败时写：feed 解析失败；正文无策略提取成功（retryable 错误、summary fallback 或永久失败） | 同上（始终写） |
| `sampled` | 按 `sample_rate` 随机写 | 始终写 |
| `debug_only` | 保留兼容值，尚未实现；不写，validate-config 会告警 | 始终写 |
| `off` | 不写 | 始终写 |

`always` / `sampled` 在解析前（ingest）或策略链前（extract）就决定并写入，解析器在不可信输入上 panic
时原文仍在；只有 `on_failure` 等到结果出来再写（`ArtifactWriter::waits_for_outcome`）。正文提取成功
或 fallback 时，写入的 html artifact id 记入 `articles.body_html_artifact_id`。AI 原始响应不受策略控制：replay 与
`article_ai_results.raw_response_artifact_id` 依赖它，体积由 `ttl_days` 清理约束
（见 [../map/architecture-diff.md](../map/architecture-diff.md) D-007）。

写入位置：当前全部存入 `raw_artifacts.inline_body`（SQLite BLOB / PostgreSQL BYTEA）。
`inline_threshold_bytes` / `file_storage_dir` 是保留字段，没有 threshold 分流或文件写入实现。
`replay` 仅支持 inline；手工导入的 file-backed 行仍明确拒绝，不由 TTL 清理删除文件或元数据。
配置警告的权威列表见 [06-config.md](./06-config.md#独立能力与保留字段2026-09-10)。

生命周期：

- `ttl_days > 0` 在写入/upsert 时计算新的 `expires_at`；`ttl_days=0` 写 `NULL`，永久保留。
  修改配置不会追溯改写已有行的期限；`off` 只停止新增留档，已有到期记录仍会清理。
- ingest 与 AI process 启动、领取任务前各调用一次 `purge_expired(now, batch_size)`，固定一批 500 条。
  无后台 GC，无循环排空；没有相关运行时不会推进清理，积压可能需要多次运行。
- 只删除到期的 inline 行，按 `expires_at` 最旧优先（相同期限不保证顺序，直接使用既有到期索引）；期限严格早于当前 UTC 秒，
  SQLite 数值时间复核防止不同小数精度造成提前删除，临界记录允许延后。
- SQLite 单语句原子删除；PG 锁定候选并 `SKIP LOCKED`，并发 upsert/cleanup 不复用陈旧候选集。
  `NULL`、未来期限及 file-backed 行保留；续期后的行不删除。
  PG 清理事务局部设置 1 秒 lock timeout、5 秒 statement timeout，覆盖外键置空的引用行锁等待；
  超时回滚本批，后续运行可重试，不修改连接池的长期设置。
- 现有 `ON DELETE SET NULL` 只清空 `articles.body_html_artifact_id` 和
  `article_ai_results.raw_response_artifact_id`；业务行、已解析正文/摘要和报告快照不删除。
  过期原文将无法 replay，这是 TTL 的预期结果。
- 删除条数有界不等于耗时严格 `O(batch)`：还包括索引访问、payload 页回收与受影响引用数 R。
  `0005_artifact_reference_indexes` 为两个引用列添加索引，避免每删一条 artifact 都扫描整张业务表。
  新旧迁移的 up/down 文件保持双方言配对；旧 0001–0004 不修改。升级显式 `migrate run/check`；
  降级到仅识别 0001–0004 的二进制前，先用 SQLx migration undo 撤销 0005 及记录。
- 清理失败只记 warning，后续流程继续；删除非零时写 `artifacts_purged` 事件，count 为实际删除行数。
  零删除静默。清理不会自动执行 VACUUM，也不保证 SQLite 文件立刻缩小。

## 4. `replay` 子命令

入口：[`crates/cli/src/commands/replay.rs`](../../crates/cli/src/commands/replay.rs)（参数、装配与渲染）→
`ReplayFlow`（[`crates/runtime/src/flows/replay.rs`](../../crates/runtime/src/flows/replay.rs)，只读）→
`ReplayProjectionRepository`（[`crates/storage/src/repo/replay.rs`](../../crates/storage/src/repo/replay.rs)）。
CLI 不直接发 SQL。flow 唯一的存储依赖是这个只读 trait：artifact 查询（`artifact_by_id` / `artifact_by_key`，内部复用
`RawArtifactRepo` 的 SQL）与 HTML projection 都在其上，不再拿到带 `upsert_inline` / `purge_expired` 的写接口；
工厂在只读连接上装配它，不再构造 replay 不用的 article / feed-entry repo（R3-20）。

```bash
rss-ai-news replay --kind ai     --id 12345
rss-ai-news replay --kind html   --key entry-key-...
rss-ai-news replay --kind feed   --id 678
```

三种 kind 行为：

| kind | 解析路径 | 输出 |
|---|---|---|
| `feed` | `rss_ai_news_feed::parse_feed_with_charset(bytes, detect_feed_kind(bytes), charset)`：artifact 不记来源的 kind，按内容判断（DR-S5b，JSON 不转码）；`charset` 读自 artifact 的 `content_encoding`（见下，只对 XML 生效） | `parsed = { "entry_count": N, "entries": [{ "uid", "title", "link" }, …] }`（前 5 条，`REPLAY_FEED_SAMPLE_LIMIT`） |
| `html` | 线上同一条策略链：`extractor.strategy_order` 启用的 HTML 策略（当前只有 Readability），由 `context_factory::configured_html_strategies` 为 extract 与 replay 共同构造；base URI 见下 | 抽取出的 title / word_count / content_quality / body_preview，以及所用 `base_uri` |
| `ai` | `rss_ai_news_ai::parse_response(raw)` | 解析后的 `ParsedResponse`（含 schema 校验） |

副作用：**无**。`replay` 以只读连接打开数据库，不写任何表，在内存中重做，打印 `ReplayCommandSummary`（pretty 或 JSON，
顶层字段 `kind` / `artifact_id` / `artifact_key` / `byte_size` / `parsed` / `diff`）。读取范围：`raw_artifacts`；`html`
另经只读 projection（`ReplayProjectionRepository`）用**同一条**查询读该 artifact key 对应的 `feed_entries` 行（取 base URI 与
`title_raw`）并 `LEFT JOIN` 它指向的 `articles` 行：artifact key 能解析为整数（feed entry id）时，`html` replay **总是**读这两张
表，不带 `--diff` 也一样；
`--diff` 只决定是否输出与该文章的差异（R3G-S19）。因此执行普通 `html` replay 的数据库角色需要 `feed_entries` 与 `articles`
两张表的读权限。`feed` / `ai` 不读业务表（R3-19）。

`--id` 直查 `raw_artifacts.id`，`--key` 走 `(kind, key)` 联合索引。两者必给其一，
否则 CLI 报 `replay requires either --id or --key`。

`html` 的策略（R3-6，2026-11-22）：按顺序取第一个抽取成功的策略，全部失败报最后一个策略的错误（只配 Readability 时
即其结果）。`strategy_order = ["summary_fallback"]` 是合法配置，此时线上抽取根本不解析 HTML（直接用 feed 摘要），
replay 因此不换用别的策略解析，而是在读取任何 artifact 之前返回契约错误 `REPLAY_HTML_NO_STRATEGY`
（`RuntimeError::Config`，exit 1），提示加回 `"readability"`。`feed` / `ai` 不受策略配置影响。

`html` 的字符集：与线上 `run_strategy_chain` 相同，先用 `decode_html` 把留档的原始字节解码成 UTF-8 再交给策略。artifact
不保存响应的 Content-Type，所以 replay 只能按 BOM → `<meta charset>` / http-equiv 预扫描 → UTF-8 判定；只在 HTTP 头里声明
charset 的非 UTF-8 页面在 replay 中可能解码失败或与线上不同（已知限制）。锁定测试：
`flows::replay::tests::html_replay_decodes_a_meta_declared_gbk_page`（meta 声明 GBK 的页面标题解码为中文）。

`feed` 的字符集（DR-S5，2026-11-24）：ingest 把响应 `Content-Type` 里识别出的 charset 记在 `raw_artifacts.content_encoding`
（`charset=<规范名>`，例如 `charset=GBK`），replay 用它按与线上相同的 RFC 7303 先后（BOM → 该 charset → XML 声明 → UTF-8）
解码留档字节。没有可用 header charset 的 payload 与 DR-S5 之前写入的 artifact 是旧值 `utf-8`，不当作 charset，replay 按
BOM → 声明 → UTF-8，与当时线上一致（只在 header 里声明 charset 的旧 artifact 仍可能与线上不同）。锁定测试：
`flows::replay::tests::feed_replay_decodes_by_the_recorded_transport_charset`。

`html` 的标题回退（R3-18）：策略在页面没有标题时用 `task.title_raw`。有对应 feed entry 时 replay 传该 entry 的
`title_raw`（线上抽取传的就是它），否则传占位 `(replay)`（`REPLAY_PLACEHOLDER_TITLE`）；只读 projection 一并返回该列。

`html` 的 base URI：`html_payload` 的 artifact key 是 feed entry id，replay 用该 entry 的
`normalized_link`（线上抽取开始抓取的链接）作为传给策略的 `final_url` 与 `task.normalized_link`；
key 不是数字或对应 entry 不存在时用占位符 `about:blank`（`REPLAY_PLACEHOLDER_BASE_URI`，合法 URL 但不能作 base，
相对链接因此保持相对，不编造主机）。线上抽取用的是重定向后的最终 URL，replay 没有留存它，所以发生过重定向时两者
可能不同。当前 readability-rust 0.1.0 只保存 base URI、不据此改写正文链接，可见影响是抽取结果的 `canonical_link`。

### 4.1 diff 字段

`--diff` 目前只对 `html` 实现：经 feed entry 的 `article_id` 找到文章（含指向更早文章的 content-dedup entry），
对比入库文章的 content hash 与字数，输出在
`ReplayCommandSummary.diff`，是"线上结果跟当下代码是否一致"的诊断点。`feed` / `ai` 返回
`{"supported": false, ...}`，不读取业务表。

## 5. `backfill` 子命令

入口：[`crates/cli/src/commands/backfill.rs`](../../crates/cli/src/commands/backfill.rs) →
`BackfillFlow`（[`crates/runtime/src/flows/backfill.rs`](../../crates/runtime/src/flows/backfill.rs)）。

```bash
rss-ai-news backfill --target extract --date-from 2026-05-01 --date-to 2026-05-10
rss-ai-news --category ai backfill --target ai --date-from 2026-05-01 \
    --prompt-version-tag exp-v2 --model gpt-4o --batch-size 50
```

三个入口的时间窗均按 UTC 日历日计算。SQLite 对 `CURRENT_TIMESTAMP`、UTC RFC3339 和带数字偏移的 RFC3339 共用 [backfill_window.rs](../../crates/storage/src/repo/backfill_window.rs)。先剥离小数再换算整秒，避免把午夜前的最后一微秒舍入到次日。PostgreSQL 使用原生 `TIMESTAMPTZ`。选择时间来自条目或文章的 `created_at`，与来源发布时间和发现窗口独立。

### 5.1 `--target extract`

调用 `feed_entry_repo.reset_failed_in_window(...)`：

- 范围：`created_at >= date_from 00:00 UTC` 且 `< date_to 次日 00:00 UTC`（两端日期都**含**，按 UTC 日历日）
  且当前 state = `failed`（`fallback_persisted` 不重置）
- 分类（DR-S7b，2026-11-24）：给了全局 `--category` 时只取该分类的条目（`feed_entries.source_id → feed_sources.category_key`，
  与 `--target ai` 的文章映射同源：文章经 `origin_feed_entry_id` 落到同一条目）；分类须已配置，否则报错。不给 `--category`
  时仍覆盖全部分类。计数（`examined`、`discovered_skipped`）与重置、遗留恢复都用同一条件
- 动作：state 重置回 `PendingFetch`，清理 `lease_*` 与 `attempt_count`
- 统计、失败重置、可选遗留恢复及剩余计数共享一个事务。步骤报错时本次队列写入一起回滚。重跑不会清空已回队条目的新进度。开库、配置版本和启动事件在事务之外。
- 不动 `Persisted` 行（已成功的不重做）
- 不写新 `articles`/`raw_artifacts`
- **旧版遗留的 `discovered` 行（DR-S4，2026-11-24）**：v0.1.0–v0.5.2 的这条 backfill 把 `failed` 重置成 `discovered`，
  而 extract claim（只认 `pending_fetch`）、lease 回收（只认 `fetching` / `extracting`）与本 backfill 都不认它，这些行
  升级后永远不会被消费；生产 INSERT 从 v0.1.0 起就显式写 `pending_fetch`，没有别的写入点。只有显式给出
  `--include-legacy-discovered`（`BackfillExtractOptions.include_legacy_discovered` / `ResetFailedFilter.include_legacy_discovered`）时，
  同一窗口内的 `discovered` 行才重置回 `pending_fetch`（Develata 2026-11-24 决定：例行的 extract backfill 不碰这些行，避免一次
  不带窗口的 backfill 把大量旧链接重新抓取并送进 AI）。恢复同样清 lease / 错误 / `attempt_count` / `next_attempt_at`，且只限 extract
  可以安全领取的行：
  `article_id IS NULL`、没有以它为 `origin_feed_entry_id` 的文章、`lease_owner IS NULL`、是该链接的 canonical 行
  （`link_dedup_shadow = FALSE`），且同 `link_hash` 的其它行都没有文章——既看其它行的 `article_id`，也看是否有文章以它为
  `origin_feed_entry_id`（DR-S4b：v0.10.4 先插文章、后回写条目，崩溃可能只留下后者）。其余 `discovered` 行（shadow、已有文章、持有 lease、
  同链接已入库）原样保留并计数，由运维人工判断。两方言同一谓词；与 `failed` 的重置一样受时间窗与 `--category` 约束

`BackfillExtractSummary { examined, reset, discovered_reset, discovered_skipped }` 返回审计计数：`reset` 为重置回
`pending_fetch` 的总数（`failed` + 恢复的 `discovered`），后两项为遗留 `discovered` 行的恢复数与窗内保留数
（CLI summary 的 `feed_entries_discovered_reset` / `feed_entries_discovered_skipped`）。不带 flag 时恢复数恒为 0，保留数为
窗内全部 `discovered` 行，pretty 输出提示可用 `--include-legacy-discovered` 恢复。
后续 `ingest` 或 `extract` run 会把这些 entry 重新走一遍状态机。

### 5.2 `--target ai`

迁移 `0014` 后，新实验在入队时保存可重建请求的输入。普通任务继续采用执行时的配置。旧版本的反例保留在[升级前调查](../reports/ai-backfill-2026-12-12.md)。

#### 创建与重入

1. 先选定分类。单分类可以省略 `--category`。模板与首选模型取分类生效值，显式非空 `--model` 优先。分类 `base_url` 优先于 `OPENAI_BASE_URL`。入队不调用模型，无需密钥。无有效 HTTP(S) 路由、标签为空白或去掉首尾空白后等于 `default` 时，CLI 在打开写库前拒绝。修复跳过状态走独立路径，无需路由。
2. 标签默认 `backfill-<unix-ts>`。恢复时显式复用原标签，避免跨秒产生新版本。版本与实验定义在同一事务创建，`kind='prompt'`、`status='pending'`，空库也不抢占普通任务的 active。相同标签只接受同一 pending 版本、同一模板摘要、同一定义及摘要。说明文字和日期窗口不参与定义。遇到冲突退出 1，提示换标签或复原配置。此时尚未写入本次文章任务，开库迁移、配置和 schema 登记、运行事件有独立生命周期。
3. 时间窗按 §5.1 的 UTC 日历日，依据 `articles.created_at`。按 `articles.origin_feed_entry_id → feed_entries.source_id → feed_sources.category_key` 筛选非 retired 文章，跨分类去重条目不改变原文归属。按 ID 分页，每页 1 至 128 篇。已离开 persisted 且同身份任务存在时直接计冲突，避免重复传输正文和渲染。仍为 persisted 的行保留事务内对账。
4. 任务身份仍为 `(article_id, prompt_version, output_schema_version, model_id)`。每篇任务与输入一起写入。新建或已有 pending/running 任务时，同一事务把 persisted 推到 ai_pending。其余状态不回退。中途失败保留已提交的前缀。同定义重跑只补缺项，原任务保留首次输入，即使文章已修订。若要分析修订后的内容，使用新标签。

回执保留 `new_prompt_version_id`、`new_prompt_version_tag`、`model_id`、`articles_scanned`、`ai_tasks_inserted` 与 `ai_tasks_conflict`。`--repair-publish-skipped` 只用已有结果修复状态，见 [plan/03 §8.1](./03-ai.md)。

#### 输入、执行和结果

- `ai_backfill_definitions` 每个实验存一份定义，含分类、schema、渲染器版本、系统消息、模板、首选模型、规范化备用链、正文字符上限、生成参数以及最终请求地址的 SHA-256。定义中不保存明文服务地址或 API 密钥。
- `article_ai_results` 的 `input_origin='pinned'` 表示回填。`input_json` 包含文章和版本 ID、定义摘要、原始标题、按字符截断后的正文，以及链上各模型请求体的 SHA-256。定义和单篇输入另有各自的摘要。运行时重算并核对身份、模板、请求字节、服务地址与租约预算。密钥可轮换。执行时的分类门槛决定状态推进。
- 每次模型调用前，按任务 ID、领取次数和链内序号登记 `ai_backfill_attempts`，含模型、请求摘要和门槛。登记和校验在同一事务完成。等待数据库锁后重新核对所有者和截止时间，租约已失效则回滚本跳登记。固定回填要为整批原模型链的最坏请求预算另留 500 毫秒回写余量，配置的秒数刚好等于预算时暂停且不消耗该次领取。等待锁之后及提交后调用客户端之前，分别复核剩余时间至少覆盖本跳请求超时加 500 毫秒。租约仍有效但余量不足时登记 `not_sent`，提交后才发现不足或过期也写 `not_sent`，不发送该跳，返回租约丢失并等待原租约回收。余量是保守预留，不能消除进程暂停、长时间回写阻塞或远端结果未知的风险。网络调用期间不持有数据库锁。每一跳都要求租约仍有效，任务、分类、模板摘要及入队时固定的输入和定义与已验证的字节一致。同一模型序号的历次模型名和请求摘要必须相同。登记失败时不发送。首选已发后若备用登记被拒，保留之前的尝试，按原租约回收，不退还这次领取。应答后记录结果，超时、连接错误或丢失回执保留 `unknown`。日志写入失败按释放失败处理，原任务由过期租约回收。307 等重定向按 `http_status` 记录，客户端不会把正文再次 POST 到 Location。成功模型看 `effective_model_id`。请求摘要能复核客户端构造的字节，不能证明服务端执行、输出确定性或恰好一次投递。
- `live` 是新普通任务。只有输入列为空、无对应实验定义且没有回填尝试记录时才能按现场配置执行。`legacy` 表示迁移前来源未知，只有四元组 `(kind, version_tag, description, payload_sha256)` 精确等于 `(prompt, default, default prompt version, 0)` 且无固定输入、摘要、实验定义或回填尝试记录时，才视为内置普通版本。升级不推断旧模板，缺证据的非内置任务在处理时返回 `ai_input_blocked` 并保留原尝试次数。其余旧行、缺失或不一致的输入，以及地址或预算不匹配时暂停，详见[排障](../operations/troubleshooting.md#ai_input_blocked)。
- 定义、截断正文和尝试记录随业务数据保存，会增加存储占用，不受 `raw_artifacts` 的 TTL 清理。删除任务会级联删除尝试记录。当前没有自动清理实验定义或处置无法恢复行的命令。降级会丢失证据，限制见[存储迁移](./05-storage.md)。

### 5.3 与 reindex 的边界

`reindex` 处理**升级算法导致的字段重算**（link_hash / content_hash / categories）；
`backfill` 处理**业务状态的重做**。两者底层都用 rule_versions，但 reindex 走 reindex_jobs
+ partial unique index 的 claim/lease 机制，backfill 不走。详见 [./05-storage.md](./05-storage.md) §8。

`--target categories` 还承担 `feed_sources` 的**整集对账**：配置里改名 / 删除 source 后，
ingest（per-source UPSERT）只会新建新行、留下旧 key 的孤儿行；归档孤儿由 categories
reindex 完成（`--dry-run` 先报 `archived: N`）。该生命周期约定见
[./06-config.md](./06-config.md) §7.1。

## 6. `rebuild-report` 子命令

入口：[`crates/cli/src/commands/rebuild_report.rs`](../../crates/cli/src/commands/rebuild_report.rs) →
`RebuildReportFlow`（[`crates/runtime/src/flows/rebuild_report.rs`](../../crates/runtime/src/flows/rebuild_report.rs)）。

```bash
rss-ai-news rebuild-report --publish-id 42
rss-ai-news rebuild-report --publish-id 42 --output /tmp/report.md
rss-ai-news --category ai rebuild-report --date 2026-05-01
```

行为：
1. 读 `publish_records` 行（含冻结的 `snapshot_*` 字段）
2. 用当前模板（`[publish.template]` + 分类 override）+ snapshot 重新渲染 Markdown
3. 无 `--output` 时 Markdown 原样输出到 stdout（JSON 模式放入 `summary.markdown`）；有 `--output`
   时写该文件。不写 `local_output_dir`，不推 GitHub
4. **不**修改 `publish_records` 行本身（snapshot 仍冻结）

字节相等保证：
- 若模板未变 → 重建结果与原文件 byte-for-byte 一致
- 若模板已变 → 字节差异即为模板变更影响范围，可作为模板修复的回归依据

详见 [./04-publish.md](./04-publish.md) §冻结快照 与
[../adr/0003-publish-snapshot-immutable.md](../adr/0003-publish-snapshot-immutable.md)。

## 7. 失败语义

exit code 只有 0 / 1 / 2 / 78（`crates/cli/src/exit_code.rs`），此前表里的 3 不存在（R3-19）。`rebuild-report` 不推 GitHub
（见 §6），所以不存在 422 lost-update 行。

| 场景 | exit code | 行为 |
|---|---|---|
| `replay` 既无 `--id` 也无 `--key` | 1 | `replay requires either --id or --key`，在打开数据库之前报出 |
| `replay` artifact 找不到（含 `--id` 命中其他 kind） | 1 | `CliError::ReplayArtifactNotFound` |
| `replay` 找到但 inline_body 为空（文件后端） | 1 | `"file-backed artifacts not supported in W9c replay"` |
| `replay --kind html` 但 `strategy_order` 无 HTML 策略 | 1 | `REPLAY_HTML_NO_STRATEGY` |
| `backfill --target ai` 范围内无候选 | 0 | `articles_scanned=0`，正常退出 |
| `backfill` DB 写失败 | 1 | 透传 `RuntimeError::Storage` |
| `rebuild-report` publish_record 不存在 | 1 | `CliError::PublishRecordNotFound` |

exit code 详表见 [./11-error-and-recovery.md](./11-error-and-recovery.md)。

## 8. 当前实现入口

| 内容 | 路径 |
|---|---|
| replay CLI | [`crates/cli/src/commands/replay.rs`](../../crates/cli/src/commands/replay.rs) |
| replay Flow | [`crates/runtime/src/flows/replay.rs`](../../crates/runtime/src/flows/replay.rs) |
| replay 只读 projection | [`crates/storage/src/repo/replay.rs`](../../crates/storage/src/repo/replay.rs) |
| backfill CLI | [`crates/cli/src/commands/backfill.rs`](../../crates/cli/src/commands/backfill.rs) |
| backfill Flow | [`crates/runtime/src/flows/backfill.rs`](../../crates/runtime/src/flows/backfill.rs) |
| rebuild-report CLI | [`crates/cli/src/commands/rebuild_report.rs`](../../crates/cli/src/commands/rebuild_report.rs) |
| rebuild-report Flow | [`crates/runtime/src/flows/rebuild_report.rs`](../../crates/runtime/src/flows/rebuild_report.rs) |
| ArtifactWriter | [`crates/runtime/src/artifact.rs`](../../crates/runtime/src/artifact.rs) |
| raw_artifacts repo | [`crates/storage/src/repo/raw_artifact.rs`](../../crates/storage/src/repo/raw_artifact.rs) |
| Feed parser | [`crates/feed/src/lib.rs`](../../crates/feed/src/lib.rs) |
| AI response parser | [`crates/ai/src/lib.rs`](../../crates/ai/src/lib.rs) |
| Readability / Fallback 策略链 | [`crates/extractor/src/strategy.rs`](../../crates/extractor/src/strategy.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。

## 筛稿后的回填

启用 [Jev 筛稿](./18-typed-decision.md#9-正式筛稿) 时，首个 AI 回填任务依照同一规则读取已有判断。保持离线，不请求 Jev。预算为 0 时缺判断的稿件也会应用不确定策略。已拦截的文章不会因删除路由或普通回填而自动放行。

`rss-ai-news -C ai backfill --target ai --rescreened-only --prompt-version-tag reviewed-01` 只放行本分类、日期范围内有强制跳过证据、仍为 `publish_skipped` 且尚无 AI 行的文章。状态复核、固定输入、推进到 `ai_pending` 同事务。禁止与 `--repair-publish-skipped` 共用，拒绝 extract。历史筛选结论不改写。该命令不会把已发布稿件退回队列。
