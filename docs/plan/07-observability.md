# 07 — 可观测性

本章详解可观测性栈：tracing 日志 / metrics / run_events 事件流 / health check / doctor 子命令。

宪法 §3.5 要求"失败路径与可观测性内建于骨架"。本章是该原则的物理实现。

## 1. 边界

本章覆盖：
- `tracing` 订阅者初始化与日志落盘
- `MetricsRecorder` 抽象与 Prometheus 暴露
- `run_events` append-only 事件流（已在 [./05-storage.md](./05-storage.md) §10 介绍 schema，本章讲发射与消费）
- `HealthCheck` trait 与 `doctor` 子命令
- 密钥redaction 在三条出口的统一执行

**不覆盖**：
- 错误类型本身 → [./11-error-and-recovery.md](./11-error-and-recovery.md)
- 重试与失败恢复 → 同上
- 部署侧的 metrics 端口暴露 / 日志卷挂载 → [./12-deployment.md](./12-deployment.md)

## 2. 三条出口

可观测信号有三条彼此正交的出口：

| 出口 | 用途 | 写入位置 | 消费方 |
|---|---|---|---|
| **tracing 日志** | 行内事件 / 调试轨迹 | stderr + 日轮转文件 | 人 / log 收集器 |
| **metrics** | 数值时序 | 进程内 `MetricsRecorder` → 可选 Prometheus 端点 | Prometheus / Grafana |
| **run_events 表** | 业务里程碑（持久化） | `run_events` 表（append-only） | 自家 CLI 查询 / 复盘 |

事件与显式错误出口复用**密钥redaction 过滤器**（`crates/observability/src/redact.rs`），。tracing 不自动拦截所有任意字符串，调用点仍须避免传入原始凭据。

## 3. tracing 日志

入口：[`crates/observability/src/tracing_init.rs::init`](../../crates/observability/src/tracing_init.rs)。

### 3.1 行为

- `[observability].log_level` → `EnvFilter`。`RUST_LOG` 环境变量可覆盖
- `[observability].log_format ∈ {"pretty", "json"}` → 切换 fmt layer
- `[observability].log_file`（或 `--log-file`）非空 → 同时写 stderr + 日轮转文件
  - `tracing_appender::rolling::daily`，按 `prefix.YYYY-MM-DD` 命名
  - 路径解析规则（`parse_log_file_path`）：
    - 空串 → 仅 stderr
    - `logs/app.log` → 目录 `logs/`，prefix `app.log`
    - 纯文件名 `app.log` → 当前目录 + prefix `app.log`
    - 无 file_name（`.` / `..` / 根）→ raw 作目录 + fallback prefix `"rss-ai-news"`
- 启动前 `create_dir_all`：父目录不存在/无权限 → 立即降级 stderr 并 `eprintln!` 一行 warning
- 多次 `init` 时只有第一次生效（`try_init`）；后续调用：
  - file appender 模式 → drop guard 让 worker 退出，无资源泄漏
  - 任一失败模式 → `eprintln!`（非 `tracing::warn!`，因 subscriber 状态此刻不可信）

### 3.2 WorkerGuard 生命周期

`init` 在 file 模式下返回 `Option<WorkerGuard>`。**调用方必须持有 guard 到进程结束**：
`tracing-appender` 的 non-blocking writer 通过 channel 向后台 worker 投递日志，
guard 在 `Drop` 时 flush 剩余消息 + 关闭文件。提前 drop 会让进程退出前的末尾日志被截断。

CLI 在 `main` 顶层把 guard 绑定到栈变量，作用域覆盖整个 run，详见
[`crates/cli/src/lib.rs`](../../crates/cli/src/lib.rs)。

### 3.3 命名约定

- span：`stage=ingest`、`stage=extract` 等覆盖五大流水线段
- field：`run_id`、`category=ai`、`source=openai_blog`、`entry_id=...`
- level：`error`（必须人工介入）/ `warn`（异常但有兜底）/ `info`（里程碑）/ `debug`（开发期）/ `trace`（高频）

## 4. metrics

抽象：[`crates/observability/src/metrics.rs::MetricsRecorder`](../../crates/observability/src/metrics.rs)，
三个方法：

```rust
fn counter_inc(&self, name: &'static str, labels: &[(&str, &str)], value: u64);
fn histogram_observe(&self, name: &'static str, labels: &[(&str, &str)], value: f64);
fn gauge_set(&self, name: &'static str, labels: &[(&str, &str)], value: f64);
```

三种实现：

| 实现 | 用途 |
|---|---|
| `NullMetrics` | 需要 recorder 的调用方可使用空实现；CLI 未启用监控时直接跳过记录 |
| `InMemoryMetrics` | 测试用；`Mutex<HashMap>` 累计，可断言 `counter_total` / `histogram_samples` / `gauge_value` |
| `PrometheusMetrics` | 生产用；底层 `prometheus` crate，按 `name + sorted(labels)` 聚合 |

通过 `--metrics-bind <地址>` 启用当前命令的 Prometheus 端点。使用 `127.0.0.1:0` 时，从日志的 `addr` 读取实际端口。CLI 在读取 TOML 前决定是否监听，只配置 `enable_metrics` 和 `metrics_bind` 时监听仍关闭。地址无效或端口被占用时，CLI 给出诊断并继续执行业务命令。[CLI 启动](../../crates/cli/src/lib.rs) · [端点实现](../../crates/observability/src/prometheus/endpoint.rs)

`ingest` 和 `run` 的抓取、抽取使用同一个进程内 recorder。业务阶段直接记录本次运行确认的增量；抓取阶段按选中的分类注册零值，抽取阶段实际启动后才有抽取序列。各次 CLI 调用独立，命令结束后监听关闭。

| 指标 | 标签 | 加一或累加的时机 |
|---|---|---|
| `rss_feed_fetch_total` | `category`、`status` | 一个可归属来源返回结果，区分 `succeeded`、`not_modified`、`failed`。来源预处理失败计入 failed；未带来源结果的任务 panic 单列于命令摘要。 |
| `rss_entry_discovered_total` | `category` | 来源返回时累加处理过的条目，重复条目也计数。 |
| `rss_entry_inserted_total` | `category` | 来源返回时累加存储已确认新插入的条目。 |
| `rss_entry_out_of_window_total` | `category` | 来源返回时累加发现窗口跳过的条目。计入发现数，分别从 JSON 回执、日志和存储验证。 |
| `rss_entry_dedup_total` | `category`、`layer` | 同一来源结果中 UID 或链接去重的计数，分别使用 `uid` 和 `link`。 |
| `rss_extract_claimed_total` | 无 | 每次领取成功时累加本批实际行数。 |
| `rss_extract_entries_total` | `outcome` | 每个已领取任务结束后记录一个结果。取值为 `persisted`、`fallback_persisted`、`dedup_skipped`、`retryable_failed`、`permanent_failed`、`lease_lost`、`release_failed`、`panicked`。最后一项也包含任务取消。 |
| `rss_ai_call_total` / `rss_ai_call_duration_seconds` | `model`，计数另含 `status` | 每次模型调用返回后记录一次和对应耗时。状态 `ok` / `error` 来自 AI client 的返回值。主模型与 fallback 独立计数；解析模型正文和写库有各自的结果。 |
| `rss_publish_total` | `category`、`status` | 每个有阶段回执的分类完成时计一次。任一阶段失败为 `failed`，否则有跳过为 `skipped`，其余为 `ok`。可核对 `publish`、`publish-all` 和 `run` 的分类回执。重复执行已完成的记录也会产生新的命令回执。 |
| `rss_lease_reclaimed_total` / `rss_retry_budget_swept_total` | `table` | 维护操作成功时累计数据库确认的回收或耗尽行数，成功且无工作时登记零值。适用于抽取、AI、发布和重建索引的维护入口；重建索引只回收租约。 |

同一来源可能已经成功插入部分条目，随后写回来源状态失败。此时 `status="failed"` 增加一次，已确认插入的条目仍计入 `rss_entry_inserted_total`。模型标签来自实际任务的模型名，分类来自配置，表名和状态枚举固定。用户在作业运行中可对照领取数与完成数，命令结束后以最终回执和数据库为准。跨轮积压与冷却总量须按相同来源范围查询。

## 5. run_events 事件流

schema 详见 [./05-storage.md](./05-storage.md) §10。本节讲发射与字段语义。

入口：[`crates/runtime/src/events.rs::RunEventEmitter`](../../crates/runtime/src/events.rs)。
所有发射经 `RunEventEmitter::emit`：

```rust
emitter.emit(
    event_kind,        // 如 "feed_source_fetch_succeeded" / "entry_dedup_skipped"
    severity,          // "info" / "warn" / "error"
    target_kind,       // Some("feed_source") / Some("article") / None
    target_id,         // Some(i64) 主键 / None
    message,           // 人类可读
    context,           // Option<serde_json::Value>，自由结构
).await;
```

### 5.1 强制redaction

`context` 写入 `run_events.context_json` 前**必须**经
`rss_ai_news_observability::redact::redact_event_context` 过滤：

- URL userinfo（`https://user:pass@host`）→ `https://***@host`，敏感query值一并遮蔽
- `Authorization: Bearer ...` header → `Bearer ***`
- JSON 内键名匹配 `api_key|token|secret|password|access_key`（不区分大小写）→ 值替换为 `***`

redaction 在**截断之前**执行，保证即使内容超长，密钥也已被遮蔽。
独立的 `run_events.message` 列也在发射器内执行Authorization与URL脱敏，不能只过滤context。

### 5.2 截断

`run_events.message` 经脱敏后最多 16 KiB（UTF-8 字节，包含 `… [truncated, original_bytes=N]`）。
AI/GitHub provider 的错误正文在能力边界先限制到 8 KiB；AI 的 `display_user()` 最终文本再限制为 16 KiB。
共用 `domain::error::truncate_diagnostic`；`original_bytes` 指脱敏后、截断前的诊断字节数，非 wire body 长度。
此边界不修改成功响应与 artifact retention 语义，也不清理数据库中既存的大消息。

`CONTEXT_JSON_MAX_BYTES = 4096`。超长 context 被替换为：

```json
{"truncated": true, "original_len": 10000, "preview": "<按UTF-8边界截取的前缀>"}
```

上限约束最终序列化JSON。预算扣除envelope字段，并为preview再次JSON转义预留最多两倍字节；
不能只截取原字符串3500字节，否则引号/反斜杠会使最终结果超过4096字节。

runtime 在序列化时累计脱敏后的精确字节数，同时只保留开头 4096 字节供落库。对于 `entry_dedup_skipped`，UID 与链接两组命中交错到达，每组按 feed 内顺序保留一个有界前缀。完成来源或遇到入库错误时拼成历史字段顺序，再使用同一套预览规则。小事件保留完整数组，大事件保留相同的 `original_len` 和 UTF-8 预览。它们与来源回执中的实际入库数分别记账。[验收 J-38](../operations/user-journeys.md)

### 5.3 持久化失败的语义

`repo.insert` 失败时**仅** `tracing::error!` 一行，**不**向上抛错。理由：
run_events 是观测旁路，主流程不应因事件写入失败而退出。这是宪法 §"不静默吞错"的
**唯一豁免点**（"日志写入失败"），详见 [./11-error-and-recovery.md](./11-error-and-recovery.md) §豁免清单。

### 5.4 维护与预算耗尽事件（W15）

各 flow 启动期 maintenance（[./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md) §5）
影响行数 > 0 时各发一条，= 0 静默：

| event_kind | severity | context |
|---|---|---|
| `leases_reclaimed` | info | `{ "table", "count" }` |
| `retry_budget_swept` | warn | `{ "table", "count" }` |

release 折叠出终态时，既有失败事件升级：`ai_failed` / `entry_permanent_failed` /
`publish_failed` 携带 `"budget_exhausted": true`，severity 为 `error`（AI 同时
`"retryable": false`）。maintenance 自身失败仅 `tracing::warn`（best-effort，不中断 run）。

AI release 未落地（owner guard 命中 0 行或 release 存储报错）时不发 `ai_completed` / `ai_failed`，
改发 `ai_release_not_applied`（warn / error，见 [./03-ai.md](./03-ai.md) §5.3）。

### 5.5 查询入口

`run_events` 没有内置查询子命令，按 SQL 直查即可。typical query：

```sql
SELECT event_kind, severity, message, context_json, created_at
FROM run_events
WHERE run_id = ? AND stage = 'ai_run'
ORDER BY id;
```

## 6. HealthCheck 与 doctor 子命令

具体数据库、迁移、HTTP、配置、磁盘检查位于
[`runtime::doctor::health`](../../crates/runtime/src/doctor/health.rs)。observability 只保留通用
HealthCheck/CheckOutcome/CheckReport、日志、metrics 与脱敏，不依赖 config/storage/sqlx/reqwest。
迁移检查验证版本集合和 checksum，不再只查最大版本号。OpenAI ping body 上限 64 KiB，
健康探测整体超时 10 秒；doctor 不自动修复被检查对象。

metrics HTTP server 最多 32 个活跃连接、请求头最多 4 KiB、每连接生命周期最多 5 秒。
分片请求头可正常拼接；停止 server 会取消全部连接 handler。响应直接写 headers/body，
不为完整响应再复制 metrics body。Doctor 最终 pretty/JSON 出口再次脱敏。


抽象：[`crates/observability/src/health.rs::HealthCheck`](../../crates/observability/src/health.rs)：

```rust
#[async_trait]
pub trait HealthCheck: Send + Sync {
    fn name(&self) -> &str;
    async fn run(&self) -> CheckOutcome;  // Ok / Warn / Fail / Info
}
```

`doctor` 子命令（[`crates/cli/src/commands/doctor.rs`](../../crates/cli/src/commands/doctor.rs)）依次执行所有注册的
check，汇总成 `CheckReport`，按 outcome 染色输出。

当前注册的 check：

| name | 验证项 |
|---|---|
| `config` | `validate-config` 的全套检查（含 publish + env） |
| `database` | 连接 + 简单 `SELECT 1` |
| `migrations` | 已 apply 与 embedded 一致性 |
| `openai` | `[ai].enabled` 为 true 时探测 `OPENAI_BASE_URL` 可达 |
| `github` | 远端 publish 启用时探测 `https://api.github.com/repos/<owner>/<repo>` |
| `rsshub` | 任一 source 使用占位符时探测 `RSSHUB_BASE_URL` 健康端点 |
| `Timezone` | `[publish].target_timezone` 是 IANA 时区库中存在的时区（不存在 → Fail） |
| `disk` | SQLite 数据库所在文件系统的剩余空间；PostgreSQL 返回 Info/skip，本地路径不能代表数据库磁盘 |
| `Expired leases` | 无过期未回收的 running AI 租约（与 deep I8 同源） |
| `Failed backlog` | 终态失败计数（feed/ai/publish 三表），Info |
| `Stuck reindex jobs` | reindex_jobs 卡在 running（租约过期，且会因 partial-unique index 静默挡住该 target 后续 reindex）或 pending（滞留超 `[doctor].stuck_reindex_pending_secs`） |
| `Silent feed sources` | active source 距上次成功超 `[doctor].silent_source_max_age_secs`，或 `consecutive_failures` 达 `[doctor].silent_source_max_consecutive_failures` |
| `Pending backlog` | `pending_fetch` 抓取队列 / `pending` AI 队列深度超 `[doctor].pending_backlog_warn_threshold`（区别于 `Failed backlog` 数终态、deep I9 数预算耗尽——本检查按状态计数，包含等待输入复核的 AI 行，I9.ai 排除这些行） |

最后三个是 W19「3am 可观测」检查：阈值由 `[doctor]` 段驱动（缺省见
[06-config](./06-config.md) / `DoctorConfig::default`），命中 → `Warn`（exit 0，
仅告警），供 cron 跑 `doctor` 后据 outcome 染色/告警。

`--deep` 额外执行跨表不变量扫描
（[`crates/runtime/src/doctor/deep_scan.rs`](../../crates/runtime/src/doctor/deep_scan.rs)）：
I1–I6（跨表派生一致性，见 [./08-state-machines.md](./08-state-machines.md) §6）、
I8（无过期 running AI lease）、I9（无预算已耗尽的可领取行，feed/ai/publish 三表，
W15——sweep 接线后常态应为绿，见 [./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md) §7）。

`doctor` exit code 表：

- 全部 `Ok` 或仅 `Info` → exit 0
- 含 `Warn` 不含 `Fail` → exit 0（仅输出 warning）
- 含 `Fail` → exit 1（summary `status=fail` → RuntimeError，JSON 仍只有一个文档；详见 [./11-error-and-recovery.md](./11-error-and-recovery.md) §5）

### 6.1 显示侧redaction

`doctor` 的 SQLite/PG pool 均只读；不存在的 SQLite 文件不创建，数据库不就绪直接报存储错误。
OpenAI/GitHub 检查保留 `SecretString`，仅在空值检查和 HTTP bearer 组装时借用明文，不提前复制为普通 `String`。

`CheckReport` 内 message 经过 `redact_authorization_header` + `redact_url_userinfo` 两层过滤后才输出。

## 7. 故障注入与回归

`InMemoryMetrics` 直接核对 Flow 的累计结果；环回 HTTP 的真实 CLI 验收在命令仍运行时抓取指标，再与结束时的 JSON 回执核对。[用户旅程矩阵](../operations/user-journeys.md)

测试覆盖见各 crate 的 `tests/` 目录与 `crates/runtime/tests/`。

## 8. 当前实现入口

| 内容 | 路径 |
|---|---|
| tracing 初始化 | [`crates/observability/src/tracing_init.rs`](../../crates/observability/src/tracing_init.rs) |
| MetricsRecorder + 三种实现 | [`crates/observability/src/metrics.rs`](../../crates/observability/src/metrics.rs) |
| Prometheus 暴露 | [`crates/observability/src/prometheus.rs`](../../crates/observability/src/prometheus.rs) |
| 密钥redaction 过滤器 | [`crates/observability/src/redact.rs`](../../crates/observability/src/redact.rs) |
| HealthCheck trait + CheckReport | [`crates/observability/src/health.rs`](../../crates/observability/src/health.rs) |
| RunEventEmitter（发射 + redaction + 截断） | [`crates/runtime/src/events.rs`](../../crates/runtime/src/events.rs) |
| run_events repo | [`crates/storage/src/repo/run_event.rs`](../../crates/storage/src/repo/run_event.rs) |
| doctor CLI | [`crates/cli/src/commands/doctor.rs`](../../crates/cli/src/commands/doctor.rs) |
| WorkerGuard 持有点 | [`crates/cli/src/lib.rs`](../../crates/cli/src/lib.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。
