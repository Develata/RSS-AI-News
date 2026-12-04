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

### 5.1 `--target extract`

调用 `feed_entry_repo.reset_failed_in_window(...)`：

- 范围：`created_at >= date_from 00:00 UTC` 且 `< date_to 次日 00:00 UTC`（两端日期都**含**，按 UTC 日历日）
  且当前 state = `failed`（`fallback_persisted` 不重置）
- 分类（DR-S7b，2026-11-24）：给了全局 `--category` 时只取该分类的条目（`feed_entries.source_id → feed_sources.category_key`，
  与 `--target ai` 的文章映射同源：文章经 `origin_feed_entry_id` 落到同一条目）；分类须已配置，否则报错。不给 `--category`
  时仍覆盖全部分类。计数（`examined`、`discovered_skipped`）与重置、遗留恢复都用同一条件
- 动作：state 重置回 `PendingFetch`，清理 `lease_*` 与 `attempt_count`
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

步骤（`flows/backfill.rs::ai`）：

1. **选分类**：全局 `--category`；只配置一个分类时可省略，多个分类时必须给出。
2. **prompt 版本行**：`rule_versions.get_or_create(kind='prompt', tag, description, sha)`。tag 默认
   `backfill-<unix-ts>`；sha 由所选分类的生效模板（省略 / 空串 = 内置默认模板）派生，不含 model。
   已有 active 的 `prompt` 行时新行为 `pending`，backfill 不激活它；同 tag 已存在则复用。
3. **扫描**：窗内（`created_at`，与 §5.1 相同的 UTC 日历日窗口，两端日期都含）**所选分类**的非 `retired` article，
   按 id 分页。文章按来源条目归属分类（`articles.origin_feed_entry_id → feed_entries.source_id → feed_sources.category_key`，与 AI claim
   同一映射；其它分类被 dedup 到该文章上的条目不算）。2026-11-24 前不按分类过滤（DR-S7），与 CLI 契约
   「`--category` 仅处理该分类」不符；现按 CLI 契约收窄。
4. **插入**：每篇插入 `pending` 的 `article_ai_results`（新 prompt_version、当前 v1 schema、
   `model_id = --model` 或全局 `[ai].model`）；`(article_id, prompt_version, output_schema_version, model_id)`
   冲突跳过并计数。同一事务内，仍为 `persisted` 的 article 推进到 `ai_pending`（新插入，或冲突的
   已有行为 `pending` / `running` 时），使该任务成功后能推进 article（成功 release 只推进
   `ai_pending` / `ai_done`）；其它状态（`ai_done`、`ready_for_publish`、`published` 等）不改。
   2026-11-21 前的实现不改 article 状态，留在 `persisted` 的 article 会占住 task_gen 的扫描窗口（C3）；
   这类存量由 ai-run task_gen 的冲突对账收敛（[./03-ai.md](./03-ai.md) §5.1）。

返回 `BackfillAiSummary { new_prompt_version_id, articles_scanned, ai_tasks_inserted, ai_tasks_conflict }`。

`--repair-publish-skipped` 是 `--target ai` 的另一种模式：不执行上面的步骤 2–4，只按已有结果修复所选分类、窗内的历史
`publish_skipped` 文章，见 [./03-ai.md](./03-ai.md) §8.1（DR-S6b）。

后续该分类的 `ai-run` 按 `feed_sources.category_key` claim 这些行，使用该分类**当前**的模板
与凭证，链首模型为行内 `model_id`。不覆盖已有结果；成功后推进处于 `ai_pending` / `ai_done` 的 article，
以及原结果已把它过滤成 `publish_skipped`、而本次是保留结果的 article（只向上，DR-S6，见 [./03-ai.md](./03-ai.md) §5.3）；
已就绪、已发布与 retired 的文章不回退。

**已知限制（2026-10-16 登记，生产未使用，暂不修复）**：
- `model_id` 取全局模型而非分类有效模型：自带 `base_url` / 模型的分类会用全局模型名调用
  自己的 endpoint，可能触发 `ModelUnavailable` 后走该分类的 fallback 链。
- 版本行描述的模板（sha）未必等于 ai-run 实际使用的模板。

分类过滤已在 2026-11-24 补上（DR-S7，见上文步骤 3）；需要用于生产前，仍先补模型来源与版本语义的设计说明再改实现。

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
