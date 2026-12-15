;;; architecture-code.lisp — code 视图（"实际如此"）
;;;
;;; 初版节点 / 路径由 codegraph 辅助导出；本轮变更按当前 Rust 源文件与 Cargo.toml 核对。
;;; 与 architecture-plan.lisp 节点 :id 对称：plan-side 是语义抽象，code-side
;;; 是当前实现位置。两边出现 :id 不一致即漂移，登记在 architecture-diff.md。
;;;
;;; 维护方式：在 codegraph 协助下半自动撰写——
;;;   mcp__codegraph__codegraph_search <name>     反查符号
;;;   mcp__codegraph__codegraph_callers <symbol>  反查调用方
;;;   mcp__codegraph__codegraph_callees <symbol>  正查被调
;;; 文件 + 行号对应索引时刻；index 由 file watcher 异步刷新，
;;; 修改后 ~500ms 内反映。

;; ====================================================================
;; CLI 接缝
;; ====================================================================

(node :id cli-main
      :label "rss-ai-news 二进制入口"
      :layer interaction-shell
      :crate rss-ai-news
      :path "src/main.rs:4"
      :kind function
      :downstream (cli-run)
      :state active
      :notes "main() 一行：rss_ai_news_cli::run().await.into_process_exit()。")

(node :id cli-run
      :label "cli::run 主入口"
      :layer instruction-interface
      :crate cli
      :path "crates/cli/src/lib.rs"
      :kind function
      :downstream (config-loader cli-commands)
      :state active
      :notes "解析 clap Cli + 全局 flag + 子命令分派；持有 WorkerGuard 到进程结束。")

(node :id cli-commands
      :label "15 个子命令模块"
      :layer instruction-interface
      :crate cli
      :path "crates/cli/src/commands/"
      :kind module
      :state active
      :notes "ai_run / backfill / decision_run / doctor / ingest / migrate / publish / publish_all /
              rebuild_report / reindex / replay / run / validate_config / recent_entries
              （15 个 command .rs，加 mod.rs 共 16 个文件）。decision_run 不在 run 中（ADR 0011）。
              对应 acceptance-cases/commands/*.md。")

;; ====================================================================
;; 运行时
;; ====================================================================

(node :id run-meta
      :label "RunMeta"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :downstream ()
      :state active
      :notes "仅 run_id 与 started_at；不持有配置、clients 或 repositories。")

(node :id ingest-deps
      :label "IngestDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-ingest)
      :downstream (run-meta feed-crate repo-feed-source repo-feed-entry repo-raw-artifact repo-run-event repo-rule-version)
      :state active
      :notes "Feed 抓取所需配置、fetcher 与 repositories；无 HTML、AI 或 publisher。")

(node :id extract-deps
      :label "ExtractDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-extract)
      :downstream (run-meta extractor-fetcher extractor-strategy repo-feed-entry repo-article repo-raw-artifact repo-run-event)
      :state active
      :notes "HTML 抓取、提取策略与 persistence；无 AI 或 publisher。")

(node :id ai-deps
      :label "AiDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-ai-run)
      :downstream (run-meta ai-crate repo-article repo-article-ai-result repo-raw-artifact repo-run-event)
      :state active
      :notes "单次运行的 AI client 与 article/result/artifact/event repositories。")

(node :id publish-deps
      :label "PublishDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-publish)
      :downstream (run-meta publish-crate repo-publish-record repo-publish-item repo-run-event)
      :state active
      :notes "冻结快照发布依赖；remote target 为 Option，local-only 不构造 GitHub client。")

(node :id backfill-deps
      :label "BackfillDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-backfill)
      :downstream (run-meta repo-feed-entry repo-article repo-article-ai-result repo-rule-version repo-run-event)
      :state active
      :notes "只依赖重置/派生任务所需 repositories，不构造 AI 或网络 client。")

(node :id reindex-deps
      :label "ReindexDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-reindex)
      :downstream (run-meta repo-feed-source repo-feed-entry repo-article repo-rule-version repo-reindex-job repo-run-event)
      :state active
      :notes "租约配置与规则/对象 repositories，不持有网络 client。")

(node :id rebuild-report-deps
      :label "RebuildReportDeps"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/context.rs"
      :kind struct
      :upstream (flow-rebuild-report)
      :downstream (repo-publish-record repo-publish-item)
      :state active
      :notes "模板与冻结快照读取依赖，不持有 publisher。")

(node :id flow-ingest
      :label "IngestFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/ingest.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (ingest-deps feed-crate repo-feed-source repo-feed-entry artifact-writer
                   run-event-emitter)
      :state active
      :notes "run() 按来源滚动执行。ingest/window.rs 决定入库时间窗与条件请求可否复用；配置同步与 reindex 共用存储谓词，累计计数并保留最多 32 个失败样例。")

(node :id flow-extract
      :label "ExtractFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/extract.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (extract-deps extractor-crate repo-feed-entry repo-article artifact-writer
                   run-event-emitter)
      :state active
      :notes "run() 的领取与补位归私有 extract/scheduler.rs；整个 run 的 JoinSet 限制存活任务数，并在新批租约余量足够时跨批补位。失败时懒读取摘要；仅保存计数与最多 32 个失败样例。")

(node :id flow-ai-run
      :label "AiRunFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/ai_run/mod.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (ai-deps ai-crate repo-article repo-article-ai-result artifact-writer
                   run-event-emitter)
      :state active
      :notes "mod 滚动 JoinSet 编排 + dto / process / release。首次筛稿见 flow-screening。pinned.rs 负责回填定义、冻结和复核，存储使用 repo/ai_input.rs。失败与阻断各保留最多 32 个样例。")

(node :id flow-screening
      :label "ScreeningPlan"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/screening.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (decision-crate repo-article-ai-result)
      :state active
      :notes "按来源读取判断并定向补判。decision/src/screening.rs 校验和评分，storage/src/repo/screening.rs 原子确认配额与筛稿。")

(node :id flow-decision-run
      :label "DecisionRunFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/decision_run/mod.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (decision-crate repo-article run-event-emitter)
      :state active
      :notes "ADR 0011 影子运行：mod 按窗口领取 + 板块轮转 + 收尾期限，task 单行处理与失败分类；
              DecisionRunDeps 定义在模块内，不进 context.rs。只写 decision_results / decision_policies
              （storage repo decision_result*），不碰 articles.state。")

(node :id flow-publish
      :label "PublishFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/publish/mod.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (publish-deps report-crate publish-crate repo-publish-record repo-publish-item
                   run-event-emitter)
      :state active
      :notes "5 阶段：init(mod) / freeze / render / store_local / publish_remote(remote)，
              按阶段拆 freeze.rs / render.rs / store_local.rs / remote.rs + dto.rs。
              持有成品的记录直接读正文并单独查询 article IDs；旧记录沿用冻结 items 的渲染。
              install.rs：同一路径的最终改名、提交顺序与标记确认。
              artifact.rs：记录级渲染输入与报告产物；resume.rs：按原记录续跑及只读核对远端写入；
              paths.rs：publish-all 写入前按真实日期查跨分类路径碰撞；
              rule_versions.rs：publish / publish-all 共用的 render + selection_policy 规则版本登记
              （CLI 不直写 rule_versions；rebuild-report 只读不 seed）；
              report_date.rs：默认报告日期按有效 target_timezone 计算（共用时区解析器）。
              阶段预算 / 快照归属 / 歧义写入核对见 ADR 0012。")

(node :id flow-reindex
      :label "ReindexFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/reindex/mod.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (reindex-deps repo-reindex-job repo-rule-version repo-feed-entry repo-article repo-feed-source)
      :state active
      :notes "mod 编排 + 拆出 dto / dry_run / execute / abort。
              三 target × dry-run/real-run × abort 分支。")

(node :id flow-backfill
      :label "BackfillFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/backfill.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (backfill-deps repo-feed-entry repo-article-ai-result repo-rule-version)
      :state active
      :notes "extract / ai / repair_publish_skipped（DR-S6b 一次性修复）三个方法。详见 plan/10-replay-and-backfill.md、plan/03-ai.md §8.1。")

(node :id flow-rebuild-report
      :label "RebuildReportFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/rebuild_report.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (rebuild-report-deps report-crate repo-publish-record repo-publish-item)
      :state active
      :notes "字节相等重建保证由 report::rebuild 实现。")

(node :id flow-replay
      :label "ReplayFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/replay.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (repo-replay feed-crate extractor-crate ai-crate)
      :state active
      :notes "只读回放 feed / html / ai artifact（2026-11-21 由 CLI 下沉，审计 A1/R3-6/R3-20）。
              html 先 extractor::decode_html（BOM / meta）再走与线上相同的 strategy_order；
              唯一存储依赖为只读池上的 ReplayProjectionRepository。")

(node :id flow-recent-entries
      :label "RecentEntriesFlow"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/flows/recent_entries.rs"
      :kind struct
      :upstream (cli-commands)
      :downstream (repo-feed-source repo-feed-entry)
      :state active
      :notes "只读 projection；独立持有最小 read-only repository traits，不构造网络 clients、publisher 或 writer repositories。")

(node :id runtime-error
      :label "RuntimeError enum"
      :layer cross-cutting
      :crate runtime
      :path "crates/runtime/src/error.rs:11"
      :kind enum
      :upstream (cli-run flow-ingest flow-extract flow-ai-run flow-publish flow-reindex)
      :state active
      :notes "is_retryable() at line 44。三层错误：能力错误 → RuntimeError → AppError。")

(node :id artifact-writer
      :label "ArtifactWriter"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/artifact.rs:26"
      :kind struct
      :upstream (flow-ingest flow-extract flow-ai-run)
      :downstream (repo-raw-artifact)
      :state active
      :notes "should_write() 按 retention_policy + on_failure 决策；
              write_inline() 当前只写数据库；inline_threshold_bytes/file_storage_dir 为保留配置；
              ingest / AI process 启动由 flows/maintenance.rs 调 purge_expired，一批 500 条。")

(node :id run-event-emitter
      :label "RunEventEmitter"
      :layer cross-cutting
      :crate runtime
      :path "crates/runtime/src/events.rs:22"
      :kind struct
      :upstream (flow-ingest flow-extract flow-ai-run flow-publish flow-backfill flow-reindex)
      :downstream (repo-run-event redact-event-context)
      :state active
      :notes "emit() 脱敏 message 与 context；events/context.rs 在序列化时保留有界前缀与准确长度，events/ingest_dedup.rs 聚合一个来源的两类去重证据。message ≤16 KiB，context 最终序列化 JSON ≤4096 bytes；
              insert 失败仅 tracing::error!，不向上抛错（'禁止静默吞错' 的唯一豁免点）。")

;; ====================================================================
;; 能力层
;; ====================================================================

(node :id feed-crate
      :label "feed crate（lib）"
      :layer capability
      :crate feed
      :path "crates/feed/src/lib.rs"
      :kind module
      :state active
      :notes "parse_feed(bytes, FeedKind) / parse_feed_with_charset(bytes, FeedKind, Option<TransportCharset>)（DR-S5：XML 按 BOM > HTTP charset > XML 声明，charset.rs；DR-S5b：JSON 一律 UTF-8，detect_feed_kind 按内容判断 JSON/XML）+ FeedClient。")

(node :id extractor-crate
      :label "extractor crate"
      :layer capability
      :crate extractor
      :path "crates/extractor/src/"
      :kind module
      :downstream (extractor-strategy extractor-fetcher)
      :state active
      :notes "fetcher.rs（HtmlFetcher）+ strategy.rs（ContentStrategy + Readability + summary_fallback）。")

(node :id extractor-strategy
      :label "ContentStrategy trait"
      :layer capability
      :crate extractor
      :path "crates/extractor/src/strategy.rs:11"
      :kind trait
      :state active
      :notes "公开导出：ContentStrategy / ReadabilityStrategy / summary_fallback。")

(node :id extractor-fetcher
      :label "HtmlFetcher / ReqwestHtmlFetcher"
      :layer capability
      :crate extractor
      :path "crates/extractor/src/fetcher.rs"
      :kind trait
      :state active)

(node :id decision-crate
      :label "decision crate"
      :layer capability
      :crate decision
      :path "crates/decision/src/lib.rs"
      :kind module
      :state active
      :notes "DecisionClient / SystemOneClient（Exchange / RawInfo、调用截止时间、凭据反射检查）+ provider::{jev, laya}
              + validate_sections + answers_document / revalidate；由 validate-config 与 flow-decision-run 调用。")

(node :id ai-crate
      :label "ai crate"
      :layer capability
      :crate ai
      :path "crates/ai/src/lib.rs"
      :kind module
      :state active
      :notes "AiClient（reqwest）+ prompt::render（UTF-8 安全截断）+ parse_response / ParsedResponse。")

(node :id storage-pool
      :label "StoragePool enum"
      :layer capability
      :crate storage
      :path "crates/storage/src/pool.rs"
      :kind enum
      :upstream (cli-commands)
      :downstream (repo-feed-source repo-feed-entry repo-article repo-article-ai-result
                   repo-publish-record repo-publish-item repo-raw-artifact
                   repo-run-event repo-rule-version repo-reindex-job)
      :state active
      :notes "build / build_read_only 按数据库 scheme 分派；未知 URL scheme 明确拒绝。
              Debug 不暴露连接 URL 或 credentials。")

(node :id repo-feed-source
      :label "FeedSourceRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/feed_source.rs"
      :kind trait
      :state active)

(node :id repo-feed-entry
      :label "FeedEntryRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/feed_entry.rs"
      :kind trait
      :state active
      :notes "FeedEntryWriter 只暴露顺序写入。双后端连接复用、唯一约束识别与单条提交由 crates/storage/src/repo/feed_entry_insert.rs 持有。")

(node :id repo-article
      :label "ArticleRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/article.rs"
      :kind trait
      :state active)

(node :id repo-article-ai-result
      :label "ArticleAiResultRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/article_ai_result.rs"
      :kind trait
      :state active
      :notes "repair_publish_skipped 按文章核对来源并统计返回值。SQLite 回填时间窗由 repo/backfill_window.rs 统一，提取回填和修复各在一个事务内完成，AI 入队按篇提交。repo/legacy_ai.rs 负责 0014 前的旧任务预检及升级后逐条终结。迁移 0014 的定义、输入与尝试记录由 repo/ai_input.rs 和任务仓储共同维护。")

(node :id repo-publish-record
      :label "PublishRecordRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/publish_record.rs"
      :kind trait
      :state active
      :notes "内部按双方言派发，阶段 claim/release 与终态推进保持原子性。")

(node :id repo-publish-item
      :label "PublishItemRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/publish_item.rs"
      :kind trait
      :state active)

(node :id repo-raw-artifact
      :label "RawArtifactRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/raw_artifact.rs"
      :kind trait
      :state active
      :notes "purge_expired 删除有界过期 inline payload；0005 索引支持 FK SET NULL，保留业务行。")

(node :id repo-run-event
      :label "RunEventRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/run_event.rs"
      :kind trait
      :state active)

(node :id repo-rule-version
      :label "RuleVersionRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/rule_version.rs"
      :kind trait
      :state active)

(node :id repo-reindex-job
      :label "ReindexJobRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/reindex_job.rs"
      :kind trait
      :state active)

(node :id repo-replay
      :label "ReplayProjectionRepository"
      :layer capability
      :crate storage
      :path "crates/storage/src/repo/replay.rs"
      :kind trait
      :state active
      :notes "replay 的只读投影：artifact 读取 + feed_entries LEFT JOIN articles（双方言）。")

(node :id report-crate
      :label "report crate"
      :layer capability
      :crate report
      :path "crates/report/src/"
      :kind module
      :state active
      :notes "render / frontmatter / rebuild 三个职责，对应同名模块。")

(node :id publish-crate
      :label "publish crate"
      :layer capability
      :crate publish
      :path "crates/publish/src/"
      :kind module
      :state active
      :notes "LocalFsTarget + GithubTarget + classify（HTTP 状态 → ApiError 分类）。")

;; ====================================================================
;; 配置 + 可观测性
;; ====================================================================

(node :id config-loader
      :label "config::load + load_skip_env_checks"
      :layer object
      :crate config
      :path "crates/config/src/loader.rs"
      :kind module
      :upstream (cli-run)
      :downstream (config-validate config-sha256)
      :state active)

(node :id config-validate
      :label "validate::run_*"
      :layer object
      :crate config
      :path "crates/config/src/validate.rs"
      :kind module
      :state active
      :notes "run_general_checks / run_structural_checks / run_env_checks / run_command_checks。")

(node :id config-sha256
      :label "compute_config_sha256"
      :layer object
      :crate config
      :path "crates/config/src/version.rs"
      :kind function
      :state active
      :notes "app.toml + categories/*.toml 内容拼接后 SHA-256；env / CLI 覆盖不参与。")

(node :id observability-stack
      :label "observability crate（lib）"
      :layer cross-cutting
      :crate observability
      :path "crates/observability/src/lib.rs"
      :kind module
      :downstream (tracing-init metrics-recorder health-check redact-event-context)
      :state active
      :notes "不依赖 config/storage/domain 或 SQL/HTTP client；run_events 持久化由 runtime::RunEventEmitter 承担。")

(node :id tracing-init
      :label "tracing_init::init"
      :layer cross-cutting
      :crate observability
      :path "crates/observability/src/tracing_init.rs"
      :kind function
      :state active
      :notes "返回 Option<WorkerGuard>；调用方需持有 guard 到进程结束。")

(node :id metrics-recorder
      :label "MetricsRecorder trait + 3 实现"
      :layer cross-cutting
      :crate observability
      :path "crates/observability/src/metrics.rs"
      :kind trait
      :state active
      :notes "IngestFlow 与 ExtractFlow 在所属结果边界向可选 recorder 记增量。Prometheus registry 和 HTTP 服务由该次命令的 MetricsEndpoint 持有（crates/observability/src/prometheus/endpoint.rs）。")

(node :id health-check
      :label "HealthCheck trait + CheckReport"
      :layer cross-cutting
      :crate observability
      :path "crates/observability/src/health.rs"
      :kind trait
      :state active
      :notes "仅 CheckOutcome / CheckReport / HealthCheck；具体 checks 位于 runtime::doctor::health。")

(node :id doctor-health
      :label "runtime::doctor::health 具体诊断"
      :layer flow-coord
      :crate runtime
      :path "crates/runtime/src/doctor/health.rs"
      :kind module
      :upstream (cli-commands)
      :downstream (health-check config-validate storage-pool)
      :state active
      :notes "13 项具体 config/DB/migration/HTTP/disk/liveness checks。doctor 使用只读 pool，不创建数据库、不自动 migrate 或 seed；
              migration 校验版本、checksum 和 success；HTTP ping 有时间与 body 上限。")

(node :id redact-event-context
      :label "redact::redact_event_context"
      :layer cross-cutting
      :crate observability
      :path "crates/observability/src/redact.rs"
      :kind function
      :state active
      :notes "URL userinfo 与敏感 query（包括错误文本内 URL）、Authorization header、JSON credential 键。
              无变化字符串保留借用；doctor 输出和 run_events 写入复用同一策略。")

;; ====================================================================
;; 状态机（4 个 enum）
;; ====================================================================

(node :id feed-entry-state
      :label "FeedEntryState enum"
      :layer object
      :crate domain
      :path "crates/domain/src/state.rs"
      :kind enum
      :state active
      :notes "Discovered / DedupSkipped / PendingFetch / Fetching / Extracting /
              Persisted / FallbackPersisted / Failed。")

(node :id article-state
      :label "ArticleState enum"
      :layer object
      :crate domain
      :path "crates/domain/src/state.rs"
      :kind enum
      :state active
      :notes "Persisted / AiPending / AiDone / ReadyForPublish / PublishSkipped / Published / Retired。")

(node :id ai-result-state
      :label "AiResultState enum"
      :layer object
      :crate domain
      :path "crates/domain/src/state.rs"
      :kind enum
      :state active
      :notes "Pending / Running / Succeeded / PermanentFailed / Filtered。")

(node :id publish-state
      :label "PublishState enum"
      :layer object
      :crate domain
      :path "crates/domain/src/state.rs"
      :kind enum
      :state active
      :notes "Pending / SnapshotFrozen / Rendered / StoredLocal / PublishedLocal / PublishedRemote / Failed。")

;; ====================================================================
;; 部署形态（容器与 CI）
;; ====================================================================

(node :id docker-runtime-image
      :label "Dockerfile runtime stage"
      :layer interaction-shell
      :crate rss-ai-news
      :path "docker/Dockerfile"
      :kind module
      :downstream (cli-main)
      :state active
      :notes "builder → runtime；普通 locked Cargo build + BuildKit cache mounts，无 workspace stubs；ENTRYPOINT 为 rss-ai-news。")

(node :id docker-scheduler-image
      :label "Dockerfile scheduler stage + entrypoint"
      :layer interaction-shell
      :crate rss-ai-news
      :path "docker/scheduler-entrypoint.sh"
      :kind module
      :downstream (docker-runtime-image)
      :state active
      :notes "FROM runtime + supercronic；外挂 crontab 文件优先，env 模式兜底。")

(node :id ci-workflow
      :label "GitHub Actions CI"
      :layer interaction-shell
      :crate rss-ai-news
      :path ".github/workflows/ci.yml"
      :kind module
      :state active
      :notes "3 个并行 job：test（static + workspace）/ test-pg（postgres + sqlite + release）/ docker-build。")

(node :id acceptance-matrix-cli
      :label "Rust acceptance matrix CLI"
      :layer development-tooling
      :crate rss-ai-news-acceptance
      :path "tools/acceptance/src/"
      :kind module
      :downstream ()
      :state active
      :notes "零 product-crate 依赖；通过 Cargo/.ci/product CLI/PostgreSQL/Docker/release identity 外部边界编排 local/full profiles。")

(node :id release-workflow
      :label "GitHub Actions Release"
      :layer interaction-shell
      :crate rss-ai-news
      :path ".github/workflows/release.yml"
      :kind module
      :state active
      :notes "push tag v* 触发；同时 push runtime + scheduler 两套镜像到 GHCR，最后由 github-release job 创建 GitHub Release（正文取 release report 的 release-notes 段）。")
