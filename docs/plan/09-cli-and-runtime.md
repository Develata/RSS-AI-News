# 09 — CLI surface + Runtime context

本章说明：
1. CLI 子命令的整体形态与全局 flag 约定
2. Runtime 按 flow 定义的窄依赖集合
3. CLI 壳到 Runtime Flow 的调度路径

实际可执行的 CLI 用法 / 排障细节在 [../operations/cli-reference.md](../operations/cli-reference.md)
。本章只讲结构 + 契约。

## 1. CLI 命令树

```text
rss-ai-news [全局 flag] <subcommand> [子命令 flag]
├── ingest          主链路：拉取 feed → 去重 → 抓正文 → 存库
├── ai-run          领取待 AI 处理的文章，调用 LLM，写回结果
├── publish         选稿 → 冻结快照 → 渲染 → 本地落盘 → 远端推送
├── publish-all     多分类发布与远端批量提交
├── publish-audit   核对、确认结果未知的写入
├── publish-maintenance  回收并报告待改名记录
├── decision-run    单独运行 typed-decision 影子判断
├── database-identity  只读确认实际打开的数据库身份
├── doctor          健康检查（config / db / AI / GitHub / RSSHub / tz）
├── replay          从 raw_artifact 重放解析（feed / html / ai）
├── backfill        对历史数据重跑（extract / ai）
├── rebuild-report  从冻结快照重新渲染 Markdown
├── reindex         重算派生数据（link_hash / content_hash / categories）
├── recent-entries  严格只读导出 category 的最近 feed entries + source health
├── migrate
│   ├── run         执行 pending migrations，跨越 0014 前检查旧队列
│   ├── retire-legacy  经分类、任务、版本和明确确认，逐条终结已暂停的旧任务
│   └── check       校验 migration 状态，不执行
├── validate-config 校验配置 schema + effective 真值表
└── run             一体化执行：ingest + ai-run + publish 顺序跑
```

入口路径：
- 二进制：[`src/main.rs`](../../src/main.rs)（`#[tokio::main] async fn main()`）
- 命令路由：[`crates/cli/src/lib.rs`](../../crates/cli/src/lib.rs)（`pub async fn run() -> ExitCode`）
- 各子命令：[`crates/cli/src/commands/`](../../crates/cli/src/commands/)（15 个 command module + `mod.rs`；`decision_run` 见 [./18-typed-decision.md](./18-typed-decision.md) §8）

CLI 框架：`clap` derive。每个子命令是独立 enum 变体。

## 2. 全局 Flag

可在任何子命令前使用：

| Flag | 类型 | 默认 | 用途 |
|---|---|---|---|
| `--config-dir` / `-c` | path | `./configs` | 配置目录 |
| `--db-path` | path | `app.toml` 中的值 | 覆盖 DB 路径 |
| `--log-level` | enum | `info` | tracing 级别 |
| `--log-format` | enum | `pretty` | tracing 输出格式（pretty/json） |
| `--output-format` / `-o` | enum | `pretty` | 命令结果输出格式 |
| `--dry-run` / `-n` | bool | false | 只规划不执行：`reindex` 实装；只读命令（不写业务数据、不调用 feed / AI / GitHub，可读取配置的数据库）为无操作；其余拒绝（exit 2，先于日志文件 / metrics 初始化）；显式 `--log-file` / `--metrics-bind` 照常生效|
| `--category` / `-C` | string | 全部 | 只处理某分类（`ingest` 的 feed 抓取与正文 extract claim 都限定于该分类） |
| `--timezone` | string | `app.toml` 中的值 | 覆盖时区 |

`--log-format` vs `--output-format`：
- `--log-format` 控 tracing 事件流，写 stderr
- `--output-format` 控命令最终结果，写 stdout
- JSON 模式下两者互不干扰

## 3. 子命令到 Flow 的调度路径

每个子命令的责任：
1. 解析参数（clap derive）
2. 加载配置（`config::load` 或 `config::load_skip_env_checks`）
3. 在 CLI composition root 打开相应读/写连接，构造该 flow 的依赖
4. 调用 `crates/runtime/src/flows/<flow>`（单文件 `<flow>.rs` 或 `<flow>/` 目录）的对应 Flow
5. 把 Flow 结果转 exit code / 输出格式

### 3.1 Flow 文件组织约定（单文件 vs. 目录）

小 Flow 用单文件 `flows/<flow>.rs`。Flow 自身超 800 行软上限时，拆为
`flows/<flow>/` 目录，与存储层三件套（[05-storage §4.1](./05-storage.md)）同理：

- `<flow>/mod.rs` — `Flow` struct + 构造器 + `run()` 编排 + 跨阶段私有 helper，并
  `mod dto; pub use dto::*;` 重导出 DTO、`mod <stage>;` 声明各阶段子模块。
- `<flow>/dto.rs` — 该 Flow 的 Options / Outcome / Summary 等 DTO。
- `<flow>/<stage>.rs` — 各阶段方法，直接写 `impl <Flow> { ... }`（Rust 允许同类型
  `impl` 跨同 mod 树多文件）。

模块路径与对外 `pub use`（`flows::<flow>::<Flow>`）与是否目录化无关，调度表照旧。
当前目录化的 Flow：`publish/`（freeze/render/store_local/remote + dto）、
`ai_run/`（process/release + dto）、`reindex/`（dry_run/execute/abort + dto）。
其余（`ingest` / `extract` / `backfill` / `rebuild_report` / `maintenance`）仍单文件。

调度表：

| 子命令 | 入口 | 主 Flow | 备注 |
|---|---|---|---|
| ingest | `commands/ingest.rs` | `flows::ingest::IngestFlow` | 含 feed + extract 两阶段 |
| ai-run | `commands/ai_run.rs` | `flows::ai_run::AiRunFlow` | 逐分类执行：`--category` 限定一个，否则全部分类（`run` 同样） |
| publish | `commands/publish.rs` + `publish_all.rs` | `flows::publish::PublishFlow` | publish_all = atomic batch |
| doctor | `commands/doctor.rs` | `runtime/src/doctor/` | 6 个 check |
| replay | `commands/replay.rs` | `flows::replay::ReplayFlow` | 只读；--kind={feed,html,ai} |
| backfill | `commands/backfill.rs` | `flows::backfill::BackfillFlow` | --target={extract,ai} |
| rebuild-report | `commands/rebuild_report.rs` | `flows::rebuild_report::RebuildReportFlow` | byte-equal 重渲染 |
| reindex | `commands/reindex.rs` | `flows::reindex::ReindexFlow` | 3 类 target |
| recent-entries | `commands/recent_entries.rs` | `flows::recent_entries::RecentEntriesFlow` | strict read-only deps；不构造 `RunContext` |
| migrate | `commands/migrate.rs` | `storage::{run_migrations, applied_migration_versions, pending_migration_versions}` | 不构造 RunContext |
| validate-config | `commands/validate_config.rs` | `config::validate` | 不构造 RunContext |
| run | `commands/run.rs` | 串行调用 ingest + ai-run + publish | 一体化模式 |

`migrate` 与 `validate-config` 是**纯 config / storage 层**的命令，不进入流程协调层。
`recent-entries` 进入一个只读 Runtime Flow，但只注入 `FeedSourceRepository` 与
`FeedEntryRepository` 的轻量 deps：它不得复用会自动 migration/config rotation 的全量客户端装配。三者都不装配网络能力；区别是 `recent-entries` 仍保留 CLI → Flow → Repo
的分层，不让 CLI 直接发 SQL。

## 4. Flow 依赖与启用边界

[ADR 0009](../adr/0009-boundary-resource-hardening.md) 替代原全量 `RunContext`。
`context.rs` 只包含普通 Rust struct，无 service locator、动态注册表或 DI 框架。

| Flow | 依赖集合 | 外部能力 |
|---|---|---|
| IngestFlow | IngestDeps | FeedFetcher；source/entry/artifact/event/rule repositories |
| ExtractFlow | ExtractDeps | HtmlFetcher、ContentStrategy；entry/article/artifact/event repositories |
| AiRunFlow | AiDeps | AiClient；article/AI result/artifact/event repositories |
| PublishFlow | PublishDeps | 本地及可选远端 PublishTarget；record/item/event repositories |
| RebuildReportFlow | RebuildReportDeps | 模板、record/item repositories，无 publisher |
| BackfillFlow | BackfillDeps | entry/article/AI result/rule/event repositories |
| ReindexFlow | ReindexDeps | source/entry/article/rule/job/event repositories |

配置只按实际需要传 `HttpConfig`、`LeaseConfig`、`RetryConfig`、`ArtifactConfig` 或模板；
flow 不持有 `AppConfig`。小型 `RunMeta { run_id, started_at }` 提供追踪身份；同一 ingest
命令的 feed/extract 两阶段共享身份，stage 由各 flow 显式指定。

`cli::context_factory` 是装配入口：

- 写命令用 `open_write_storage` 执行迁移及 config version 轮换，再建立该 flow 所需客户端。
- `recent-entries`、`replay`、`rebuild-report`、`reindex --dry-run` 使用只读连接与精确迁移校验；
  不创建数据库、不自动修复迁移、不轮换配置、不构造网络客户端。dry-run 只输出 tracing，不写 run_events。
- `doctor` 用 `StoragePool::build_read_only` 打开现有数据库，不创建 SQLite 文件、不自动迁移或轮换版本；数据库不存在时返回存储错误，迁移未就绪时跳过 deep scan。
- 单阶段命令先做结构校验，再检查实际启用能力所需凭据。ingest 不要求 AI/GitHub 凭据；
  `ai-run` 在 ai.enabled=false 时明确失败；publish --local-only 不构造 GitHub client。
- 原来的 `NullAiClient` 已删除，未启用的能力不装配占位对象。

结果内存：ingest/extract/AI 均增量累计 counters，只保留最多 32 条失败样例。
`IngestSummary.per_source` 已替换为 `failure_samples`；这是 Rust API 源码级变化，CLI 聚合输出不变。
ingest 存活任务数不超过 `http.concurrent_feeds`；extract/AI 使用滚动 JoinSet，不超过
`http.concurrent_fetches`。当前 claim 数据仍为 O(batch size)，不是整个运行的常量内存保证。
`ingest/ai-run --batch-size`、`run --ingest-batch-size/--ai-batch-size` 只接受 `1..=10000`；
程序直接调用 flow 时仍由调用方选择批大小，AI 原有 lease budget 校验继续生效。
源配置通过引用迭代；运行总内存仍受 body 上限、批大小、并发和配置规模影响。

### 提取工作量回执

`ingest` 在 JSON 的 `summary.extract_work` 输出本轮正文提取工作量，`run` 在 `summary.ingest.extract_work` 复用相同内容。两条命令的 pretty 输出也显示实际领取量、批数和重试冷却数。

| 状态或字段 | 解释 |
|---|---|
| `status=skipped_by_request` | 使用了 `ingest --skip-fetch`，本轮只抓取 feed。 |
| `status=lease_too_short` | 一波请求的时间预算超过租约，保留摘要和现有错误 `extract_lease_too_short`，退出 1。 |
| `status=ran` | 提取阶段已运行。即使没有可领条目，仍输出下面的计数。 |
| `batch_size`、`max_batches` | 租约预算调整后的每批领取上限、配置与 CLI 覆盖后的批数预算。批数预算 0 表示不限。 |
| `claimed`、`batches_executed` | 本轮领到的条目数与处理的非空批数；条目处于冷却期时，两者可以同时为 0。 |
| `max_batches_reached` | 为 true 表示流程在下一次领取前因批数上限停止，剩余可领取量未知。恰好处理完最后一条也会为 true。 |
| `retries_deferred`、`dedup_skipped`、`permanent_failed` | 本轮成功回队等待冷却的次数、命中正文去重的次数和进入永久失败的次数。 |

这些计数来自提取流程实际领取与释放的结果。调度频率、其他 worker 和冷却截止都会影响下次可领取量。原有 `fetch_failed` 仍合计可重试和永久失败，`extract_claim_error` 等字段继续报告领取或存储故障。

## 5. exit code 速查

详细 exit code 语义见 [./11-error-and-recovery.md](./11-error-and-recovery.md)。这里只列总览：

| Exit code | 含义 |
|---|---|
| 0 | 成功（含非致命跳过，如当天暂无内容） |
| 1 | 运行 / 业务失败（含阶段失败、存储与 I/O 失败） |
| 2 | CLI 参数错（clap 解析失败、非法组合、写入类命令带 `--dry-run`） |
| 78 | 配置错（schema / 必填缺失 / 非法值 / 凭证缺失） |

`migrate` / `validate-config` 在配置错误时返 78，而非 1，便于 CI / Docker scheduler 区分。

## 6. CLI 壳的不可越界

宪法 §3.3 壳核分离的硬约束：

- CLI 不能直接写库（必须经 Flow → Repo）
- CLI 不能直接调外部 HTTP（必须经相应 flow 的 capability trait；doctor 的探测在专用检查模块）
- CLI 不能持有业务状态（业务状态由数据库持有，运行身份为 RunMeta）

`migrate` / `validate-config` 是纯配置 / 存储工具命令，绕过 Flow 层。
`recent-entries` 是受限例外：CLI 只构造 read-only deps，查询仍必须经过
`RecentEntriesFlow` → Repository；不得直接发 SQL，也不得走会产生 startup writes 的全量客户端装配。

## 7. 当前实现入口

| 内容 | 路径 |
|---|---|
| 二进制入口 | [`src/main.rs`](../../src/main.rs) |
| CLI 路由 | [`crates/cli/src/lib.rs`](../../crates/cli/src/lib.rs) |
| 子命令实现 | [`crates/cli/src/commands/`](../../crates/cli/src/commands/) |
| Flow deps / RunMeta | [`crates/runtime/src/context.rs`](../../crates/runtime/src/context.rs) |
| Flow 模块集合 | [`crates/runtime/src/flows/`](../../crates/runtime/src/flows/) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。
