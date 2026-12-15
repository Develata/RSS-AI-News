# CLI 速查表

`rss-ai-news <global-flags> <subcommand> <subcommand-flags>`。
完整 CLI surface 由 [`crates/cli/src/args.rs`](../../crates/cli/src/args.rs) 用 clap derive 维护；
本文件是按子命令分组的人类可读速查。

## 全局 flag（任意子命令前都可加）

| flag | 默认 | 作用 |
|---|---|---|
| `-c, --config-dir <PATH>` | `configs` | `app.toml` + `categories/*.toml` 所在目录 |
| `--db-path <PATH>` | `app.toml [database].sqlite_path` | 覆盖 SQLite DB 路径；但 `DATABASE_URL`（环境变量，否则 `.env`）非空时以它为准，SQLite 也一样，`--db-path` 不起作用（PG 只用 `DATABASE_URL`） |
| `--log-level <STR>` | `info` | tracing 过滤器（`RUST_LOG` 可二次覆盖） |
| `--log-format <pretty\|json>` | `pretty` | tracing 输出格式 |
| `--log-file <PATH>` | `""` | 非空 → 同时写 stderr + 日轮转文件 |
| `--metrics-bind <HOST:PORT>` | `""` | 非空 → 启动 Prometheus `/metrics` HTTP 端点 |
| `-o, --output-format <pretty\|json>` | `pretty` | 子命令 summary 输出格式 |
| `-n, --dry-run` | `false` | `reindex` 实装预演；只读命令（validate-config / recent-entries / replay / database-identity / 既无 `--output` 也无 `--to-registered-path` 的 rebuild-report）不写业务数据、不调用 feed / AI / GitHub（仍会读取配置的数据库，包括远端 PostgreSQL），视为无操作；其余命令（含会发真实探测请求的 doctor、会以可写连接打开库的 migrate check）以参数错误拒绝（exit 2），且在创建日志文件、启动 metrics 之前拒绝。被接受时，显式给出的 `--log-file` / `--metrics-bind` 照常生效 |
| `-C, --category <KEY>` | `None` | 仅处理该分类（多分类场景隔离） |
| `--timezone <IANA>` | `app.toml [publish].target_timezone` | 覆盖发布时区（须为 IANA 时区库中存在的名称；决定 publish / publish-all 的默认报告日期） |

> **`--max-batches`** 不是全局 flag。仅 `ingest` / `ai-run` / `run` 三个子命令本地暴露
> （F7-1 修复，详见 args.rs 注释）。

## 子命令一览（17 个）

| 子命令 | 一句话 | 详见 |
|---|---|---|
| `ingest [flags]` | Feed 抓取 + 解析 + 三层去重 | [../acceptance-cases/pipelines/01-feed-ingest.md](../acceptance-cases/pipelines/01-feed-ingest.md) |
| `ai-run [flags]` | 生成 + 处理 AI 任务 | [../acceptance-cases/pipelines/03-ai-analysis.md](../acceptance-cases/pipelines/03-ai-analysis.md) |
| `publish [flags]` | 单分类发布（5 阶段） | [../acceptance-cases/pipelines/04-publish-local-and-github.md](../acceptance-cases/pipelines/04-publish-local-and-github.md) |
| `publish-all [flags]` | 全分类发布 | 同上 |
| `publish-audit [--found <ID> [--path <P>] [--target <O/R:B>] [--commit <SHA>] \| --absent <ID>]` | 列出结果未知的发布记录及远端证据；运维确认其结果 | 同上；[ADR 0012 §3](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md) |
| `publish-maintenance` | 只运行发布 maintenance（回收 lease、终结耗尽的记录、完成待改名的本地报告）；仍有待改名记录即 exit 1 | 同上 |
| `run [flags]` | ingest + ai-run + publish-all 一次跑完 | 同各能力章 |
| `decision-run [flags]` | typed-decision 影子运行（不在 `run` 中，另配调度） | [../acceptance-cases/commands/decision-run.md](../acceptance-cases/commands/decision-run.md) |
| `doctor [--deep]` | 健康检查（含 deep 跨表不变量） | [../acceptance-cases/commands/doctor.md](../acceptance-cases/commands/doctor.md) |
| `validate-config` | 三阶段配置校验 | [../acceptance-cases/commands/validate-config.md](../acceptance-cases/commands/validate-config.md) |
| `migrate {run\|check}` | DB schema 迁移 | [../acceptance-cases/commands/migrate.md](../acceptance-cases/commands/migrate.md) |
| `replay --kind=<K> {--id\|--key} <V>` | 只读重做（feed/html/ai） | [../acceptance-cases/commands/replay.md](../acceptance-cases/commands/replay.md) |
| `backfill --target=<T> [flags]` | 重做窗内业务（extract / ai） | [../acceptance-cases/commands/backfill.md](../acceptance-cases/commands/backfill.md) |
| `reindex {--target=<T>\|--abort=<JOB_ID>} [--dry-run]` | 版本化规则升级 | [../acceptance-cases/commands/reindex.md](../acceptance-cases/commands/reindex.md) |
| `rebuild-report {--publish-id <ID> [--to-registered-path]\|--date <D>}` | 按 snapshot 重新渲染历史报告 | [../acceptance-cases/commands/rebuild-report.md](../acceptance-cases/commands/rebuild-report.md) |
| `database-identity` | 只读报告服务会打开的数据库：一行身份标记（R22，X1） | 本页 `database-identity` 一节 |
| `recent-entries [flags]` | 只读导出近期候选条目与订阅源健康度（供下游使用） | [../acceptance-cases/commands/recent-entries.md](../acceptance-cases/commands/recent-entries.md) |

> 注：没有独立的 `extract` 子命令 —— 抓正文与抓 feed 合并在 `ingest` / `run` 中；离线重做走
> `replay --kind=html`；批量重做走 `backfill --target=extract`。

## 关键子命令 flag

### `ingest`
- `--skip-fetch` 仍发起 feed HTTP 请求并处理入库，跳过文章正文请求与抽取。
- `entries_discovered` 表示已检查的条目数，`entries_out_of_window` 表示因来源稿龄跳过的条目数，`entries_inserted` 表示确认新入库的行数。`run` 的 JSON 在 `summary.ingest` 下提供同样的字段。放宽发现窗口后，可先用 `ingest --skip-fetch` 核对补抓，再运行正文抽取。[发现窗口与条件请求](../plan/01-feed.md#43-published_at-时间窗口过滤)
- `--batch-size <N>`（默认 `50`）
- `--max-batches <N>`：覆盖 `runtime.max_batches_per_run`；`0` = 不限

### `ai-run`
- 未给全局 `--category` 时依次处理所有分类（各用自己的凭证 / 模型 / prompt）；单个分类失败记入
  `summary.category_failures`，其他分类照常执行，退出码取最严重者（凭证缺失 → 78）
- `--batch-size <N>`（默认 `20`）
- `--max-batches <N>`：批数上限**按分类分别计**（3 个分类 × `--max-batches 1` 最多 3 批）
- `--model <ID>` 可覆盖新普通任务的模型，已入队的实验保留原始模型链。
- `summary.process_input_blocked` 为本次暂停数。仅有此类失败时退出 1，`errors[].kind` 为 `ai_input_blocked`，其它可执行任务仍会继续。每分类最多列出 32 条样例。详见[恢复与只读查询](./troubleshooting.md#ai_input_blocked)。

### `decision-run`
- 需要 `[decision] enabled = true`；段缺失、关闭、凭据缺失、问题不合法、lease 下界或首轮预算不满足时，
  在打开数据库之前以 exit 78 结束（ADR 0011 §11）
- 未给全局 `--category` 时处理所有带问题的分类，要求 `max_requests_per_run ≥ concurrency × 分类数`
- `--max-requests <N>`：本次最多发出的请求数，覆盖 `[decision].max_requests_per_run`（1..=10000）
- `--window-hours <N>`：候选窗口，覆盖 `[decision].window_hours`（1..=8760）；补跑旧文章时显式放宽
- 不支持 `--dry-run`；退出码：配置 / 凭据类中止 78，其它运行级中止 1，仅单篇失败或限流 0

### `publish` / `publish-all`

`rss-ai-news -o json publish --resume-record 42` 只续跑第 42 条发布记录。已成功时返回原回执；原字节或目标无法验证时退出 1 并说明原因。远端结果不明时只读核对，提示中给出的 `publish-audit` 可用于进一步调查。该参数仅属于 `publish`，与日期、分类、时区、`--local-only`、`--force`、`--from-record` 冲突。[各阶段行为](../plan/04-publish.md#按原记录精确续跑)

- `--date <YYYY-MM-DD>`：指定 report 日期；省略时取本次运行时刻在有效目标时区（`--timezone`，否则 `[publish].target_timezone`）下的当天日期，而非 UTC 日期（例：`Asia/Shanghai` 下 2026-11-21 00:30 运行 → `2026-11-21`）
- `--local-only`：跳过远端 publish
- `--force`：强制重做（即使已有 publish_record）
- `--from-record <ID>`（只有 `publish`；R21-1，W1：分类与日期不经人手）：分类与报告日期取自发布记录 `<ID>`，等同
  `--category <其分类> publish --date <其日期>`，可与 `--force`、`--local-only` 同用。记录只提供这两个值；这次运行用哪条记录，
  与那条等价命令相同（不带 `--force` 时是当前生效的 render 版本那一条，可能不是 `<ID>` 本身；带 `--force` 时新建一条）。
  summary 里 `from_record` 为 `<ID>`，pretty 输出多一行 `  Record:   from publish record <ID>: category "<键>", date "<日期>"`
  （键与日期按 Rust 字符串转义写法显示，不会出现原始控制字符）。拒绝的情形：
  - 同时给了全局 `--category` 或 `--date` → exit 2，在建日志文件（及其目录）、启动 metrics、读取配置之前（R22-2），`publish --from-record takes the category and the date from
    the record; remove --category; nothing was run`（或 `remove --date`），kind `publish_from_record_conflict`（`--date` 还会先被
    clap 以参数冲突拒绝）；`publish-all` 没有这个 flag；
  - 记录不存在 → exit 1，`publish record not found: id:<ID>`；
  - 加载的配置里没有与记录的分类键逐字节相同的分类（不会退到唯一的那个分类；含控制字符或 NUL 的旧键配置里不可能有，T2）
    → exit 1，`config: publish record <ID> has category "<转义后的键>", which the loaded configuration does not hold; nothing was
    published (stop and hand off)`；
  - 记录的日期不是 `YYYY-MM-DD` → exit 1，`config: invalid date "<转义后的值>"; expected YYYY-MM-DD`。

  后三种拒绝都在以可写方式打开数据库之后：与任何写命令一样，这一步可能执行迁移、登记当前配置版本（所以从配置里删掉了的分类，
  被拒时也会先登记新配置；等价的 `--category <已删的分类>` 命令在打开数据库之前就退出，这一点不同）。它们都在 maintenance 与
  `--force` 的 render 版本登记之前：不新增发布记录、render 版本或事件，也不写报告。"不跑 maintenance"只对这些拒绝成立：id
  有效、其分类与日期遇到已有的 `failed` 记录时，先跑 maintenance，再给出原有的 `publish record is in conflicting state: failed`
  （kind `publish_conflict`，exit 1）

### `publish-audit`
报告是否已在远端未知的**未决写入**——failed-unknown（`failed` 且 `last_error_kind = remote_write_unverified`），以及带该标记、lease 已
过期的 `stored_local`（R8 P4）——在被判定之前持有其快照的文章。settle 只在 GitHub 上**找到**其报告时自动判定（R8 D1）；没有找到的、
migration 0011 从 v0.10.4 遗留数据隔离的记录（"legacy"，没有记录的写入）只由运维用本命令确认（ADR 0012 §3）。不带参数的列出只读
打开数据库（不执行迁移、不轮换配置；迁移未全部应用时报错，R9 Q10）；`--found` / `--absent` 按正常写入路径打开数据库并执行待应用的
迁移；不支持 `--dry-run`。按"先无参数列出、审阅证据，再逐条确认"两次调用。
- 不带参数：只读列出未决写入（全局 `--category` 限定分类），每条显示 id、分类、状态、报告日期、`last_error`、记录的路径、候选与首次
  授权时刻（或 `none (legacy)`）、按当前配置渲染的最终路径，以及从 GitHub 只读取得的证据。每次调用只读一次 HEAD，所有读取固定在
  该提交上，每一项标出目的地、路径与提交：当前渲染路径与记录的路径各自的树条目（`file` 及其 blob、`absent`、`symlink`、`submodule`、
  `directory`；读取失败为 `unknown`，pretty 显示 `unknown (could not check)`，不显示为 `absent`）、有候选的行该文件是否属于候选、
  两条路径各自至多 10 个提交（sha、日期、提交信息首行），以及候选在何处被看到（HEAD 或某个提交；查找失败时 `candidate seen: unknown`，
  JSON `candidate_unknown = true`、`candidate_status = "unknown"`；有候选的记录在查找完成之前一律为 unknown——HEAD 或目标读不到、查找从未运行时也是，R10-4；查找完成后为 `seen` / `not_seen`，无候选的记录为 null）。证据错误按记录显示（例如未配置 GitHub），不影响退出码。pretty 与 JSON（`summary.records[]`）两种输出
- `--path <P>`：远端最终路径（含 `github_path_prefix`），必须是规范的仓库路径：没有空段、`.`、`..`，没有首尾 `/`（R9 Q2；
  `out//day.md` 这样的拼写在读取任何东西之前即被拒绝）
- `--found <ID> [--commit <SHA>]`（有候选的记录，即有记录的写入）：只在该记录**记录的**目标与路径 P 上确认（`--path` 只能省略或
  等于 P，`--target` 拒绝；R9 E2）。不带 `--commit` 时依次核对固定的 HEAD 与 P 的历史（自首次授权前一天起、至多 10 个提交；P 在 HEAD
  已被删除时同样查历史），取第一个 P 为**普通文件**（Trees 条目 mode `100644` / `100755`，不接受 symlink 与 submodule）且 blob 属于
  候选的提交为回执；带 `--commit <SHA>`（40 位小写十六进制，例如落地提交早于这 10 个）时只核对该提交。没有通过即拒绝
- `--found <ID> [--path <P>] [--commit <SHA>]`（legacy 记录）：`--path` 默认取按当前配置渲染的路径；该路径在固定的 HEAD（或
  `--commit` 指定的提交）上必须是普通文件。命令不比较文件内容：是否就是那份报告由运维据证据判断
- `--found <ID> --target <OWNER/REPO:BRANCH> --path <P> [--commit <SHA>]`（R8 P5，仅限 legacy 记录）：v0.10.4 的报告实际落在另一
  仓库或分支时，用配置的 token 对该目的地只读核对：`--commit` 指定的提交，否则其 HEAD（`--target` 就是配置的目标时沿用本次调用固定的
  HEAD），`P` 处必须是普通文件；占用复查在该目的地进行，回执为该目的地的回执，`last_error` 另记记录原来的初始化身份
- 所有 `--found`：配置的目标必须是该记录初始化时的目标（`--target` 除外）；没有另一条记录在该目的地未决、也没有另一分类的记录已
  发布于此（与发送授权同一把锁下复查），否则拒绝。确认后记录为 `published_remote`（回执为该路径与所核对的提交），快照中仍为
  `ready_for_publish` 的文章晋升为 `published`。`--commit` 不核对该提交是否在该分支上
- `--absent <ID>`：把记录置为 `failed` / `remote_write_absent`、清除其记录的写入，释放其文章（之后的 freeze 即可选中）；
  `stored_local` 记录随之成为终态，不会再被发送。当天的记录释放后，同日普通 `publish` 会遇到已失败的记录，需 `publish --date <D> --force`
- **先看证据**：确认先检查、取证（不写），pretty 输出在写入之前打印并 flush 证据与 `about to record: …`，写 stdout 失败即中止、
  什么都不写；JSON 输出只有最终的一个文档，证据在 `summary.records[]` 中
- **分类绑定**：带全局 `--category` 时，`--found` / `--absent` 拒绝其它分类的记录（数据库写入的守卫同样比较分类）
- **证据的版本**（R9 Q1）：确认以取证时记录的行版本为守卫；取证之后记录被 claim、再次授权发送或释放过，确认被拒绝（"changed after
  its evidence was gathered"），什么都不写：重新运行命令、看新的证据
- **判定带着证据**（R9 Q10）：确认在同一次写入里把证据摘要（固定的 HEAD 或回执提交、各路径的条目、记录的路径、候选、行版本）记入
  `last_error`
- `--found` 与 `--absent` 互斥；`--path` 只与 `--found` 同用，`--target` 需 `--found` 与 `--path`，`--commit` 需 `--found`
  （否则 exit 2）。拒绝时什么都不写，exit 1，JSON `errors[]` 的 kind 为 `publish_audit_refused`；列出与确认成功 exit 0。每次确认写
  一个 `publish_settle` 事件（`confirmed_by = publish-audit`，带 `row_version`；找到时另带 `initialised_for` / `destination` / `path` /
  `commit_sha`）

### `publish-maintenance`
只运行发布 maintenance（R10-3，ADR 0012 §3 B2）：回收过期的发布 lease、把预算耗尽的记录终结、完成待改名的本地报告——与每个发布阶段
入口的 maintenance 同一套改名、最终权限、fsync 与内容核对。没有自己的 flag，只接受全局 flag；不支持 `--dry-run`（exit 2）。按正常写入
路径打开数据库（执行待应用的迁移、登记配置版本）；只处理本地文件，不访问 GitHub。
- 只处理提交已超过一个发布 lease（`[lease].publish_duration_seconds`，默认 600 s）的待改名记录；更晚提交的留给它自己的运行。回滚时
  先停掉所有写入者、等满一个 lease 再运行
- 之后列出**所有**仍有 `local_pending_rename` 的记录（不论多久之前提交；R11-4：除此之外不加任何过滤，`local_path` 为空、
  `local_stored_at` 为空或读不出的行也列出）：有任何一条即 exit 1，否则 exit 0；配置、迁移或存储错误按常规退出码（78 / 1）。
  每条带 `reason`：
  - `within_lease`：提交不到一个 lease，未处理（等一个 lease 后重跑）；
  - `not_taken`：一次至多处理 500 条，本次未轮到（重跑）；
  - `report_missing`：临时文件已不在、P 上不是提交的内容（或不是普通文件），附 `hint: rss-ai-news rebuild-report --publish-id <id>
    --to-registered-path`（重建后重跑；R21-3：命令里只有记录 id、没有路径，`rebuild-report` 从记录读出登记的 P，见下文
    `rebuild-report`；P 含控制字符（T2 之前登记的）时这条命令拒绝、什么都不写，消息让运维停下交接）；
  - `failed`：改名、核对或清标记失败，附错误。其中：记录的 P 现在解析到的目录不是报告暂存时的目录（途中的链接改指向了别处，
    或从另一个工作目录运行；R11-1）→ `not completed: invalid path: the report path <P> now resolves to the directory <当前目录>,
    not <暂存目录> where its report was staged (a link on the way was changed, or the working directory <cwd> is not the one it was
    staged from); nothing was renamed`；任一目录解析不出也是 `failed`，同样写出两处目录；没有 `local_path`（R11-4）→ `not completed:
    no local_path is recorded: where its report goes is unknown`；`local_stored_at` 为空或读不出 → `not completed: local_stored_at is
    missing or unreadable: when it committed is unknown`；P 已变成符号链接（R15-4，所有平台）→ `not completed: invalid path: the
    report path <P> is a symbolic link; replace or remove it by hand`；Linux 上 P 有访问 ACL 而属主 / 属组与临时文件 T 不同（R13-1；
    比较的是 T 的数字 uid / gid，setgid 目录里 T 的 gid 是目录的）→ `not completed: local IO failure: cannot keep the access ACL of
    <P>: <owner <P 的 uid> ≠ <T 的 uid> | group <P 的 gid> ≠ <T 的 gid>，以 ", " 连接>; <P> keeps its ACL and is left as it is`
    （什么都没改名，标记保留；重跑结果相同，直到 P 被处理）；P 的 ACL 在读取期间变了（R15-3）→ `not completed: local IO failure:
    the access ACL of <P> changed while it was read; nothing was renamed`（重跑即可）；Linux 上临时文件已不是普通文件（R14-1）→
    `not completed: local IO failure: the temp file <T> is <a symbolic link | a FIFO | a socket | a device | a directory | a special
    file>, not a regular file; nothing was renamed`，或它还有别的名字（R15-1）→ `… the temp file <T> has <n> links, not 1 (another
    name of the same file exists); nothing was renamed`（两者都保留临时文件与标记，它指向或共用的文件都不动），或打开之后被另一个
    服务进程删除（链接数 0，R17-2，例如更新提交的丢弃）→ `… the temp file <T> was removed after it was opened (it has no other
    name); nothing was renamed`（没有别的名字可找；重跑 maintenance，并以新结果为准：多半按临时文件已不在处理，同一路径的更新提交
    也可能已把标记清掉）；临时文件的内容不是它名字记录的报告（R18-1，例如从备份恢复了别的字节）→ `not completed: local IO
    failure: the temp file <T> does not hold the report its name records (blob <名字里的 id>, found <内容的 id>); nothing was renamed`（什么都没改名，标记保留，T 与 P 都不变：停下交接，不删 T、不清标记），名字里没有
    blob id → `… the temp file <T> has no blob id in its name, so what it holds cannot be checked; nothing was renamed`，读不出 T 的内容（R19-1：核对用的句柄打不开——只在 Linux 以外；Linux 上 T 已由加锁的描述符打开，权限不足在那时就报
    `cannot open the temp file …`——、读不到它的长度，或读取出错，例如 `EIO`）→ `… cannot read the temp file <T> to check what
    it holds: <errno>; nothing was renamed`，核对期间 T 的大小与元数据不符（R19-1）→ `… the temp file <T> changed size while it was checked (<len> bytes by its metadata, <read> read); nothing was renamed`。R15-5：Linux 上这些
    拒绝之前 T 已收紧为 0600（T 本身不是只有一个名字的普通文件时，以及四种内容拒绝时除外：内容不是名字记录的报告、名字没有 blob id、读不出内容、核对期间
    大小变化——它们都在第一次 `fchmod` 之前，T 保持原样；其它失败后 T 的样子按最后完成的一步，见 ADR 0012 §3 R16 的
    表）。同一临时文件同时被两次 maintenance 处理时（R15-2），后者等前者的锁，之后看到它已改名，按 `AlreadyInPlace` 收尾；Linux 上
    加锁失败（R17，P1）→ `not completed: local IO failure: cannot lock the temp file <T>: <errno>; nothing was renamed`：
    `Bad file descriptor (os error 9)` 是带服务端锁的 NFS（默认）上的结果（T 以只读打开，排他锁要写描述符；`local_lock=flock|all`
    上锁可能成功，同样不受支持）；`ENOLCK` / `EOPNOTSUPP` 先核对挂载类型，不是受支持的本地文件系统时才属于这一类（ADR 0012 §3
    "支持的威胁模型"）；标记保留，什么都没改名
- pretty 输出：`Publish maintenance done: no pending local renames left.`，或 `Publish maintenance done: <n> pending local rename(s)
  left:` 之后每条一行 `  record <id> <P> (<reason>): <说明>`，`report_missing` 另有一行 `    hint: rss-ai-news rebuild-report
  --publish-id <id> --to-registered-path`；没有 `local_path` 的记录 `<P>` 显示为 `(no local_path)`。JSON：`summary.pending_renames_left[]`
  （`publish_record_id`、`local_path`（可为 null）、`temp_path`、`reason`、`detail`、`hint`），每条另有一个 `errors[]` 项（kind
  `publish_local_rename_pending`）

### `doctor`
- `--deep`：启用跨表不变量扫描（I1–I6 / I8 过期 running lease / I9 预算耗尽的可领取行）

### `replay`
- `--kind <feed\|html\|ai>`：必填
- `--key <KEY>` **或** `--id <I64>`：互斥
- `--diff`：与已有结果对比

### `backfill`
- `--target <extract\|ai>`：必填
- `--date-from <YYYY-MM-DD>` / `--date-to <YYYY-MM-DD>`（UTC 日历日，两端都含）。提取看条目创建时刻，AI 入队和修复看文章创建时刻，带数字时区的值先换算到 UTC。
- 提取回填的两次重置共用事务。AI 入队按篇提交，失败时保留已入队前缀。恢复时显式复用原标签、分类、模型、模板、备用链、请求参数和服务地址。定义不匹配退出 1，原任务不被覆盖。
- AI 回填需有有效的分类服务地址或 `OPENAI_BASE_URL`，无需密钥。显式 `--model` 优先于分类模型和全局默认。空白标签和保留标签 `default` 在开库前拒绝。省略标签会按 Unix 秒生成，重启后可能产生新版本。
- `model_id` 是首选模型，成功请求的模型名查 `article_ai_results.effective_model_id`。首次入队保存模板、标题、截断正文、模型链和请求参数，重试沿用。选稿门槛和凭据取执行时的分类配置。使用新标签才能按新内容重新分析同一篇文章。[版本和留存](../plan/10-replay-and-backfill.md#52---target-ai)
- `--batch-size <N>`（默认 `50`）
- 仅 `--target ai`：`--prompt-version-tag` / `--prompt-version-description` / `--model`
- `--target ai` 只给全局 `--category` 所选分类的文章入队（只配置一个分类时可省略；多分类必须给出）；
  文章按来源条目的 source 归属分类
- 仅 `--target ai`：`--repair-publish-skipped`——一次性修复，不建 prompt 版本、不入队 AI 任务。把所选分类、`--date-from` /
  `--date-to` 窗内（按 `articles.created_at`）仍为 `publish_skipped`、却已有 `succeeded` 保留结果（`keep_decision = 1`）的文章，
  按该分类的**有效**门槛（`[category.publish_override].min_importance_score`，否则全局 `[publish]`）改为 `ready_for_publish`
  （有分数的保留结果中最高分 ≥ 门槛）或 `ai_done`（含保留结果都没有分数的，门槛为 0 也是；DR-R8-3，与 ai-run 和选稿一致）。
  没有保留结果的不动，`published` / `retired` 不动；可重复执行。summary 的
  `publish_skipped_repair` 给出 examined / to_ready_for_publish / to_ai_done（DR-S6b）
- `--target extract` 给了全局 `--category` 时只重置该分类（条目所属 source 的分类）的窗内 `failed` 条目，未配置的分类报错；
  不给 `--category` 时覆盖全部分类（DR-S7b）
- 仅 `--target extract`：`--include-legacy-discovered`——同时恢复窗内 v0.5.2 及更早版本遗留的 `discovered` 条目，带守卫，
  只恢复可安全重抓的行（canonical、无文章、无 lease、同链接无文章）。不加时这些行原样保留，只计入
  `feed_entries_discovered_skipped`；summary 的 `feed_entries_discovered_reset` 为本次恢复数（DR-S4）
- `--repair-publish-skipped` 配 `--target extract`、`--include-legacy-discovered` 配 `--target ai` → exit 2
  （`backfill_flag_requires_target`），在读配置、打开数据库之前拒绝，什么都不做（DR-R8-2；此前前者静默跑了 extract 回填、
  后者静默入队 AI 任务，两者都先迁移了数据库）。`--prompt-version-tag` / `--prompt-version-description` / `--model`
  配 `--target extract` 仍按原样忽略

### `reindex`
- `--target <link_hash\|content_hash\|categories\|all>`（与 `--abort` 互斥）
- `--abort <JOB_ID>`：取消指定 reindex_jobs 行
- `--batch-size <N>`（默认 `100`）
- `--dry-run`

### `rebuild-report`
- `--publish-id <I64>` **或** `--date <YYYY-MM-DD>`：互斥
- `--output <PATH>`：写入文件；省略时（且没有 `--to-registered-path`）pretty 模式 stdout 只输出 Markdown 正文，JSON 模式放入 `summary.markdown`
- `--to-registered-path`（R21-2，W1：路径不经人手）：写到该发布记录登记的报告路径（`local_path`，从数据库读出，不经显示、复制），
  与 `--output <PATH>` 走同一套原子替换和下面的所有拒绝（那里的消息写作 `rebuild-report --to-registered-path <登记的路径>: …`）；
  summary 的 `output_path` 是写入的路径。需要 `--publish-id`，不能与 `--output` 或 `--date` 同用（clap 拒绝，exit 2）；会写文件，
  所以不接受 `--dry-run`（exit 2）。登记的 `local_path` 是配置的 `publish.local_output_dir` 原样（不转成绝对路径，也不规范化）接上
  渲染出的相对路径；`local_output_dir` 是相对路径时（`app.toml.example` 的 `output` 即是），登记的就是相对路径，由每个进程按
  自己的当前工作目录解析。所以这时 `rebuild-report` 必须在服务的工作目录里运行，也就是在服务容器里（Dockerfile `WORKDIR /app`）；
  在别的目录运行会写到另一个文件。在渲染之前拒绝、什么都不写（exit 1，
  kind `rebuild_registered_path_unusable`）：
  - 记录没有登记路径：`rebuild-report --to-registered-path: publish record <ID> has no registered report path; nothing was written
    (stop and hand off)`；
  - 登记的路径含控制字符（T2 之前登记的）：`rebuild-report --to-registered-path: the registered report path of publish record <ID>,
    "<转义后的路径>", contains a control character (registered before such paths were rejected); nothing was written (stop and hand
    off)`
  - 原子、持久地写入（R11-5，与发布写本地报告同一套步骤）：在同一目录建新的临时文件（`create_new`，Unix 上 0600）、写入并 fsync，
    再设最终权限（被替换文件的权限，否则该目录默认的创建权限）。Linux 上这一步经临时文件的一个描述符、按固定顺序完成（R13-1 /
    R14-1 / R15 / R17 / R18）：临时文件必须是只有一个名字的普通文件，以只读方式打开（R17-1 撤回了 R16 的读写打开），取它的 `flock`
    并持有到改名之后，它的内容必须是名字里 blob id 所记的报告（R18-1；否则 `the temp file <T> does not hold the report its name records (blob <名字里的 id>, found <内容的 id>); nothing was renamed`，什么都不改），然后先把它设为 0600（`cannot make the temp
    file <T> private (mode 600): <errno>; its permissions are not confirmed and nothing was renamed`），之后才看 `<PATH>`；`<PATH>` 在
    此期间变成符号链接时拒绝（`invalid path: the report path <PATH> is a symbolic link; replace or remove it by hand`）；替换时再处理
    被替换文件的 POSIX 访问 ACL（`system.posix_acl_access`，读两次，不一致即拒绝：`the access ACL of <PATH> changed while it was
    read; nothing was renamed`）：`<PATH>` 有 ACL 时只在其属主与
    属组都与临时文件相同时复制，否则拒绝、不替换（exit 1），`<PATH>` 保持原样并保留 ACL：`publish: local IO failure: cannot keep
    the access ACL of <PATH>: owner <uid> ≠ <临时文件 uid>, group <gid> ≠ <临时文件 gid>; <PATH> keeps its ACL and is left as it is`
    （只列出不符的一项或两项）；复制是最后一次权限修改，之后不再 chmod（`<PATH>` 的 setuid / setgid / sticky 位不带过来）；`<PATH>`
    没有 ACL 时移除临时文件从目录默认 ACL 继承的访问 ACL，再设 `<PATH>` 的权限位；其它失败同样不替换，`cannot read the access ACL
    of <PATH>: <errno>`、`cannot copy the access ACL of <PATH>: <errno>; the temp file was made private again (mode 600)`（或 `…; the
    temp file could not be made private again (<errno>): its permissions are not confirmed`）、`cannot read the owner of <PATH>:
    <errno>`、`cannot remove
    the access ACL the temp file <T> inherited (it replaces <PATH>, which has none): <errno>` 或 `cannot set the mode <八进制> on the
    temp file <T>: <errno>`；macOS 等其它 Unix 按路径 chmod、不处理 ACL，见 ADR 0012 残留），改名覆盖 `<PATH>`，再 fsync 目录（目录
    fsync 只在 Unix 上；原生 Windows 上持久性只及于文件数据）。失败时**尽力**删除临时文件：删除本身失败时只记一条 warning 日志
    （`failed to remove publish temp file`，字段 `temp` 为临时文件路径），临时文件留在原处，按该路径人工处理。目录不存在时报错
    （exit 1），与之前相同
  - `<PATH>` 的**内容**从不为读或写而打开；会读取它的元数据（`lstat`；Linux 上还有它的访问 ACL）。末级链接在写入之前就被拒绝
    （见下一条），提交时 `<PATH>` 变成链接也拒绝（R15-4）
  - `<PATH>` 已存在而不是普通文件（symlink、FIFO、socket、设备、目录）→ 拒绝，exit 1，什么都不写，也不打开它；JSON `errors[]` 的
    kind 为 `rebuild_output_not_a_regular_file`，消息 `rebuild-report <--output|--to-registered-path> <PATH>: it is a <symlink|FIFO|socket|device|directory>,
    not a regular file; nothing was written and it was not opened (inspect it; replace or remove it only deliberately, then run
    again)`

### `migrate`
- `migrate check` 核对迁移历史，`migrate run` 应用迁移。跨越 0014 时遇到未证实的旧队列会退出 1，自动迁移执行同一检查。停写、备份并逐条复核后，`migrate run --accept-legacy-holds COUNT` 允许带暂停任务升级，COUNT 是全库核实的正整数条数。
- `-C CATEGORY migrate retire-legacy --task-id ID --prompt-version VERSION --confirm` 永久终结一条已暂停的旧任务。缺分类或确认退出 2，任务不符退出 1。成功回执含 action、category、task_id 和 prompt_version。保留历史，不调用模型。详见[升级与处置](./troubleshooting.md#ai_input_blocked)。

### `database-identity`
- R22（X1，Develata 2026-12-03 的决定）：报告服务会打开的数据库，供 runbook 与运维客户端看到的那一个比较（不同即停）。没有子命令
  自己的 flag，只用全局 flag；接受 `--dry-run`
- 与其它命令同样解析配置、`DATABASE_URL`（环境变量，否则 `.env`；非空时优先，SQLite 也一样）与 `--db-path`，以只读方式打开：
  不迁移、不登记配置版本、不写入，不新建库文件，不检查迁移状态（任何 schema 版本都能报告：v0.10.4、当前、恢复的旧库）。
  SQLite 是 WAL 库时，SQLite 可能建出或留下 `-wal` / `-shm` 协调文件（与服务本身相同，DB3）；库文件本身不变
- pretty（默认）：stdout 恰好一行 ASCII，即身份标记；日志在 stderr
  - SQLite：`sqlite|<st_dev>|<st_ino>|<encoding>`。文件是所开连接上 `PRAGMA database_list` 的 `main` 行；`<st_dev>` / `<st_ino>`
    取自该路径的 `std::fs::metadata`，十进制，与 GNU `stat -c '%d'` / `'%i'` 相同；`<encoding>` 是 `PRAGMA encoding` 原文
    （`UTF-8`、`UTF-16le` 或 `UTF-16be`）。例：`sqlite|2049|1311753|UTF-8`
  - PostgreSQL：下面这条 SQL 的唯一值，原文执行（代码里的常量 `POSTGRES_IDENTITY_SQL`；runbook 用 `psql -X -At -c` 执行同一段
    文字）。库名按 UTF-8 编码后写成 hex，所以标记只有 ASCII，与客户端编码、尾随换行无关；比较的是三个值：库名、库的 oid
    与服务器的启动时刻（`pg_postmaster_start_time()`）。例：`postgres|6e657773|16384|1796277202.721407`

    ```sql
    SELECT 'postgres|' || encode(convert_to(current_database(), 'UTF8'), 'hex') || '|' || d.oid::text || '|' || extract(epoch FROM pg_postmaster_start_time())::text FROM pg_database d WHERE d.datname = current_database()
    ```
- JSON（`-o json`）：`summary` 带 `token`、`driver`（`sqlite` / `postgres`）；SQLite 另有 `path`（SQLite 报告的路径，JSON 转义）、
  `dev`、`ino`、`encoding`；PostgreSQL 另有 `database`（库名，JSON 转义）、`oid`、`postmaster_start_epoch`
- 拒绝（exit 1）：
  - 内存库（`main` 没有文件）：`database-identity: the SQLite database has no file (in memory); there is no file to identify`
  - `main` 不是普通文件：`database-identity: the SQLite database "<转义的路径>" is not a regular file`
  - `main` 有不止一个名字（`st_nlink` ≠ 1，硬链接；R23，DB2）：`database-identity: the SQLite database "<转义的路径>" has <n> names (hard links); SQLite's -wal and -shm follow the name it is opened by, so it cannot be identified by its inode`
  - 读不到它的元数据：`database-identity: cannot read the metadata of the SQLite database "<转义的路径>": <OS 错误>`
  - PostgreSQL 返回的值不是 `postgres|<hex>|<oid>|<数字与点>`：`database-identity: unexpected identity value from PostgreSQL: "<值>"`

  以上 kind 都是 `database_identity_refused`。配置的 SQLite 文件不存在时打开失败（exit 1，`error returned from database: (code: 14)
  unable to open database file`），不建文件；连不上 PostgreSQL 同样 exit 1

### `run`
- 依次执行 ingest → ai-run（全部分类；`ai.enabled=false` 时跳过）→ publish-all；整次运行只加载一次配置、
  只打开一次数据库连接池，各阶段看到同一份配置。启动时只做结构校验；环境 / 凭证检查归各阶段：某分类缺
  AI 凭证只记为 ai-run 阶段失败（exit 78），ingest 与 publish 照常执行
- ingest 失败（preflight 失败，如缺 `RSSHUB_BASE_URL`，或 ingest 返回错误）不阻断后续阶段：ai-run 与 publish
  仍处理库中已有的数据，`stage_failures` 记录 ingest 失败，退出码取最严重者（缺环境变量为 78）
- 数据库无法打开 / 迁移时所有阶段跳过（失败记在 `ingest` 阶段名下，`ai_run_skip_reason` 为 `database unavailable`）
- `--ingest-batch-size <N>` / `--ai-batch-size <N>`
- `--publish-date <YYYY-MM-DD>`
- `--max-batches <N>`

## Exit Code

退出码由 [`crates/cli/src/exit_code.rs`](../../crates/cli/src/exit_code.rs) 的 `ExitCode` enum 决定。
**当前只有 4 个值**：

| Code | 变体 | 含义 |
|---:|---|---|
| `0` | `Success` | 全量成功；也含部分非致命跳过（如 `SnapshotEmpty`） |
| `1` | `RuntimeError` | 业务 / 运行时错误（`RuntimeError::*` 透传、publish 阶段 `failed`、ingest/ai-run 数据库失败、doctor `Fail`，以及 `ReplayArtifactNotFound` / `PublishRecordNotFound` / `MigrateCheckPending` 等） |
| `2` | `UserError` | CLI 参数错（clap 解析失败 / 非法 flag 组合 / `ReindexTargetRequired` 等） |
| `78` | `ConfigError` | 配置错（schema / env 缺失 / 模板非法 / `AiRunWhileDisabled`）—— sysexits `EX_CONFIG` |

阶段失败通过 summary 报告：JSON 模式始终只输出一个文档，`status` 为 `fail` 时退出码非 0，失败明细在 `errors[]`。

详尽分类与 sysexits 收敛历史见 [../plan/11-error-and-recovery.md](../plan/11-error-and-recovery.md) §5。

## 相关文档

- 设计层：[../plan/09-cli-and-runtime.md](../plan/09-cli-and-runtime.md)
- 错误模型：[../plan/11-error-and-recovery.md](../plan/11-error-and-recovery.md)
- 子命令验收：[../acceptance-cases/commands/](../acceptance-cases/commands/)
- args 实现：[`crates/cli/src/args.rs`](../../crates/cli/src/args.rs)

## 可选的筛稿与快照收尾

- `ai-run` 由[分类规则](../plan/18-typed-decision.md#9-正式筛稿)决定是否筛稿。真实拦截计入 `task_gen_screened_out`。`decision-run` 可以独立预取。`ai-run` 和 `backfill --target ai` 以 `screening_deferred` 单列仍在等待判断的稿件，零时省略，不计入原扫描或跳过数。在线观察会在租约过期后继续投递，强制模式只读预取时须由预取进程恢复。
- `backfill --target ai --rescreened-only` 只放行仍符合条件的已拦稿件。普通回填的首次拦截计入 `screened_out`。[回填与放行](../plan/10-replay-and-backfill.md#筛稿后的回填)
- `publish-maintenance` 可按[显式闲置期](../plan/04-publish.md#旧快照自动终结)终结交付前旧记录。有变化时显示 `retired_snapshot_ids`。需要保留的旧报告应优先精确续跑。
