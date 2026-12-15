# Rust 验收矩阵 CLI

## 目的

`rss-ai-news-acceptance` 是仓库级、Rust-native 的验收编排器。它把分散的 Cargo、CLI、SQLite、PostgreSQL、Docker 与 release identity checks 组织为可枚举、可单跑、可生成 JSON evidence 的 lanes；不复制业务实现，也不进入 production binary。

用户操作的前置条件、反馈、数据变化及逐行测试凭据见[用户旅程矩阵](./user-journeys.md)。

## 架构边界

- 位置：`tools/acceptance/`，作为 workspace tooling crate。
- 依赖方向：只依赖通用 CLI/serialization crates；**不得依赖** `rss-ai-news-*` product crates。
- product crates、runtime image 与 scheduler image 不依赖该工具。
- runner 只通过稳定边界验收系统：Cargo commands、`.ci` policy scripts、编译后的 `rss-ai-news` CLI、PostgreSQL URL 与 Docker CLI。
- 业务 truth 仍由 product tests、acceptance cases 与 CI workflows 持有；runner 负责 orchestration 和 evidence，不重写业务断言。

这保证高内聚低耦合：验收编排集中在一个 tooling crate，业务层不感知验收基础设施；任一 lane 可被替换而不改写 product flow。

## CLI contract

```bash
# 枚举 lanes / profiles
cargo acceptance list
cargo acceptance --format json list

# 零副作用地查看计划
cargo acceptance run --profile local --dry-run
cargo acceptance run --profile full --dry-run

# 本机可复现的 pre-tag matrix
cargo acceptance run --profile local --expected-version 0.12.0

# 完整 matrix；缺 Docker / DATABASE_URL / PostgreSQL 时必须失败
DATABASE_URL='postgres://...' \
  cargo acceptance run --profile full --expected-version 0.12.0

# 单 lane，适合 CI 或故障复现
cargo acceptance run --lane static
cargo acceptance run --lane workspace
cargo acceptance run --lane sqlite --expected-version 0.12.0
cargo acceptance run --lane postgres
cargo acceptance run --lane docker
cargo acceptance run --lane release --expected-version 0.12.0
```

`--lane` 可重复；显式 lanes 与 `--profile` 互斥。默认 profile 为 `local`。默认收集全部选中 lane 的结果；`--fail-fast` 可在首个失败后停止。

### 一次性 PostgreSQL 全量验收

在本地 Docker 和 Docker Compose 可用、允许绑定环回端口的环境执行下列命令。需要 Python 3.10+。目标为仓库外的新目录。

```sh
python3 -B tools/acceptance/full.py "$(mktemp -d)/evidence"
```

脚本先清除继承的数据库地址，生成 `plan.json`。随后用[独立 Compose 配置](../../tools/acceptance/fixtures/postgres.compose.yaml)和随机项目名启动 PostgreSQL 16 容器，仅映射至本机环回随机端口。它只用于迁移和深查，PG 存储和 CLI 旅程另用 Testcontainers 创建临时 PG16。脚本用新凭据运行同一候选的 `cargo acceptance --format json run --profile full`，按确切容器 ID 清理。最后用 `.ci/check_acceptance_receipt.py` 对照计划检查六通道 `receipt.json`。输入范围、运行前后摘要、命令退出码、原始 JSON 摘要见脚本和 `run.json`。当 Docker 不能启动时仍收集其它通道，PG 缺少前提会失败，脚本退出非零。macOS 默认保留 release 构建依赖符号。显式设置 `CARGO_PROFILE_DEV_DEBUG=0` 时同样保留 dev 构建依赖符号，避免本机 SQLx 过程宏加载失败。

每个通道在 `run.json` 的 `lanes` 下列出计划数、通过数、失败 ID、明确跳过的 ID 和未出现在回执中的 ID。最后一类常见于前提检查失败。重复或计划外步骤会使汇总失败。汇总只负责定位，放行还需全部通道、独立校验、输入一致性和一次性 PG 清理成功。清理失败时记录尚待核对的容器 ID，仍执行回执校验。

### 历史 AI 回填

[用户旅程表](./user-journeys.md)已有 76 条旅程，引用 191 个不同测试名。J-73 至 J-76 在双库验证预取早到、503 退还、在途判断和 LLM 响应前的分类发布保护。J-71 和 J-72 在双库验证离线暂缓、缺凭据观察和过期判断的实际投递。J-69 与 J-70 覆盖逐条终结旧任务。J-60 至 J-68 验证 Jev 筛稿、放行、诊断和过期快照归属。J-51 至 J-59 覆盖标签重入、输入缺失、重试、回退、租约、0014 至 0016 升降级、完整表清单和深度检查。每个通道只从自己的成功测试进程取证。

| 可独立执行的通道 | 验证内容 |
|---|---|
| `sqlite` | `sqlite-journey-tests` 从旅程表生成去重排序后的 `--exact` 列表，运行 13 条旅程的 28 个测试。`ai-backfill-blocked` 另用发布版 CLI 和临时库，检查地址漂移、误标普通任务、重启、请求重建和定义损坏。另有 `jev-observe-query` 检查只读统计的分母与去重，`stale-snapshot-batch` 检查分类限额和目标时区跨日。均无需监听端口。 |
| `workspace` | 全工作区测试照常执行。`ai-backfill-probe` 用临时 SQLite 和环回 HTTP 接收实际发送的请求，核对两轮请求体与版本、队列及逐次尝试摘要，验证另一分类的普通任务与旧任务阻断。`ai-delivery-probe` 对照尝试日志故障与实际收件，覆盖 307、首选应答后证据或租约变化、备用请求剩余租期不足、仅余发送记录的重试。`jev-screening-probe` 在同批合成文章上对照 Jev、LLM、数据库和本地成稿，含在线 top_k 的两侧份额、观察模式与强制模式的 401、429、503 故障。模拟传输不能替代实际收件。 |
| `postgres` | `postgres-storage-tests` 独立核对 J-58 的 0014 至 0016 升级、保护性拒绝降级、可降级场景与再升级。`postgres-journey-tests` 为实际 CLI 在 PG16 上运行的旅程取证。 |

六通道当前共 164 步，含 76 条用户旅程。独立核对时，用同一构建目录执行以下脚本。保留 JSON 时将标准输出写到仓库外的独立文件。随机端口的环回 HTTP 不涉及付费模型。

```sh
cargo build --release --locked --bin rss-ai-news
for probe in ai_backfill ai_backfill_blocked pinned_delivery jev_screening jev_observe stale_snapshots; do
  python3 -B "tools/acceptance/probes/$probe.py" "${CARGO_TARGET_DIR:-target}/release/rss-ai-news" || exit 1
done
```

运行 `python3 -B tools/acceptance/probes/ai_backfill.py target/release/rss-ai-news` 可单独查看 HTTP 实收明细。无环回权限时可运行 `python3 -B tools/acceptance/probes/ai_backfill_blocked.py target/release/rss-ai-news` 复核阻断和数据保留。静态通道另跑回执、一次性数据库和前提失败反例。若 `docker info` 失败，相关通道停止后续构建与测试。未指定 `--fail-fast` 时其余通道继续。

## Profiles 与 lanes

| Lane | local | full | 责任 |
|---|---:|---:|---|
| `static` | ✓ | ✓ | rustfmt、Clippy、rustdoc（`RUSTDOCFLAGS=-D warnings`）、swallowed-error、dependency policy、release 镜像策略脚本测试（含真实适配器 `release-registry.sh` 的 stub-curl + stub-docker 用例，需 `jq`；GitHub `ubuntu-latest` runner 预装）、GitHub Release 策略脚本测试（`release-github`，假 GitHub）、scheduler entrypoint 测试、工具链 pin 一致性（`toolchain-pins`） |
| `workspace` | ✓ | ✓ | workspace locked build/test、公开命令清单与逐旅程测试结果 |
| `sqlite` | ✓ | ✓ | release binary、SQLite migrate run/check、离线具名旅程、回填阻断和 CLI 输出检查 |
| `postgres` |  | ✓ | 存储层 PostgreSQL 测试、具名真实 CLI 用户旅程、migrate 与 doctor 深度诊断。要求一次性 PostgreSQL 的 `DATABASE_URL` 与 Docker；故障恢复旅程自建 PG 16 容器 |
| `docker` |  | ✓ | runtime/debug/scheduler build 与 container smokes |
| `release` | ✓ | ✓ | workspace/lock/binary/README/version identity、部署镜像版本（compose `RSS_AI_NEWS_VERSION` 默认值与部署文档示例，`deployment-versions`；compose 另单独校验
`services.rss-ai-news-scheduler.image` 的实际值必须恰为 `ghcr.io/develata/rss-ai-news:${RSS_AI_NEWS_VERSION:-<候选>}-scheduler`，
注释不算数，`0.10.4-rc.1` 之类整段 tag 不再按数字前缀读成 `0.10.4`）、候选版本 release report 的 GitHub Release 正文段（`release-notes`）与 Git diff check |

`toolchain-pins` 与 compose 镜像检查是**按行扫描**，只防本仓库文件的无意漂移，不防刻意绕过（R3-9 / R3-10，按决议仅文档化，
不引入 YAML 解析器）：前者不解析 GitHub 的 env 作用域，job / step 级 `env` 对 `RUST_TOOLCHAIN` 的覆盖（块状或行内）配合
`${{ env.RUST_TOOLCHAIN }}` 输入查不出；后者只认本仓库的块状写法，行内映射、anchor / merge key、`x-*` 扩展字段可以让扫描
读到的值与 `docker compose config` 实际解析出的服务镜像不同。这类改动靠 review 拦截。

Docker 通道的 `docker-rollback-runbook` 从排障手册直接读取两段回滚命令，在临时 Compose 服务中执行。它核对所选 SQLite 库、每次维护的独立 JSON 和退出码、带空格和中文的报告文件哈希，以及文件缺失时的非零回执。[回滚证明脚本](../../docker/runbook-compose-test.py)

## CLI JSON 输出契约 gate

`full` 的 PostgreSQL smoke 使用调用者提供的一次性 `DATABASE_URL`。workspace 测试子进程将该变量设为空，使各用例使用自己的数据库夹具。专门验收数据库覆盖规则的用例仍自行设置显式 URL。

SQLite lane 用真实 release binary 运行八条无网络 JSON 用例，断言 stdout **恰好一个 JSON 文档**且
`status` 与退出码一致（见 [plan/11 §5](../plan/11-error-and-recovery.md)）：

| step | 命令 | 期望退出码 |
|---|---|---:|
| `json-contract-publish-empty` | `--category ai publish --local-only`（无候选） | 0 |
| `json-contract-reindex-abort-missing` | `reindex --abort 999999` | 1 |
| `json-contract-rebuild-report-missing` | `--category ai rebuild-report --publish-id 999999` | 1 |

smoke 配置的 `local_output_dir` 被改写到一次性工作区内，任何 publish smoke 都不写仓库目录。

其余五条分别检查 `publish-audit-empty`、`publish-audit-refused`、`publish-maintenance-clean`、`backfill-extract-empty` 和 `replay-missing-artifact`。每条根据固定输入断言命令名以及 summary 或 errors 中的具体字段。stdout 被截断、多出第二个 JSON 文档或退出码与反馈矛盾均为失败。

## `recent-entries` opt-in gate

SQLite lane 必须用真实 release binary 验证两种调用：

1. 省略 `--published-after`：成功 JSON 中 `summary.published_after == null`；
2. 显式传入 RFC3339 cutoff：成功 JSON 回显同一 instant。

因此 publication-time filtering 是 consumer opt-in；仅存在该 CLI 参数不会改变默认查询。

## 输出与失败语义

- `pretty`：输出 lane/step 状态与失败日志 tail。
- `json`：stdout 只输出一个 schema-versioned report；child output 被有界截断后放入 step evidence，不污染 JSON envelope。
- failure evidence 在截断前按 explicit child env secret、敏感 inherited parent env snapshot、URL userinfo、敏感 key assignment 与 Bearer token 做独立 redaction；tooling 不依赖 product observability crate。
- 所有选中 lanes passed：exit `0`。
- 任一 lane failed、prerequisite 缺失或 contract mismatch：exit `1`。
- CLI 参数错误：Clap exit `2`。
- `--dry-run` 不执行 Cargo、Docker、product CLI，不创建 smoke workspace 或数据库。
- `--fail-fast` 在首个失败后不创建后续 smoke config/database；已经创建的 exact-name Docker resources 仍无条件 cleanup。
- child Cargo 默认沿用 Cargo 自身设置，与日常开发构建共享 target 缓存。`--low-resource` 显式启用
  `CARGO_BUILD_JOBS=1`、`CARGO_INCREMENTAL=0`、`CARGO_PROFILE_DEV_DEBUG=0`，用于小 volume 降低并行 linker
  与 incremental artifacts 的资源峰值；它会改变 Cargo 指纹、触发全量重编，调用方已显式设置同名变量时不覆盖。
  macOS 的 `--low-resource` 另外为构建依赖设置 `CARGO_PROFILE_DEV_BUILD_OVERRIDE_STRIP=none` 和 `CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none`，不改变产品的符号剥离设置。
  实测（本机、依赖已缓存、仅重编 workspace crates）：`static+sqlite+release` 由强制串行时的 821s 降至 114s。
- 子进程输出按流只保留末尾 4 MiB（截断时标记，契约检查拒绝截断输出）；每个 step 有墙钟上限
  `--step-timeout-secs`（默认 3600），超时即按 POSIX `ps -A -o pid= -o ppid=` 快照自底向上 best-effort 杀掉该 step 的进程树并判失败
  （Linux / macOS；Windows 仅杀直接子进程）。独立 Docker 清理步骤至少保留 15 秒用于停机和移除网络，即使普通步骤的上限更短。子进程退出后若有遗留后台进程占住输出管道，管道等待在 deadline 后
  另给约 2 秒宽限（清理本身不另设硬上限），随后判 `pipes_held` 失败并保留已读输出；该遗留进程已脱离进程树，
  不会被杀。docker lane 等待 scheduler smoke job 时的每次 `docker logs --tail 200` 轮询也走同一受限执行
  （上限取 75 秒总期限剩余时间与 `--step-timeout-secs` 的较小者），卡住的轮询不会越过期限与 cleanup（R3-15）。
  `docker-scheduler-job-contract` 只看期限内是否见到标记（R3G-S15）：一次轮询只有退出 0、管道已关闭、未超时且在总期限之前返回时，其输出中的
  标记才算数（受限执行每 50 ms 先查退出再查超时，期限刚过时退出的轮询仍会报告未超时，R4-8）；失败时再读一次 `docker logs --tail 50`（限 10 秒）
  放进错误信息，仅作诊断，不参与判定（原先期限后的无界 `docker-scheduler-logs` step 已移除）。
  连接终端时保留前台进程组，Ctrl-C 同时送达正在运行的构建。三个标准流均未连接终端时，Unix 子进程使用独立进程组；超时还会在回收直接子进程前通知该组，覆盖 `ps` 不可用时的同组后代。自行脱离该组的进程仍受快照能力限制。
  只有容器启动命令成功后才轮询任务日志。
- 产品 CLI smoke 在一次性工作区内运行（`cwd` 为该目录，不读仓库根 `.env`），并清除产品固定读取的环境变量
  （`DATABASE_URL`、`OPENAI_API_KEY`、`OPENAI_BASE_URL`、`GITHUB_TOKEN`、`RSSHUB_*`、`HTTP(S)_PROXY`）；
  分类 `api_key_env` 引用的动态变量不在清除范围内（smoke 配置不启用该覆盖，也不执行 AI）。postgres lane
  只显式传入 `DATABASE_URL`。
- 失败证据（step stdout/stderr 与 check 错误）统一走 redaction。

## Deterministic boundary

该矩阵不拿真实 feed、AI provider 或 GitHub publish credentials 做 tag gate：这些表面具有外部波动和真实写入副作用。它们由 mock/integration tests、部署侧 smoke 与 release image read-back分别验证。`full` 表示仓库可自动、可重复的完整功能矩阵，不表示对第三方服务做生产写入。

## CI 与 release

CI 仍以 `.github/workflows/ci.yml` 的三个并行 jobs 为执行真相源：`test`（static + workspace）、`test-pg`（postgres + sqlite + release）与 `docker-build`（覆盖 docker lane）。前两个 job 将 JSON 计划和执行回执一起保存为 artifact（名称含本次 checkout 对应的 GitHub SHA 与 run attempt），有失败步骤也保存。docker-build 在 job 日志中保留 Compose 与镜像 smoke 的结果。

两个上传 JSON 的 Ubuntu job 都先用同一候选 runner、同一组通道生成 dry-run 计划，再实际执行。校验脚本要求版本相同、通道与步骤顺序、步骤 ID、命令及参数与计划一致，并逐项通过。只允许执行器生成的容器和镜像名中的进程号、临时目录名中的进程号与时间戳跨次改变，同一轮内各步必须保持一致。脱敏的环境变量按键名核对。每个步骤保留 `expected_exit_code` 和 `exit_code`。计划中实际退出码为空，执行时须匹配计划的整数退出码，内部检查两项均为空。带错误的通过回执会被拒绝。旅程回执还要保留 `command` 中的具名测试清单，与计划及当前旅程表逐项一致。旧版精简回执只供历史查阅。每条旅程之前必须有成功的对应测试进程。SQLite 的精确测试名过滤列表另与旅程表核对。删掉 PostgreSQL 旅程、拿另一通道的 ID 替代，都会使校验失败。Docker 镜像 CI job 用 buildx、容器 smoke 和 Compose 日志验收。执行失败时仍尝试校验与上传，保留失败退出码。可用 `python3 -B .ci/test_acceptance_receipt.py` 单跑反例。[CI 回执校验器](../../.ci/check_acceptance_receipt.py)

Tag 前必须：

1. 在 candidate commit 运行 `local` profile；
2. push candidate commit，确认 exact-SHA 三个 CI jobs 全绿（由 CI 执行 PG/Docker lanes）；
3. 运行 `release` lane，确认 `--version`、workspace version、Cargo.lock 与 README 均为候选版本；
4. 再创建 annotated stable tag。
