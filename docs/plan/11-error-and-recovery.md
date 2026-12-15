# 11 — 错误模型 + 失败路径 + 恢复机制

本章是宪法 §5（失败 → 观测 → 验证内建）的实现级契约。说明：
1. 三层错误枚举
2. 错误元信息接口（retryability / error_kind / 用户面板）
3. 失败路径与重试边界
4. exit code 速查
5. "绝不静默吞错"三层 enforcement

状态机失败分支的详细 transition 表在 [./08-state-machines.md](./08-state-machines.md)。本章
不重复，只讲错误模型与跨能力的恢复机制。

## 1. 三层错误枚举

错误按调用层分层。下层不依赖上层。

```text
能力执行层（各 crate 内部）
├── FeedError        (crates/feed)
├── ExtractorError   (crates/extractor)
├── AiError          (crates/ai)
├── StorageError     (crates/storage)
├── PublishError     (crates/publish)
└── ReportError      (crates/report)

流程协调层（crates/runtime）
└── RuntimeError
    ├── Feed(FeedError)
    ├── Extractor(ExtractorError)
    ├── Ai(AiError)
    ├── Storage(StorageError)
    ├── Publish(PublishError)
    ├── Report(ReportError)
    ├── LeaseConflict { table, id, expected_owner }
    └── Cancelled

交互层（crates/cli + binary）
└── AppError
    ├── Config(ConfigError)
    ├── Runtime(RuntimeError)
    └── Io(std::io::Error)
```

### 1.1 不允许的跨层包装

- 能力层错误**不**包装上层错误（避免循环依赖）
- 流程层错误**不**直接持有 CLI 错误
- 不允许用 `Box<dyn Error>` 抹平类型（违反"显式错误"原则）

实现策略：每层 crate 用 `thiserror` 派生自己的 enum；上层用 `#[from]` 自动转换。

## 2. 错误元信息接口

每层底层错误必须实现：

```rust
trait ClassifiedError {
    fn is_retryable(&self) -> bool;
    fn error_kind(&self) -> &str;       // 存入 last_error_kind 列
    fn display_user(&self) -> String;   // CLI 用户可读
}
```

字段约定：
- `is_retryable()` — runtime 用它决定状态转移目标（回 pending vs 转 failed）
- `error_kind()` — 短字符串（如 `"http_timeout"` / `"parse_failed"`），写入数据库 `last_error_kind`
  列，便于聚合分析
- `display_user()` — 用户友好的简短消息，不暴露内部路径
- 不再有 `display_debug()`（2026-11-16 删除：9 个实现从未被调用）；调试详情走各 enum 的 `Debug` 与日志

## 3. 失败路径分类

按对象/状态机分类，详细 transition 见 [./08-state-machines.md](./08-state-machines.md)。

| 失败发生位置 | 持久化字段 | 状态变化 |
|---|---|---|
| feed 抓取 | `feed_entries.last_error*` | `Fetching → PendingFetch`（retry）/ `Failed`（exhausted） |
| 正文提取 | `feed_entries.last_error*` | 同上；fallback 命中时转 `FallbackPersisted`；article 写入 / 摘要回读的存储错误按 `StorageError::is_retryable()` 同样分流（不再一律 `Failed`） |
| AI 调用 | `article_ai_results.last_error*` | `Running → Pending`（retry）/ `PermanentFailed`（exhausted） |
| 本地落盘 | `publish_records.last_error*` | retryable 回原态重试 / 耗尽或永久 → `Failed` |
| GitHub 推送 | `publish_records.last_error*` | 按 `PublishError::is_retryable()`：409、5xx / 传输失败、远端超时 → 保持 `StoredLocal` 并计本阶段预算（耗尽 → `Failed`；歧义写入先只读核对 HEAD，核对未完成 → `RemoteWriteUnverified`：保态、退还 claim、不转 `Failed`）；限流（期限在未来时写入 `next_attempt_at`，已到 / 已过时不写）→ 保态、退还 claim、不计预算（R3F-S12，R4-4）；422 non-fast-forward 在同一次尝试内重试一次，第二次 422 及其它 4xx、认证失败、目标漂移、超大成功响应 → 直接 `Failed`；候选集合未清空时（批量、恢复中的记录）为 failed-unknown，文章在 settle 判定前继续被持有（R6，ADR 0012 §3）。完整表见 [plan/04 §7](./04-publish.md) |
| Reindex 批次 | `reindex_jobs.last_error*` | `Running → Pending`（retry）/ `Failed`（exhausted） |

`articles` 表**不**承载 `last_error*` 列。错误归属规则见 [./08-state-machines.md §4.2](./08-state-machines.md)。

## 4. retry 预算

每个 lease 状态机有独立预算，超限即转终态（FeedEntry/Publish → `failed`，AiResult →
`permanent_failed`）。配置项：

| 状态机 | 配置 | 默认 |
|---|---|---|
| FeedEntry | `retry.feed_entry_max_attempts` | 5 |
| AiResult | `retry.ai_max_attempts` | 3 |
| Publish | `retry.publish_max_attempts` | 5 |

Reindex 无预算（claim 不过滤 attempt_count，失败 `mark_failed` 直转终态）。
耗尽转终态的执行点（release 折叠 + 兜底 sweep）见
[./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md)。
详细 schema 见 [./06-config.md](./06-config.md)。

### 4.1 attempt_count 的契约

- claim 时递增：`UPDATE ... SET state='running', attempt_count = attempt_count + 1`
- 成功时**不**清零
- 失败时**不**改值（已在 claim 时递增）
- reclaim（lease 过期）时**不**改值
- 这样保证：worker 崩溃 / lease 过期不会刷预算，预算严格反映尝试次数
- **例外（仅 Publish，均不是一次发布尝试，两个计数都退）**：freeze 选不到候选（`SnapshotEmpty`，`release_empty_snapshot`，
  记录回 `pending`）——否则同日反复空跑会耗尽预算、被 sweep 转 `failed`；freeze 输掉文章归属竞争（`release_freeze_conflict`）；
  store_local / remote 写前发现存量重复归属的败方（`release_ownership_conflict`，保持阶段态，R1-P-B1）；远端写入歧义且只读核对
  未完成（`remote_write_unverified`，R3F-B2；远端已有、回执落库失败同此，R5-1）与所有限流（R3F-S12，R4-4）——二者用 `release_deferred_retry`（保持阶段态，
  同时写 / 清 `next_attempt_at`）。按 ID freeze 遇分类不符（`category_mismatch`）自 R3F-S15 起在 claim 的 SQL 中即被排除，
  记录根本不被领取，无需退还。见 [./08-state-machines.md](./08-state-machines.md) §6.1

**Publish 按阶段计预算（2026-11-21，migration 0008，[ADR 0012](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md)）**：
publish_records 有两个计数。`attempt_count` 仍按上述契约累计（审计用，成功不清零）；
`stage_attempt_count` 是当前阶段的预算：每次 claim 与 `attempt_count` 一起 +1，**每次阶段推进成功**
（freeze / render / store_local / remote 的 advance）清零。claim 过滤、retryable release 折叠与耗尽 sweep
都用 `stage_attempt_count` 对比 `retry.publish_max_attempts`。因此 `publish_max_attempts = N` 表示
"每个阶段最多 N 次尝试"，`N = 1` 的无故障运行也能走完四个阶段；旧的"四阶段共享预算"不再成立。
0008 之前的行迁移后 `stage_attempt_count = 0`（当前阶段重新拿到完整预算；终态行不受影响）。

**限流等待（2026-11-22，R1-P-S12 / R3F-S12）**：远端 `GitHubRateLimit` 的 release 同时写 `next_attempt_at`
（GitHub 给的适用期限中最晚的重试时刻，钳制到 1 小时内），claim 在此之前不领取该记录（不耗预算、不发请求）；
限流尝试本身不计阶段预算（退还 claim、保持阶段态），期限已到 / 已过时不写等待（R4-4）；
任一阶段推进或非限流的 retryable release 清空它。见 ADR 0012 §3a。

## 5. exit code 速查

CLI 退出码由 [`crates/cli/src/exit_code.rs`](../../crates/cli/src/exit_code.rs) 的 `ExitCode` enum 决定。
当前实现仅 4 个值（最简单的可区分性原则；未来若需更细致再扩展）：

| Code | 变体 | 含义 |
|---:|---|---|
| `0` | `Success` | 全量成功；也含部分非致命跳过（如 `SnapshotEmpty` / 无候选） |
| `1` | `RuntimeError` | 业务 / 运行时错误（含 `RuntimeError::*`、阶段失败、`MigrateCheckPending`、`ReplayArtifactNotFound`、`PublishRecordNotFound` 等所有非配置类失败） |
| `2` | `UserError` | CLI 参数错（clap 解析失败 / 不合法 flag 组合 / `ReindexTargetRequired` 等） |
| `78` | `ConfigError` | 配置错（sysexits `EX_CONFIG`）—— 所有 `ConfigError` 包括 `validate-config` 失败、`AiRunWhileDisabled` 等 |

**阶段失败走 summary，不走 `Err`**：命令一旦产出 summary 就只输出一次（JSON 模式恰好一个文档），
退出码由 `CommandSummary::exit_code()` 给出，`status` 为 `success` / `fail`（doctor 为 `ok` / `warn` / `fail`），
失败明细进 `errors[]`。规则：

- `publish` / `publish-all`：每个阶段带 `verdict`。`ok`；`skipped`（`SnapshotEmpty`、`NothingToClaim`、
  `Conflicted`——无可发布内容，或记录被其他 worker 持有 / 已推进，下次调度接手）→ exit 0；
  `failed`（`Failed`、`ArticleConflict`、`MissingTarget`、`ScreeningPending`）→ exit 1。
  [ScreeningPending](./04-publish.md#21-候选选取) 保留未冻结的记录，处理筛稿与 AI 队列后重试原报告日。已知缺口：record 绑定 claim 时
  `NothingToClaim` 也可能表示重试预算耗尽，由 sweep 转 `failed` 后下一次运行以 `PublishConflict` 报出；
  或表示记录仍在限流等待期（`next_attempt_at` 未到），等待期过后的运行照常续跑。
- `publish-all`：分类级 init 失败或已终态 `failed` 记录（`conflict` 阶段）只记入该分类 summary（exit 1），
  其他分类与已就绪的远端 batch 照常执行。单分类 `publish` 遇终态记录仍直接报 `PublishConflict`。
- `ingest` / `ai-run`：自身存储失败（entry 插入、source 行、claim / 候选查询、pending 行插入）→ exit 1；
  远端 feed / 网络 / 解析与单篇文章的业务失败只计数（由状态机或下次运行重试），不改变退出码。
- `reindex --abort <id>`：job 不存在 → exit 1；已终态 job → 幂等成功。
- `rebuild-report` 未给 `--output`：pretty 模式 stdout 只有 Markdown 正文（可直接重定向为 `.md`），
  JSON 模式正文放在 `summary.markdown`。
- `doctor`：任一 check `Fail` 或 `--deep` 不变量违规 → exit 1。
- `run`：子阶段的 `Err` 与子阶段 summary 的非零退出码都记入 `stage_failures`，取最严重者。启动时只做
  结构校验，环境 / 凭证检查归各阶段，因此单个分类缺凭证不会阻断其他阶段。ingest 失败（preflight，例如
  source 用了 RSSHub 占位符但缺 `RSSHUB_BASE_URL`，或 `RSSHUB_BASE_URL` 已设置但展开后不是合法 URL；或 ingest 本身返回 `Err`）只记为 ingest 阶段失败，
  ai-run 与 publish 仍在已入库的数据上执行（例如此前已 `stored_local` 的报告照常推进），退出码仍反映 ingest
  失败。只有阶段自身的前提不满足才跳过该阶段：数据库无法打开 / 迁移时（记在 `ingest` 阶段名下）所有阶段都跳过，
  `ai_run_skip_reason = "database unavailable"`。
- `ingest` 的 source 状态写回（成功、304、失败记录）失败同样计为存储失败，该 source 不再报告成功；写回命中 0 行
  （`Ok(false)`）与 upsert 后回读不到行都按 `StorageError::Integrity`（`integrity`）计为该 source 的存储失败，不 panic。
- `ingest` 的 extract 阶段：单篇条目路径上的自身存储失败（article 写入、摘要回读、release 本身报错）计入
  `extract_storage_failed` → exit 1（即使该行已按 retryable 冷却回队）。owner guard 落空（lease 已被并发 run
  reclaim）计入 `extract_lease_lost`，只报告不改变退出码；两者都不再报告为 `permanent_failed` / `retryable_failed`，
  也不写 `entry_permanent_failed` 事件——只有已落库的转移才被报告（2026-11-21）。

特殊行为：
- `migrate run` / `validate-config` / 任何 `ConfigError` → exit 78（CI / Docker scheduler 据此区分"配置问题"vs"业务问题"）
- `reindex --dry-run` 即使数据有不一致也返 0（仅打印 plan，不写库）
- `doctor` 任一 `Fail` outcome → summary `status=fail` → exit 1（仅 `Warn` / `Ok` → exit 0）
- `replay` 找不到 artifact → `ReplayArtifactNotFound` → exit 1
- `rebuild-report` 找不到 publish_record → `PublishRecordNotFound` → exit 1

> 注：早期蓝图曾设想 sysexits 全集（64 / 65 / 74 等），最终落地收敛到 4 个值以简化 CI / scheduler 适配；
> 详见 [`crates/cli/src/exit_code.rs`](../../crates/cli/src/exit_code.rs) 与
> [`crates/cli/src/error.rs::exit_code()`](../../crates/cli/src/error.rs)。
> 运维侧速查表见 [../operations/cli-reference.md](../operations/cli-reference.md) §Exit Code。

## 6. "绝不静默吞错" 三层 enforcement

宪法 §5.3 的硬约束。三层防御：

### 6.1 编译期（workspace lint）

`Cargo.toml` 根 `[workspace.lints]` 配置：

```toml
[workspace.lints.rust]
unused_must_use = "deny"

[workspace.lints.clippy]
let_underscore_must_use = "deny"
let_underscore_future = "deny"
ok_expect = "warn"
ignored_unit_patterns = "warn"
```

任何 `let _ = fallible_call()` 或忽略 `Result` 都不编译过。

### 6.2 运行时（runtime swallow test）

每个 Flow 的 fallible 路径必须命中以下之一才允许退出：
- **emit**：tracing::error / tracing::warn
- **propagate**：return Err(...)
- **persist**：写入 `run_events` / `last_error*`

`crates/runtime/src/error.rs` 中的契约测试覆盖每个 Flow 的失败路径。

### 6.3 CI（ripgrep 扫描）

`.ci/check_swallowed_errors.sh` 扫描两种危险模式：

- 模式 A：`if let Ok(...) = ...`（忽略 Err 分支）
- 模式 B：`.ok();\s*$`（丢弃 Err 转 Option 后不用）

任一非空匹配 fail CI。豁免名单在 `.ci/swallowed-error-allowlist.txt`，每条豁免必须附理由。

## 7. 跨能力恢复机制

### 7.1 lease 过期回收

`fetching` / `extracting` / `running` / `running`（reindex）期间崩溃 → lease 过期后，
**下一次 flow 启动期**经 `reclaim_expired_leases` 回退到前置 `pending` 态，下轮 claim 重领；
预算已耗尽者由同时执行的 sweep 转终态。接线设计见
[./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md) §5，
lease 模型见 [./05-storage.md](./05-storage.md) §lease。

### 7.2 事务回滚

跨表写入（如 `articles` INSERT + `feed_entries` UPDATE）在同一事务。任一失败 → 整事务回滚，
状态机保持原状。

### 7.3 publish 的批量回滚

`publish_records` 进入 `Rendered → StoredLocal → PublishedRemote` 是顺序状态。任一步失败：
- `StoredLocal` 失败：record 转 `Failed`；不影响 GitHub
- GitHub 推送 422 lost-update：retry 一次（详见 [../adr/0003-publish-snapshot-immutable.md](../adr/0003-publish-snapshot-immutable.md)）
- GitHub 推送最终失败：record 转 `Failed`；本地文件保留

### 7.4 backfill 作为人工恢复入口

如果状态机进入 `failed` 终态，但产品上需要重处理：
- `backfill --target extract` 默认重置 `failed`，可选恢复通过守卫的旧 `discovered`。业务队列在同一事务中重置，任一写入失败一起回滚。
- `backfill --target ai` 重跑 AI（基于新 prompt_version）

提取回填保留 `dedup_skipped` 和 `fallback_persisted`。AI 入队按篇提交，失败后沿用同一版本标签和模型可补齐。仅 `--repair-publish-skipped` 会直接依据已保留的成功结果修复 `publish_skipped`，见 [恢复边界](./10-replay-and-backfill.md)。

## 8. 观测点接入

每个错误必须在以下三处之一留痕：

| 通道 | 何时使用 |
|---|---|
| `tracing::error!` / `warn!` | 一般性可重试错误（不堵塞流） |
| `run_events` 表 | 关键持久事件（source 失败、article 永久失败、publish 失败） |
| `last_error*` 列 | 状态机持久 last 错误 |

详细观测设计见 [./07-observability.md](./07-observability.md)。

## 9. 当前实现入口

| 内容 | 路径 |
|---|---|
| RuntimeError | [`crates/runtime/src/error.rs`](../../crates/runtime/src/error.rs) |
| 各能力 crate 错误 | `crates/{feed,extractor,ai,storage,publish,report}/src/error.rs` 或同级 |
| AppError + exit code | [`crates/cli/src/lib.rs`](../../crates/cli/src/lib.rs) + `crates/cli/src/error.rs` |
| workspace lint | [`Cargo.toml`](../../Cargo.toml) `[workspace.lints]` |
| CI 扫描脚本 | [`.ci/check_swallowed_errors.sh`](../../.ci/check_swallowed_errors.sh) |
| 豁免名单 | [`.ci/swallowed-error-allowlist.txt`](../../.ci/swallowed-error-allowlist.txt) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。
