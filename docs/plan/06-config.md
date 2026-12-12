# 06 — 配置

本章详解三层配置体系：`.env`（密钥）/ `app.toml`（全局）/ `categories/*.toml`（分类）。

配置是宪法 §3.4 单一真相源在"运行时输入"维度的体现：除 CLI 覆盖项和本章明确列出的保留字段外，配置行为由这三类文件决定。

## 1. 边界

本章覆盖：
- 三层文件的字段范围与解析顺序
- `schema_version` 校验
- RSSHub 占位符 `{RSSHUB}` / `{RSSHUB_BASE_URL}` 运行时展开
- `[ai].enabled × [publish].include_unscored` 真值表
- CLI 覆盖（`CliOverrides`）的有效字段
- `validate-config` 子命令的两类检查
- `config_sha256` 作为版本指纹

**不覆盖**：
- 配置如何注入 RunContext → [./09-cli-and-runtime.md](./09-cli-and-runtime.md)
- 各能力章节内的字段语义细节 → 各章
- rule_versions 表与版本化驱动 → [./05-storage.md](./05-storage.md) §8
- 部署侧（compose/Docker 注入 env）→ [./12-deployment.md](./12-deployment.md)

## 2. 三层文件分工

| 文件 | 作用域 | 含密钥？ | 加载 |
|---|---|---|---|
| `.env`（或 `--env-file`） | 全局密钥与外部端点 | 是 | `crates/config/src/env.rs::load` |
| `app.toml`（`--config-dir/app.toml`） | 全局非密钥设置 | 否 | `crates/config/src/loader.rs::load_inner` |
| `categories/*.toml` | 每个分类的 sources + override | 否（rsshub_access_key 例外） | 同上 |

加载顺序：env → app → categories → 合并 `CliOverrides` → 计算 `config_sha256` → `validate::*`。

## 3. `.env` 字段

固定字段由 `EnvConfig` 显式枚举；此外 `.env` 文件**全量键值会被保留**（私有、Debug redact），
供板块 `api_key_env` 动态解析（`EnvConfig::resolve_secret(name)`，W14-B，
见 [./14-ai-fallback.md](./14-ai-fallback.md) §B.2）。**进程环境不被注入**。

```rust
pub struct EnvConfig {
    pub openai_api_key: Option<SecretString>,
    pub openai_base_url: Option<String>,
    pub github_token: Option<SecretString>,
    pub rsshub_base_url: Option<String>,
    pub rsshub_access_key: Option<SecretString>,  // 全局 RSSHub key fallback
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub database_url: Option<String>,             // 优先于 [database].sqlite_path
}
```

加载规则（`env.rs::value`）：
1. 优先读进程环境变量
2. 否则读 `.env` 文件（`dotenvy::from_path_iter`），同 key 多次出现取最后一次
3. 空字符串视为未设置

密钥字段（`*_api_key` / `*_token` / `*_access_key`）包装为 `SecretString`，`Debug` 输出固定为 `***`，
防止 tracing/log 整体格式化时泄漏（见 `env.rs::tests::env_secret_fields_redact_in_debug_output`）。

## 4. `app.toml` 字段

由 `AppConfig` 严格定义。完整字段见 [`crates/config/src/app.rs`](../../crates/config/src/app.rs)，
分段如下：

| 段 | 字段范围 | 必需 |
|---|---|---|
| 顶层 | `schema_version`（必须 = `"1"`） | 是 |
| `[database]` | `driver` ∈ {`sqlite`, `postgres`} / `sqlite_path` / `max_connections` / `busy_timeout_ms` | 是 |
| `[http]` | UA / 超时 / 重试 / 并发数 | 是 |
| `[ai]` | `enabled` / 模型 / token / 温度 / `[ai.rate_limit]` | 是 |
| `[publish]` | GitHub 目标 / `local_output_dir` / `include_unscored` / `max_items_per_report`（`NonZeroU32`）/ `min_importance_score`（`Score0To100`）/ 入库稿龄 `candidate_window_days`（0 或省略保留历史）/ 日报选稿 `candidate_window_hours`（默认 48） | 是 |
| `[publish.template]` | `path_template` / `frontmatter_template` / `report_template` / `item_template` | 是 |
| `[dedup]` | `enable_link_dedup` / `enable_content_dedup` / `link_normalizer_version`（均为保留字段，见下文 warning 表） | 是 |
| `[extractor]` | `strategy_order` / `max_body_bytes`（HTML 抓取上限）/ `feed_max_body_bytes`（feed 抓取上限，可缺省→回退 `max_body_bytes`）/ `min_body_chars` | 是（`feed_max_body_bytes` 可缺省） |
| `[lease]` | fetch / ai / publish 三个 lease 时长 + 回收间隔 | 是 |
| `[retry]` | feed / ai / publish 各自 `max_attempts` | 是 |
| `[runtime]` | `max_batches_per_run`（默认 10；`0` = 不限） | **可缺省** |
| `[artifact]` | `retention_policy` / `sample_rate` / `inline_threshold_bytes` / `file_storage_dir` / `ttl_days` | 是 |
| `[observability]` | `log_level` / `log_format` / `log_file` / `enable_metrics` / `metrics_bind` | 是 |

类型层不变量（写在结构体上而非运行时校验）：
- `max_items_per_report: NonZeroU32` — `0` 在反序列化阶段直接失败（避免 `LIMIT 0` 静默丢数据）
- `min_importance_score: Score0To100` — 越界值在反序列化阶段失败
- `runtime` 用 `#[serde(default)]`：旧 `app.toml` 无 `[runtime]` 段时仍能解析（`tests::missing_runtime_block_falls_back_to_default`）
- `feed_max_body_bytes: Option<u64>`（`#[serde(default)]`）— feed 下载体上限与 HTML 抓取上限（`max_body_bytes`）解耦。缺省（`None`）时 `ExtractorConfig::effective_feed_max_body_bytes()` 回退到 `max_body_bytes`，旧配置行为零变化。动机：把全文嵌进 feed 的源（GitHub `releases.atom` 等）体积远超文章页，需要更高 feed 上限；共用一个 knob 会连带放大每篇 HTML 抓取的内存/带宽天花板。设置时按正值校验（`Some(0)` 会让 feed 永远 `too_large`）。

## 5. `categories/*.toml` 字段

每个文件代表一个分类。由 `CategoryConfig` 定义，结构：

```toml
schema_version = "1"

[category]
key = "ai"
display_name = "AI"
priority = 10

[category.ai_override]   # 可选：覆盖 [ai] 的子集
prompt_template = "...{title}...{body_text}..."  # 占位符 {title} / {body_text} / {category_key}；
                         # 省略或空串 = 内置默认模板。见 ./03-ai.md §3
max_input_chars = 12000
model = "gpt-4o"         # 空串 "" = 继承全局 [ai].model（trim 后为空即继承）
fallback_models = ["gpt-4o-mini", "deepseek-chat"]  # 可选：覆盖全局 fallback 链。
                         # 省略(None)=继承全局；[]=显式禁用；非空=覆盖。见 ./14-ai-fallback.md
base_url = "https://api.deepseek.com/v1"  # 可选：板块独立 endpoint。空/省略 = 继承
                         # 全局 OPENAI_BASE_URL。见 ./14-ai-fallback.md §B（W14-B）
api_key_env = "DEEPSEEK_API_KEY"          # 可选：板块独立 key 的 env 变量名引用
                         # （key 本身绝不入 toml）。空/省略 = 继承全局 OPENAI_API_KEY
reasoning_effort = "low" # 可选：推理档位。省略 = 继承 [ai].reasoning_effort（全局也省略 =
                         # 不发该字段）；"omit" = 本板块不发。见 ./03-ai.md §2.1

[category.publish_override]   # 可选：覆盖 [publish] 的子集
max_items_per_report = 50
min_importance_score = 0     # 0 = 显式无下限（None 才表示继承）
include_unscored = true
path_template = "custom/{category_key}/{YYYY}/{YYYYMMDD}.md"

[[sources]]
key = "openai_blog"
display_name = "OpenAI"
feed_url = "{RSSHUB}/openai/blog"
feed_kind = "rsshub"            # rss | atom | json_feed | rsshub
priority = 10
enabled = true
```

`PublishOverride` 字段全部 `Option`，**`None` = 继承全局**，`Some(...)` = 覆盖。
`min_importance_score` 用 `Option<Score0To100>` 而非 `Option<u8>`：W2-B-1 旧实现把 `try_new` 失败
折叠为继承默认，掩盖配置错误，现已在反序列化层硬失败（见 `category.rs` 注释）。

## 6. CLI 覆盖

`CliOverrides`（[`crates/config/src/overrides.rs`](../../crates/config/src/overrides.rs)）承载
**全局**可被 CLI flag 覆盖的字段，由 `apply_to_app` 写回 `AppConfig`：

| 字段 | 覆盖目标 | 来源 flag |
|---|---|---|
| `db_path: Option<PathBuf>` | `database.sqlite_path` | `--db-path` |
| `log_level: Option<String>` | `observability.log_level` | `--log-level` |
| `log_format: Option<String>` | `observability.log_format` | `--log-format` |
| `timezone: Option<String>` | `publish.target_timezone` | `--timezone` |
| `category_filter: Option<String>` | `categories_filtered()` 过滤器（不写入 app） | `--category` |
| `dry_run: bool` | 运行期 sentinel（不写入 app） | `--dry-run` |
| `max_batches: Option<u32>` | `runtime.max_batches_per_run`（`Some(0)` 表示不限） | `--max-batches` |

**子命令级**参数（如 `publish --local-only`、`ai-run --batch-size`、`run --ai-off` 等）
由各子命令在 args 结构体中单独读取，**不进入** `CliOverrides`、**不**参与 `config_sha256`。

`CliOverrides` 全局字段在 `loader::load_inner` 中通过 `apply_to_app` 写入 `AppConfig`，
随后整个 `CliOverrides` 仍保留在 `LoadedConfig.cli_overrides` 供下游引用。
`config_sha256` 的输入是**原始 toml 文本**（`app.toml` + `categories/*.toml`），
**不**涉及 override 后的 `AppConfig` 字段，因此 CLI 临时覆盖不会影响指纹。

## 7. RSSHub 占位符

`feed_url` 中的 `{RSSHUB}` 与 `{RSSHUB_BASE_URL}` 是**两个等价别名**，运行时由
`crates/config/src/rsshub.rs::expand_base_placeholders` 替换为 `EnvConfig.rsshub_base_url`，
末尾斜杠会被 `trim_end_matches('/')` 清理。

校验侧：当 source URL 含任一占位符，必须设置 `RSSHUB_BASE_URL`，否则
`run_general_checks` 报错（`validate.rs::tests::rsshub_placeholder_without_base_url_fails`）。

结构校验（`run_structural_checks`，`load_skip_env_checks` 使用）对含占位符的 URL 只要求非空，**不**解析：替换是纯字符串
拼接，同一模板是否合法取决于 base（`{RSSHUB}:notaport/feed.xml` 接在 `https://hub.example` 后是非法端口，接在
`https://hub.example/prefix` 后是合法路径），任何固定探针 base 都会误拒用真实 base 合法的配置（R3G-B5，2026-11-22）。
字面 URL（不含占位符）仍须能解析。用环境里的 `RSSHUB_BASE_URL` 展开后的 URL 必须是 HTTP 抓取器能请求的 URL——能解析、
scheme 为 `http` / `https`、有 host——这属于 ingest 的前提（R3-5 / R3G-B5）：`config::load` / `validate-config` 在展开前检查
（`collect_source_env_checks`），ingest preflight 在加载展开后检查（`collect_effective_feed_url_checks`；loader 在
`SourceSecrets` 里记下哪些 source 由占位符展开，只对这些 source 要求 http(s) + host，字面 URL 的契约不变）。两者都只看
`--category` 范围内的启用 source，报 `sources[i].feed_url` 并提示检查 `RSSHUB_BASE_URL`（不回显 URL）。因此已设置但
不可用的 `RSSHUB_BASE_URL`（缺协议的 `feeds.internal`，或被解析成自定义 scheme `feeds.internal`、无 host 的
`feeds.internal:1200`）只让 ingest 失败（exit 78），`run` 的 ai-run / publish 与不抓 feed 的命令（`migrate` 等）照常执行。
锁定测试：`validate.rs::tests::structural_checks_ignore_invalid_rsshub_base_url_expansion`、
`structural_checks_accept_a_template_whose_validity_depends_on_the_base`、
`general_checks_accept_a_port_like_suffix_after_a_path_prefixed_base`、`general_checks_reject_a_port_like_suffix_after_a_bare_base`、
`general_checks_reject_an_invalid_rsshub_base_url_expansion`、`general_checks_reject_an_expansion_without_an_http_scheme`、
`ingest_command_checks_reject_a_feed_url_broken_by_expansion`、`ingest_command_checks_reject_an_expansion_without_an_http_scheme`、
`loader.rs::tests::custom_scheme_rsshub_expansion_fails_validate_config_and_ingest_only`、
`crates/cli/tests/run_cmd_tests.rs::run_with_invalid_rsshub_base_url_still_publishes_stored_articles`。

设计原因：让 categories/*.toml 可入仓不携带部署信息，部署侧只需在 `.env` 注入一次。

每 source 还可单独配置 `rsshub_access_key`，落到 `SourceSecrets`（`loader::SourceSecrets`），
不暴露到 `CategoryConfig.sources[i]` 字段，避免日志/Debug 泄漏。
详见 [../adr/0007-rsshub-secret-runtime-expansion.md](../adr/0007-rsshub-secret-runtime-expansion.md)。

### 7.1 source `key` 改名 / 删除的生命周期（孤儿行）

`feed_sources` 行以 `(category_key, source_key)` 为身份。`ingest` 的 `resolve_source`
按此身份只做 **per-source UPSERT**：改名（旧 key→新 key）等价于"删旧 source + 加新
source"，于是 ingest 会**新建**新 key 的行，而旧 key 的行**不会被 ingest 触碰**——
它成为"孤儿"（仍 `Active`，但配置里已无对应 source）。删除 source 同理留下孤儿。

这是有意的边界划分：ingest 只认单个 source 的同步，**不持有整集视图**，因此不负责
对账归档；归档孤儿由 `reindex --target categories` 负责（它一次读全部 categories +
全部 `feed_sources`，对配置外的 `Active`/`Paused` 行走 lease-guarded `mark_archived`）。
因 `feed_entries` / `articles` 有 FK 指向 `feed_sources`，归档用 `status='archived'`
而非物理 DELETE。

操作约定（改名 / 删除 source 后）：

```bash
# 1) 先看会归档几行（只读，不写库）
rss-ai-news reindex --dry-run --target categories   # 输出 "archived: N"
# 2) 确认无误后执行归档
rss-ai-news reindex --target categories
```

不执行 reindex 不会出错，但孤儿行会一直停留在 `Active`；它已不在任何配置 source 中，
ingest 不会再为它建任务，故不再抓取，只是占着一行历史。详见
[./10-replay-and-backfill.md](./10-replay-and-backfill.md) §5.3 与
`reindex_categories`（`crates/runtime/src/flows/reindex/execute.rs`）。

## 8. `[ai].enabled × [publish].include_unscored` 真值表

| `ai.enabled` | `include_unscored` | 行为 |
|:---:|:---:|---|
| true | false | 默认。AI 必跑；评分低于 `min_importance_score` 的条目被过滤 |
| true | true | AI 必跑；评分缺失也允许进入候选（仍受 `min_importance_score` 约束） |
| false | true | AI-off 直通：`articles` 跳过 AI 阶段直接进入发布候选 |
| false | false | **运行 publish 时报错**：没有评分又不允许 unscored，候选必为空 |

校验由 `validate::checks::collect_publish_checks` 完成。AI-off 直通的实现路径详见
[./03-ai.md](./03-ai.md) §AI-off 模式。

## 9. `schema_version` 校验

`SUPPORTED_SCHEMA_VERSION = "1"`（`validate.rs`）。当前**只支持单一版本**；不匹配直接
`ConfigError::ValidationFailed`。版本升级流程：

1. 引入 `"2"` 时新增字段或破坏性变更
2. 在 `validate.rs::run_general_checks` 增加迁移分支
3. 配套写 ADR 留痕
4. 旧用户须手动 `schema_version = "2"` 后重新运行 `validate-config`

未来若引入 schema 迁移会按上述路径走。当前**没有**自动升级 toml 文件的逻辑。

## 10. `validate-config` 子命令

入口：[`crates/cli/src/commands/validate_config.rs`](../../crates/cli/src/commands/validate_config.rs)。

执行的检查分三类：

| 检查 | 函数 | 触发场景 |
|---|---|---|
| 结构性检查 | `validate::run_structural_checks` | `migrate` 等不依赖密钥的子命令 |
| 通用检查（结构 + env 必备） | `validate::run_general_checks` | 默认 `validate-config` |
| 命令专属检查 | `validate::run_command_checks(CommandKind::*)` | Publish / AiRun / Doctor 各自的额外门槛 |

`CommandKind::Doctor` **不**把"ai-run 与当前配置不兼容"视为错误（`ai.enabled=false` 是合法状态），
仅在 `CommandKind::AiRun` 分支单独拦截，返回 `ConfigError::AiRunWhileDisabled`。

诊断结构 `DiagnosticReport` 收集所有违例，**一次性**报告，而非首错即停。
错误格式见 [`crates/config/src/error.rs`](../../crates/config/src/error.rs)。

## 11. `config_sha256` 与版本指纹

`compute_config_sha256(app_toml, &[(name, content), ...])`（`version.rs`）按
`app.toml::<内容>\ncategories/<name>::<内容>\n` 拼接，对 `categories` 按 name 排序后取 SHA-256。

- 输入相同 → sha 相同（`tests::same_input_produces_same_sha256`）
- categories 顺序变化不影响 sha（先排序）
- env 变量**不**参与（密钥变化不应触发版本切换）

`config_sha256` 写入 `rule_versions` 表（`kind='config'`），CLI 启动期 seed
（`context_factory::ensure_active_config_version`）检测 active 行的
`payload_sha256` 与当前 sha 是否一致，不一致则单事务轮换（demote 旧 active →
按 sha 复用/插入 → promote）。ingest / reindex 通过 `active_rule("config")`
读取该行给 `feed_sources.config_version` 盖版本戳。完整生命周期设计见
[./16-config-versioning.md](./16-config-versioning.md)，partial unique 约束见
[../adr/0004-active-rule-resolver-partial-unique.md](../adr/0004-active-rule-resolver-partial-unique.md)。

## 12. 错误模型对接

`ConfigError`（[`crates/config/src/error.rs`](../../crates/config/src/error.rs)）→
`AppError::Config` → exit code `2`（输入错误，详见 [./11-error-and-recovery.md](./11-error-and-recovery.md) §Exit Code 表）。

校验阶段失败一律走 `ValidationFailed { report: DiagnosticReport }`，CLI 层负责将
diagnostic 列表渲染到 stderr。

## 13. 当前实现入口

| 内容 | 路径 |
|---|---|
| AppConfig 结构 | [`crates/config/src/app.rs`](../../crates/config/src/app.rs) |
| CategoryConfig | [`crates/config/src/category.rs`](../../crates/config/src/category.rs) |
| EnvConfig + 密钥 redaction | [`crates/config/src/env.rs`](../../crates/config/src/env.rs) |
| 加载主流程 | [`crates/config/src/loader.rs`](../../crates/config/src/loader.rs) |
| EffectiveConfig 合并 | [`crates/config/src/effective.rs`](../../crates/config/src/effective.rs) |
| CliOverrides | [`crates/config/src/overrides.rs`](../../crates/config/src/overrides.rs) |
| RSSHub 占位符展开 | [`crates/config/src/rsshub.rs`](../../crates/config/src/rsshub.rs) |
| Validation | [`crates/config/src/validate.rs`](../../crates/config/src/validate.rs) + `validate/checks.rs` |
| ConfigError / Diagnostic | [`crates/config/src/error.rs`](../../crates/config/src/error.rs) |
| config_sha256 | [`crates/config/src/version.rs`](../../crates/config/src/version.rs) |
| validate-config CLI | [`crates/cli/src/commands/validate_config.rs`](../../crates/cli/src/commands/validate_config.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。

## typed-decision（可选，ADR 0010）

`[decision]`（app.toml）与 `[category.decision]`（categories/*.toml）由 config 原样透传，语义在
`rss-ai-news-decision` 中（见 [./18-typed-decision.md](./18-typed-decision.md)）。两段都可省略；旧配置不受影响。
段内拒绝未知字段。

```toml
[decision]
enabled = false                        # 缺省 false
provider = "laya"                      # 有此段即必填："laya" | "jev"
base_url = "http://laya.internal:8080" # enabled 时必填；不得含用户信息、query、fragment；Jev: https://api.typesafe.ai
api_key_env = "LAYA_API_KEY"           # enabled 时必填；只写 env 变量名
model = "multilingual"                 # enabled 时必填；Laya: multilingual|english|typed-decisions（不允许 auto）；Jev: jev-1.13.0
request_timeout_seconds = 10           # 缺省 10，1..=60
max_state_chars = 6000                 # 缺省 6000，1..=200000
laya_max_len = 2048                    # 仅 Laya；缺省 2048，512..=8192
# 以下只被 decision-run 使用（ADR 0011）
concurrency = 2                        # 缺省 2，1..=8：一个窗口同时在途的请求数
lease_seconds = 120                    # 缺省 120，30..=3600；须 ≥ request_timeout_seconds + 25
max_attempts = 3                       # 缺省 3，1..=10
max_requests_per_run = 100             # 缺省 100，1..=10000；不带 --category 时须 ≥ concurrency × 有问题的板块数
window_hours = 48                      # 缺省 48，1..=8760：候选文章的时间窗口
raw_response = "on_failure"            # on_failure（缺省）| always | never：2xx 原始响应留档
raw_response_ttl_days = 30             # 缺省 30，0..=3650；0 = 永久保存

[[category.decision.questions]]        # 省略或空列表 = 该板块不调用
id = "q_marketing"                     # [a-z0-9_]，板块内唯一
type = "noul"                          # noul | choice | score
instructions = "这篇是否主要是厂商营销或公关稿？"
# noul 可选 yes / no（各自可省）；choice 用 options = [{ label, description? }]（2..=20）；
# score 用 levels = [...]（从低到高，Jev ≤ 10，Laya ≤ 50）
```

validate-config 规则与 warning（`decision_inert`、`decision_model_alias`、`decision_unused_field`、
`decision_budget_below_round_one`）见 plan/18 §6。
启用时只检查 `api_key_env` 所指变量是否存在（进程环境优先，`.env` 后备，空白视为缺失），不读取、不回显其值。

## 独立能力与保留字段（2026-09-10）

单阶段命令的凭据 gate 只针对该命令实际调用的能力；结构/schema 错误仍统一 fail-fast。
完整 run/validate-config 检查整套配置。EnvConfig Debug 不打印可能带凭据的 URL/proxy，
dotenv 语法错误不回显原始行。

兼容字段仍接受解析。`validate-config` 对偏离 `configs/app.toml.example` 示例基线的字段
输出非致命 warning（`code=inert_config`、`field`、固定 `message`；不回显用户值），保持 exit 0。
JSON 增加非空 `summary.warnings`；空列表不序列化，既有 aggregate 字段保留。
示例基线静默不表示这些值已实施。这不是运行限流或重试保证，也不因 warn 自动修改配置。CLI 启动日志参数已生效，诊断读取
原始 TOML 的 observability 值，避免被 CLI 默认值覆盖后漏报。

| 字段 | 示例基线 | 当前实际行为 |
|---|---|---|
| `ai.rate_limit.requests_per_minute` / `tokens_per_minute` | `60` / `0` | 无 RPM/TPM limiter；并发上限不等价于时间窗口限流 |
| `http.max_retries` / `retry_backoff_base_ms` | `3` / `1000` | 不驱动 HTTP 内层重试；task 重试走 `[retry]` 和后续 run，AI 模型 fallback 仍按独立预算执行 |
| `dedup.enable_link_dedup` / `enable_content_dedup` | `true` / `true` | 数据库去重始终启用，false 无效 |
| `dedup.link_normalizer_version` | `"1"` | 只有一个内置链接规范化实现，该值不选择任何版本（仍参与 config sha） |
| `artifact.inline_threshold_bytes` / `file_storage_dir` | `65536` / `data/artifacts` | 全部 inline；没有文件分流，doctor 也不使用该目录参数 |
| `artifact.retention_policy=debug_only` | 非默认值 | 尚未实现：feed/html 不留档（AI 原始响应不受策略控制，见 plan/10 §3）；使用该值即 warn |
| `lease.reclaim_interval_seconds` | `120` | 无间隔计时器，目标 flow 启动时执行 lease maintenance |
| `observability.log_level` / `log_format` / `log_file` | `info` / `pretty` / 空字符串 | CLI 初始化不读 TOML；使用 `--log-level`（或 RUST_LOG）、`--log-format`、`--log-file` |
| `observability.enable_metrics` / `metrics_bind` | `false` / `127.0.0.1:9090` | CLI 初始化不读 TOML；使用 `--metrics-bind` 启动并指定端点 |

本轮不移除字段、不新增 governor 或 HTTP 重试层。删除兼容字段需后续独立的配置迁移说明。

**分类 prompt warning（2026-10-16）**：`[ai].enabled=true` 时，`validate-config` 对每个分类的生效模板
（§5 `prompt_template`，省略 / 空串 = 内置默认模板）检查，并在 ai-run 每次运行时以日志 warn 输出：

| 条件 | message 要点 |
|---|---|
| 不含 `{body_text}` | 正文不会发送给模型 |
| 不含 `{title}` | 标题不会发送给模型 |
| 含 `{标识符}` 但不是三个支持的占位符 | 原样发送 |

warning 为 `code=prompt_template`、`field=category.ai_override.prompt_template`，并带 `category`
字段（app 级 warning 无此字段）；message 固定，不回显模板内容。"标识符"指 ASCII
`[A-Za-z_][A-Za-z0-9_]*` 紧接 `}`；JSON 示例、`{ title }`、`{摘要}` 等不触发。不阻断运行（exit 0）。
Artifact 的存储、TTL 与引用处理以 [10-replay-and-backfill.md §3](./10-replay-and-backfill.md#3-raw_artifacts-留档策略) 为准。

## 可选筛稿和旧快照终结

分类文件的 `[category.screening]` 及可选 `approval`、`routes` 见[筛稿配置](./18-typed-decision.md#9-正式筛稿)。应用 `[publish].stale_snapshot_hours` 只接受正整数，省略时关闭[旧快照终结](./04-publish.md#旧快照自动终结)。
