# 故障定位与排障

## 首选工具：`doctor`

任何"线上不对劲"先跑 doctor：

```bash
rss-ai-news doctor              # 浅层（config + DB + migrations + openai + github + rsshub + disk）
rss-ai-news doctor --deep       # 深层（跨表不变量 I1–I6 / I8 / I9）
rss-ai-news -o json doctor      # JSON 输出便于 grep / 管道
```

退出码：含 `Fail` → `1`（RuntimeError）；仅 `Warn` / `Ok` / `Info` → `0`。
详见 [../acceptance-cases/commands/doctor.md](../acceptance-cases/commands/doctor.md) 与
[../plan/07-observability.md](../plan/07-observability.md) §6。

## 常见故障

### 1. ingest 全失败 / 大量 source 5xx

排查：
1. `doctor` 看 `rsshub` / 网络 check
2. `grep` tracing 日志：`stage=ingest` + `severity=error`
3. 查 `feed_sources` 表 `last_status` / `last_error`
4. 查 `run_events` 表：`SELECT * FROM run_events WHERE run_id=? AND stage='ingest' AND severity='error'`

可能原因：
- RSSHub 实例挂了 → 切实例 / 临时禁用相关 source
- 代理 / 防火墙变化 → 检查 `HTTP_PROXY` / `HTTPS_PROXY` env
- User-Agent 被 ban → 改 `[http].user_agent`

### 2. extract 大量 fallback 或 failed

排查：
1. 找一个 article id，跑 `replay --kind html --key <link>` 离线复现
2. 若 Readability 抽不出，看页面结构是否新版（站点改版）
3. 看 `[extractor].min_body_chars` 是否过严

可能原因：
- 目标站点 JS 渲染（Readability 拿不到正文）→ 暂无方案（不内置浏览器）
- 站点改版 → 调整 strategy_order 或加自定义策略（需改代码）

### 3. ai-run 大量 PermanentFailed

排查：
1. `replay --kind ai --id <raw_artifact_id>` 看原始响应
2. 看 `article_ai_results.last_error` 字段
3. 看 prompt 是否兼容新模型（temperature / max_tokens 边界）

可能原因：
- 模型返回非 JSON / 格式偏移 → 调 prompt / 加 schema 校验后转 PermanentFailed
- `max_input_chars` 截断破坏关键上下文 → 调大或改 prompt 让模型在前文给结论
- 模型本身被替换且 API schema 变化 → 切回旧模型或加适配

### ai_input_blocked

**跨越 0014 前**，停止全部写入和镜像自动替换，核实 `database-identity`，备份并验证可恢复。在原库的只读连接执行[旧队列检查](../../tools/acceptance/probes/legacy-preflight.sql)。它适用于已有业务表且仍低于 0014 的 SQLite 和 PostgreSQL，按分类、版本和状态报告待复核数。保留结果，检查全部分类。旧版可能把回填版本设为 active，因此普通任务也会命中，查询不能证明某行一定来自回填。若有 running，先确认进程和远端请求结果，不要并行启动两个版本。

如存在未核实的 pending 或 running，自动迁移和普通 `migrate run` 都报 `legacy_review_required`，退出 1，保留原 schema。可以停在旧版核查。确需升级且接受这些任务会暂停时，保持停写，用 `migrate run --accept-legacy-holds COUNT` 显式确认全库命中条数之和，再执行 `migrate check`。数量不符会拒绝。计数不能防止等量替换，也不能代替备份和逐条核查。此参数不会授权发请求。不要把它写进调度或启动脚本。

**升级后**，旧任务仍保留 legacy 身份，正常领取时才核实并暂停。先核实其历史尝试，再决定如何处置。已运行过 0014 的库直接从这一步开始。

先看 `ai-run` 的 `summary.process_input_blocked` 和 `errors`。本次被阻断的任务未发送请求，不消耗这次尝试。它仍为 pending，现有已完成任务和未受影响的分类可以继续。以下只读查询适用于已升级到 0014 的两种数据库，避免将模板和文章正文写入排障记录。

```sql
SELECT fs.category_key, r.id, r.article_id, r.prompt_version, r.input_origin,
       r.input_block_reason, r.attempt_count, r.lease_owner
FROM article_ai_results r
JOIN articles a ON a.id = r.article_id
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE r.state = 'pending' AND r.input_block_reason IS NOT NULL
ORDER BY fs.category_key, r.id
LIMIT 100
```

- 地址不符时恢复原分类服务地址。固定回填的原模型链和排队预算需另留 500 毫秒用于回写。所需时间超过租约时减小 `ai-run --batch-size` 或核对 `lease.ai_duration_seconds`。重启后先复核，满足条件的行会重新进入领取范围。
- 若原始输入丢失或内容损坏，先核对备份。不要用当前内容补写原始摘要，也不要改成普通任务。只有模板指纹的旧实验无法还原原始输入。确认需要新实验时，用新标签和明确的分类、日期窗口重新入队。新实验不会清除旧阻断，后续运行仍可能返回 1。
- 检查 `ai_backfill_attempts` 时，`unknown` 表示调用结局不确定。发送前登记失败没有该次尝试记录。已登记但剩余租约不足以覆盖本跳请求和回写余量时会记 `not_sent`，本跳未发出。保留此前已发尝试并等待原租约到期后重新领取。登记后进程中断、应答丢失或回执写入失败时，记录可能仍为 unknown。核对提供方记录和过期租约后再决定恢复方式。

**永久放弃一条旧任务**需要另行确认。停写并备份后，核对上表的分类、任务 ID、版本和请求历史，确认没有仍在途的结果。只在接受该稿不能靠原任务交付后才执行以下命令。用核实后的值替换占位符。

```sh
rss-ai-news -C CATEGORY -o json migrate retire-legacy --task-id ID --prompt-version VERSION --confirm
```

保存 JSON 回执。只允许无租约、已暂停、无固定输入、无实验定义及尝试账本的非内置 legacy 任务。条件变化或重复执行退出 1。成功后原行变为 `permanent_failed`，保留原错误、尝试次数和阻断原因，原因加前缀 `operator_retired_legacy:`，记录完成时间。文章状态不变，可能仍为 `ai_pending`。命令不会把它标为已发布，也不会发出请求。此操作没有撤销命令。这篇文章已有历史 AI 任务，另建带新标签的回填时不会重新触发首次筛稿。需要重新处理时，先人工复核筛稿与窗口。已投递的内容不能靠还原数据库撤回。

### 4. publish 远端 422 lost-update

`publish_many` 有内置一次重试（详见 [../adr/0003-publish-snapshot-immutable.md](../adr/0003-publish-snapshot-immutable.md)
与 `crates/publish/tests/github_target_tests.rs`）。多次 422 通常是：

- 另一个 worker / 手工提交在写同一路径 → 检查 publish_records 是否并发
- GitHub branch protection rule 阻拦 → 检查 repo 设置

### 5. 启动报 `ConfigError`（exit 78）

```bash
rss-ai-news validate-config          # 一次性列出所有问题
```

常见：
- `OPENAI_API_KEY` 未设但 `[ai].enabled=true`
- `GITHUB_TOKEN` 未设但 `github_owner`+`repo` 非空（且未传 `--local-only`）
- `{RSSHUB}` 占位符存在但 `RSSHUB_BASE_URL` 未设
- `path_template` 含 `..` / 反斜杠 / 缺日期 token
- 路径模板、分类键或输出根含控制字符（Tab、换行、回车……，R20-1），例如
  `[app.toml] publish.template.path_template: must not contain control characters (tab, newline, carriage return, ...): found '\t'`；分类键报
  `[categories/<键>.toml] category.key: category key "<键>" must not contain control characters …`（方括号里是按键拼出的名字，
  不一定是那个文件的名字，键里的控制字符在那里也按转义写法显示，例如 `c\tat`，R20-4；按引号里转义过的键去找文件），输出根报
  `[app.toml] publish.local_output_dir: must not contain control characters …`（`found` 后面是 Rust 的转义写法，例如 `'\t'`）。
  改掉配置里的这个字符；已经登记了这种路径的旧记录，按升级 / 回滚清单开头的控制字符查询停下交接
- `report_template` 缺 `{items}` placeholder

### 6. 启动报 `UserError`（exit 2）

CLI 参数错（clap 解析失败）。看 stderr 的 clap 提示，按 `--help` 修。

### 7. `migrate check` 报版本不一致

```bash
rss-ai-news migrate check
```

`migrate check` 只有在库的迁移历史与本二进制内嵌的完全一致时才 exit 0（版本、checksum 都一致，且没有额外版本），
与写命令打开库时 sqlx 的判定相同。它**先**校验已应用的每一行，再看缺什么。两种失败（都是 exit 1）：
- `migrate_check_drift`：已应用的历史不一致——即使同时还缺后面的版本，也报这一种，不报 pending：
  - 有本二进制不认识的额外版本：代码是旧 commit、DB 已新（回滚场景）→ 换回与库匹配的镜像 / checkout
  - 某版本 checksum 不同：已应用的迁移文件被改过，或库由另一套迁移建立 → 不要 `migrate run`，先查来源
  - 有未成功的行（`success = false`）：上次迁移中途失败 → 先排查该版本
  - 缺口：缺一个低于已应用版本的版本 → 库被手工改过，或来自另一套迁移，先查来源
- `migrate_check_pending`：历史合法且只缺后面的版本，列出尚未应用的版本（每个一次）。DB 是低版本 schema（旧部署没升级）→
  按升级清单 `migrate run`。没有迁移历史表的空库也属于这一种（全部 pending）
- 双方言 migration 文件不对齐 → 看 CI 是否近期改过 migrations/

### 8. doctor `--deep` 报 I4 / I4'a / I6 违规

定义见 [../plan/00-overview.md](../plan/00-overview.md) §5 不变量。
违规通常源于：
- 手工改 DB（绕过状态机）
- 旧 bug 留下的脏数据
- backfill / reindex 中途崩溃

修复：通常需手工 SQL 修正 + 再 backfill / reindex。**先备份 DB**。

### 8a. doctor `--deep` 报 I9（预算耗尽的可领取行）

W15 起各 flow 启动期会自动 sweep 这类行转终态（事件 `retry_budget_swept`），
该检查常态应为绿；报违规说明对应 flow 自上次滞留后没再跑过。处置：跑一次对应
flow（ingest / ai-run / publish）让 sweep 收走，或等终态化后按恢复路径处理——
feed `failed` → `backfill --target extract`；AI `permanent_failed` →
`backfill --target ai`（新版本行）；publish `failed` → bump `render_version`。
详见 [../plan/15-retry-exhaustion-and-reclaim.md](../plan/15-retry-exhaustion-and-reclaim.md) §6。

### 9. 日志缺失 / 末尾被截断

- `--log-file` 模式下 `WorkerGuard` 没活到进程结束 → CLI 应已正确处理；若你 fork 了 cli/lib.rs 注意持有 guard
- supercronic 容器 OOM → 看宿主资源、调 `--memory` 限制
- 日志被红action 误杀 → 不会，红action 只动 URL userinfo / Bearer / JSON 键

## 查 run_events

`run_events` 是按 `run_id` × `stage` 索引的业务里程碑表（详见 [../plan/07-observability.md](../plan/07-observability.md) §5）。
没有内置查询子命令，直接 SQL：

```sql
SELECT created_at, severity, event_kind, message, context_json
FROM run_events
WHERE run_id = ?
ORDER BY id;
```

特定 stage：

```sql
WHERE run_id = ? AND stage = 'ai_run';
```

特定 target：

```sql
WHERE target_kind = 'article' AND target_id = ?;
```

## metrics 查询

对 `ingest` 或 `run` 显式传入 `--metrics-bind 127.0.0.1:9090`，在运行期间用 `curl http://127.0.0.1:9090/metrics` 查看进度。若一个来源已结束，先对照 `rss_entry_discovered_total` 和 `rss_entry_inserted_total` 判断新增量。抽取领取后，`rss_extract_claimed_total` 会先增长；下载、持久化和去重有结果时，`rss_extract_entries_total` 再按结局递增。延后重试见 `outcome="retryable_failed"`。单次运行的动态计数须结合结束回执、数据库与后续运行判断长期积压。[指标口径和生命周期](../plan/07-observability.md#4-metrics)

## 升级 / 回滚清单

**从 v0.11.0 升到 v0.12.0 请跳转到[新清单](./upgrade-0.12.md)**。下文保留上一版本的操作记录。旧版的待迁移列表、回滚脚本和发布记录修复流程不适用于本次升级。

**升级起点只支持 v0.10.4**（DR-R12-4）：本清单从 v0.10.4 升到 v0.11.0。还在 v0.10.0–v0.10.3 的部署先按 v0.10.4 自己的
发布说明升到 v0.10.4，再按本清单升到 v0.11.0；不要从 v0.10.0–v0.10.3 直接升。回滚也只回到 v0.10.4（升级前的备份就是 v0.10.4
的库）。

升级（详见 [./docker-and-scheduler.md](./docker-and-scheduler.md) §升级顺序）。**逐条执行，任何一步失败就停下**：不要把
整段命令一次粘贴进终端（前一条失败后后面照样会跑），写成脚本时以 `set -e` 开头。

填值的约定（DR-R19-1、DR-R20-1、DR-R21-1、DR-R21-2）。决定能不能动链接、能不能 `--force` 的查询只认记录 id：操作员只输入整数
`<ID>`，路径、分类、日期都由查询从这条记录里取，不手输。这些查询的结果总有 `<ID>` 这条记录本身的一行（锚行）：一行都没有，说明
`<ID>` 不对或连错了库，**停下**。操作员只看有没有行、某一列是否为空（新版 sqlite3 的默认显示把空值印成 `NULL`，例如 3.54；3.40 印成空白），**不从结果里抄任何值**进命令：补发用
`rss-ai-news publish --from-record <ID>`（分类与日期由程序从这条记录取，同 `--category <它的键> publish --date <它的日期>`），重建
报告用 `rss-ai-news rebuild-report --publish-id <ID> --to-registered-path`（写回这条记录登记的路径；输出根是相对路径——示例配置的
`output`——时登记的路径也是相对的，按进程的工作目录解析，所以每一步都在服务的容器里运行，工作目录与服务一样是 `/app`）。手工在路径上做的事（`ls`、
`stat`、`mkdir`）也都在服务的容器里做，用下面的**取词查询**按 `<ID>` 生成的那个词（容器里看到的路径），只粘贴它；查看或
修改 ACL（`getfacl`、`setfacl`）**停下**交接：服务镜像里没有这两个工具，宿主上也没有可用的路径（DR-R22-4）。SQL 在数据库的交互式
会话里输入，不要写进 shell 命令行。

这两条命令的回答（DR-R21-4，消息照原文引用）。`publish --from-record <ID>` 的 pretty 输出里有一行
`  Record:   from publish record <ID>: category "<键>", date "<日期>"`（JSON 输出里是 `from_record`），说明它从这条记录取了哪个
分类、哪一天：只用来核对，不抄。下面这几种拒绝不发布，也不跑维护步骤（DR-R22-2）。按记录的三种（exit 1）发生在可写打开库
**之后**：打开时会应用待应用的迁移，并可能按当前配置登记一个新的配置版本，与用这份配置运行任何写命令一样——
`publish record not found: id:<ID>` 是 `<ID>` 不对或连错了库，**停下**；
`config: publish record <ID> has category "<转义后的键>", which the loaded configuration does not hold; nothing was published (stop and hand off)`
（例如键里有 NUL 的旧记录）与 `config: invalid date "<转义后的值>"; expected YYYY-MM-DD` 都**停下**交接。
命令里多写了 `--category` 或 `--date` 时它在读配置之前就退出（exit 2，没有打开库）：
`publish --from-record takes the category and the date from the record; remove --category; nothing was run`（或 `remove --date`），
`--date` 通常是 clap 的 `error: the argument '--from-record <ID>' cannot be used with '--date <DATE>'`：照手册的形式重打，不加这两个
参数。只有这几种拒绝不跑维护步骤：`<ID>` 有效、它的分类与日期命中一条已有的 `failed` 记录时（例如不带 `--force` 补发被
`--absent` 释放的 active 键记录），程序先跑全局维护步骤（处理所有分类的待改名记录），再报
`publish record is in conflicting state: failed`（exit 1）。`rebuild-report --publish-id <ID> --to-registered-path` 拒绝时同样什么都不写：没有登记路径、登记的路径含控制字符（两条消息
见下面第 8 步 `publish_local_file_missing` 一条），或这条记录的分类不在当前配置里（`config: category "<键>" not found`，exit 1），
都**停下**交接；P 不是普通文件时的拒绝见回滚第 3 步 `report_missing` 一条。

会话、备份与恢复都只对**服务实际用的那个库**做（DR-R21-1）。用 v0.11 的镜像时（升级各步，回滚第 1–3 步，以及回滚第 3 步里
"从备份恢复、复制或迁移过输出目录之后"那次 maintenance 之前），由服务自己报告它打开的是哪个库（DR-R22-4）：
`docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs database-identity`
只读打开服务会打开的那个库（不迁移、不登记配置版本、不新建库文件；WAL 库上可能建出或留下 `-wal` / `-shm`，与服务自己打开时一样，DB3），输出一行**身份标记**：SQLite 是
`sqlite|<设备号>|<inode>|<编码>`，PostgreSQL 是 `postgres|<库名的十六进制>|<库的 oid>|<服务器的启动时刻>`。**身份核对**：每一次
打开库的交互式会话、备份、全库闸门、取词查询与 G2 之前，以及信任 `<库>` 之前，在 compose 目录里运行下面对应的一行。没有输出
（exit 0）才继续；打印 `STOP`（exit 1）就**停下**交接——任何一边报错、没有输出，也是 `STOP`（核对只看标准输出；Compose 的进度
写进标准输出时，例如设了 `COMPOSE_STATUS_STDOUT=1`，两条整值比较会误停，这是安全方向，照样**停下**交接）：`database-identity` 任何非零
退出都停下（拒绝是 exit 1，例如 `database-identity: the SQLite database "<路径>" is not a regular file`，库文件不在时是 sqlx 的
`unable to open database file`，它不会新建文件；配置读不了时是 exit 78，DR-R23-2）。受支持的数据库部署是 ADR 0012 §3 的条件 6：
SQLite 用标准 compose 布局（compose 目录的 `./data` 是本地文件系统上的目录、绑定挂载到 `/app/data`，或本地具名卷挂在 `/app/data`），
库文件只有一个名字（没有硬链接），所有写者都按服务的方式选库；PostgreSQL 的 URL 主机从服务容器和操作员的宿主都只到达同一台服务器，
操作员的 `psql` / `pg_dump` 与服务用同一个角色和 `search_path`（DR-R23-2）。scheduler 的 `RSS_CRON_COMMAND` 或外挂 crontab 给某个
任务加了自己的 `--db-path`，或为它设了 `DATABASE_URL` 时，**停下**交接：那个任务写的不一定是这里核对的库（DR-R23-2）。回滚第 5 步换回旧镜像之后不再用它
（v0.10.4 没有这条命令）：那之后的库是恢复出的库，由第 4 步的库名核对和第 6 步固定的 `data/` 切换保证。
- SQLite：`<库>` 是宿主上这个库文件的路径，由你写出（标准 compose 里是 `data/rss-ai-news.db`）；它由这一行把关，写错只会停下。
  `<库>` 写库文件本身，不写指向它的链接（`stat` 不跟随链接，核对会停下，DR-R23-2）。服务的 `DATABASE_URL` 是带 `mode=rw` 或
  `mode=rwc` 的 SQLite `file:` URI 时，只读打开被拒绝（`access mode not allowed`），核对停下：这种写法不受支持（DR-R23-2）。
  比对要求宿主上看到的就是服务挂载的那个文件（Linux 宿主上的绑定挂载或具名卷）。本手册的 SQLite 步骤只支持 UTF-8 编码的库：
  标记里的编码不是 `UTF-8` 时同样停下。
  ```sh
  s=$(docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs database-identity </dev/null) && h=$(stat -c 'sqlite|%d|%i' -- '<库>') && test "$s" = "$h|UTF-8" || { echo 'STOP: <库> is not the database the service opens, or it is not UTF-8' >&2; false; }
  ```
  会话在 compose 目录里以 root 运行 `sqlite3 -readonly '<库>'`（只有 G2 的 UPDATE 不加 `-readonly`）。回滚部分的 SQLite 命令写的是
  `data/rss-ai-news.db`、`./data`：只有 `<库>` 写 `data/rss-ai-news.db` 时核对通过，回滚才适用；不是的话，回滚**停下**交接。第 6 步的 `mv` 只对 compose 把 compose 目录里的 `./data`（一个目录，不是链接）绑定挂载到 `/app/data` 的部署有效：`/app/data` 是具名卷，或 `data` 是链接时，回滚**停下**交接（DR-R24）；宿主上的 `data` 本身是挂载点时第 6 步的 `mv` 会报 `EBUSY`；`mountpoint` 只在 exit 32（不是挂载点）时继续，exit 0（挂载点）、
  其它退出码或没有这条命令都**停下**交接，在 compose 目录里运行这一行（打印 `STOP` 就停下）：
  `if mountpoint -q -- data; then false; else test "$?" -eq 32; fi || { echo 'STOP: data is a mount point, or mountpoint could not tell' >&2; false; }`。
  另外服务打开的必须就是容器里的 `/app/data/rss-ai-news.db`，不是经别的挂载到达的同一个文件；回滚之前在 compose 目录里运行这一行，
  打印 `STOP` 就**停下**交接（DR-R23-2）：
  ```sh
  j=$(docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs --output-format json database-identity </dev/null) && printf '%s\n' "$j" | grep -qF '"path":"/app/data/rss-ai-news.db"' || { echo 'STOP: the service does not open /app/data/rss-ai-news.db; the rollback does not apply' >&2; false; }
  ```
- PostgreSQL：`<URL>`（即 `<升级后的库 URL>`）是服务拿到的 `DATABASE_URL`。在 compose 目录里运行
  `docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /bin/sh rss-ai-news-scheduler -c 'printf "%s\n" "$DATABASE_URL"'`，
  命令失败，或标准输出不是恰好一行非空的 URL（例如 URL 只写在容器里的 `/app/.env`）时**停下**交接（DR-R24；Compose 的进度默认写在
  标准错误里，真写进标准输出的行也算行数）；显示的那一行原样复制，一个字符都不改：不做百分号编码，也不解码（宿主 shell 里 `export` 过的 `DATABASE_URL` 优先于 `.env`，所以
  不要直接抄 `.env`）。它的查询串（`?` 之后）里有 `+` 时**停下**交接：psql（libpq）把 `+` 当作 `+`，服务（SQLx）把它读成空格，
  两边连的可能不是同一个库（DR-R23-2）。用这个 `'<URL>'` 在服务器上算出同一个标记来比：
  ```sh
  s=$(docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs database-identity </dev/null) && h=$(psql '<URL>' -X -At -c "SELECT 'postgres|' || encode(convert_to(current_database(), 'UTF8'), 'hex') || '|' || d.oid::text || '|' || extract(epoch FROM pg_postmaster_start_time())::text FROM pg_database d WHERE d.datname = current_database()") && test -n "$s" && test "$s" = "$h" || { echo 'STOP: this URL does not reach the database the service opens' >&2; false; }
  ```
  核对通过之后，会话与备份都用这同一个 `'<URL>'`：会话运行 `psql '<URL>' -X`，先执行 `SET standard_conforming_strings = on;`；
  备份见升级第 5 步。库是 UTF-8 编码（本产品只支持 UTF-8 的库：迁移 0001 里有 EUC_JP 这类编码存不下的字符，见
  [docker-and-scheduler.md](./docker-and-scheduler.md) 迁移一节）。

shell 命令里仍由操作员自己写的值（URL、`<库>`，legacy 行的 `--target` 与 `--path`）写在单引号里（命令里印成 `'<URL>'` 的，替换引号里面
的部分），其中每个 `'` 写成 `'\''`；SQL 里还要填的值只有 G2 的 `<temp_path>`，写在 SQL 的单引号里，其中每个 `'` 写成 `''`。

路径里的控制字符与非 ASCII 字符（DR-R20-1、DR-R21-1）：用取词查询生成某条记录的词、在 SQL 里填 G2 的 `<temp_path>`，或动它路径
上的文件之前，先用它的 `<ID>` 跑下面的只读查询（先做本清单开头的身份核对，DR-R22-4）。它看这条记录的 `category_key`、`local_path`、
`local_pending_rename`，以及被拒（`invalid_path`）时 `last_error` 里的路径：
- 一行都没有，或 `has_control` 为 `1`（PostgreSQL 为 `t`；含 U+0000–U+001F 或 U+007F–U+009F）：**停下**交接——终端的行编辑会吞掉
  或改写 Tab、换行这类字符，填出来的就不是那个值。U+0000 只可能出现在旧库的文本里（例如旧版接受过的分类键），文件名里不会有；
  SQLite 的 `GLOB` 与终端显示都在它那里截断，所以 SQLite 在文本上单独查它（`instr(…, char(0))`；不要转成 BLOB 按字节查：
  BLOB 用库的编码，UTF-16 库里普通 ASCII 字符的零字节也会被当成 U+0000，DR-R22-2）；PostgreSQL 的 `text`
  存不了 U+0000，不用查；
- `non_ascii` 为 `1`（`t`；含 ASCII 以外的字符，例如 `é`）：先在要粘贴它的那个终端里运行 `locale charmap`，必须显示 `UTF-8`
  （不是 UTF-8 时行编辑会把这些字符删掉，填出来的是另一个路径）；取词查询给出的词复制粘贴，不要重打（不换行空格这类字符看起来
  和空格一样）。做不到就**停下**交接。
- SQLite：
  ```sql
  SELECT id,
         COALESCE(instr(category_key, char(0)) > 0 OR category_key GLOB c, 0)
         OR COALESCE(instr(local_path, char(0)) > 0 OR local_path GLOB c, 0)
         OR COALESCE(instr(local_pending_rename, char(0)) > 0 OR local_pending_rename GLOB c, 0)
         OR COALESCE(last_error_kind = 'invalid_path' AND (instr(last_error, char(0)) > 0 OR last_error GLOB c), 0)
         AS has_control,
         COALESCE(category_key GLOB n, 0) OR COALESCE(local_path GLOB n, 0) OR COALESCE(local_pending_rename GLOB n, 0)
         OR COALESCE(last_error_kind = 'invalid_path' AND last_error GLOB n, 0) AS non_ascii
  FROM publish_records,
       (SELECT '*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*' AS c,
               '*[^' || char(1) || '-' || char(127) || ']*' AS n) AS k
  WHERE id = <ID>;
  ```
- PostgreSQL：按 UTF-8 字节查（`convert_to(…, 'UTF8')` 的十六进制按字节对齐比较；U+0080–U+009F 的 UTF-8 是 `c2 80`–`c2 9f`），不按
  码点用 `chr()` 构造字符类（DR-R21-1；本产品的库是 UTF-8，见本清单开头）。跑这条查询、全库闸门、取词查询或 backfill 取词的
  psql 会话，先输入 `SET client_encoding = 'UTF8';`，再输入 `SHOW client_encoding;`：必须显示 `UTF8`，不是就**停下**。
  `PGCLIENTENCODING` 之类的设置会让 psql 把文字转成别的编码再显示，取词查询给出的词就不是库里的字节（例如路径里的 `Ã©` 在
  `LATIN1` 下显示成 `é`），DR-R22-2：
  ```sql
  SELECT id,
         COALESCE(encode(convert_to(category_key, 'UTF8'), 'hex') ~ c, false)
         OR COALESCE(encode(convert_to(local_path, 'UTF8'), 'hex') ~ c, false)
         OR COALESCE(encode(convert_to(local_pending_rename, 'UTF8'), 'hex') ~ c, false)
         OR COALESCE(last_error_kind = 'invalid_path' AND encode(convert_to(last_error, 'UTF8'), 'hex') ~ c, false) AS has_control,
         COALESCE(encode(convert_to(category_key, 'UTF8'), 'hex') ~ n, false)
         OR COALESCE(encode(convert_to(local_path, 'UTF8'), 'hex') ~ n, false)
         OR COALESCE(encode(convert_to(local_pending_rename, 'UTF8'), 'hex') ~ n, false)
         OR COALESCE(last_error_kind = 'invalid_path' AND encode(convert_to(last_error, 'UTF8'), 'hex') ~ n, false) AS non_ascii
  FROM publish_records,
       (SELECT '^(..)*(0[1-9a-f]|1[0-9a-f]|7f|c2[89][0-9a-f])' AS c, '^(..)*[89a-f]' AS n) AS k
  WHERE id = <ID>;
  ```

全库闸门（DR-R21-1）：回滚第 3 步第一次运行 `publish-maintenance` 之前、它前面"从备份恢复、复制或迁移过输出目录之后"那次运行之前，
以及迁移输出目录（S1）算哈希之前，先做本清单开头的身份核对，DR-R22-4后，用同样的判断一次查所有登记了路径或带标记的记录（`local_path` 或 `local_pending_rename` 不为空），
只读。结果总是恰好一行：`checked` 是查过的记录数，`hits` 是含控制字符（或 U+0000）的记录数，`hit_ids` 是它们的 id。`hits` 不是
`0`，或一行都没有：**停下**交接，不运行 maintenance、不算哈希——它们会按这些登记的路径改名、清标记、打开文件，而对这类旧记录的
承诺是在动它们的路径之前交接（ADR 0012 §3 残留的 T2 一条）：
- SQLite：
  ```sql
  SELECT COUNT(*) AS checked, COALESCE(SUM(hit), 0) AS hits, group_concat(CASE WHEN hit THEN id END) AS hit_ids
  FROM (SELECT id,
               COALESCE(instr(category_key, char(0)) > 0 OR category_key GLOB c, 0)
               OR COALESCE(instr(local_path, char(0)) > 0 OR local_path GLOB c, 0)
               OR COALESCE(instr(local_pending_rename, char(0)) > 0 OR local_pending_rename GLOB c, 0)
               OR COALESCE(last_error_kind = 'invalid_path' AND (instr(last_error, char(0)) > 0 OR last_error GLOB c), 0)
               AS hit
        FROM publish_records,
             (SELECT '*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*' AS c) AS k
        WHERE local_path IS NOT NULL OR local_pending_rename IS NOT NULL);
  ```
- PostgreSQL：
  ```sql
  SELECT COUNT(*) AS checked, COUNT(*) FILTER (WHERE hit) AS hits,
         string_agg(id::text, ',' ORDER BY id) FILTER (WHERE hit) AS hit_ids
  FROM (SELECT id,
               COALESCE(encode(convert_to(category_key, 'UTF8'), 'hex') ~ c, false)
               OR COALESCE(encode(convert_to(local_path, 'UTF8'), 'hex') ~ c, false)
               OR COALESCE(encode(convert_to(local_pending_rename, 'UTF8'), 'hex') ~ c, false)
               OR COALESCE(last_error_kind = 'invalid_path' AND encode(convert_to(last_error, 'UTF8'), 'hex') ~ c, false) AS hit
        FROM publish_records, (SELECT '^(..)*(0[1-9a-f]|1[0-9a-f]|7f|c2[89][0-9a-f])' AS c) AS k
        WHERE local_path IS NOT NULL OR local_pending_rename IS NOT NULL) AS s;
  ```

取词查询（DR-R21-2）：要在命令里写某条记录的路径或目录时，不从别的查询结果、消息或 JSON 里抄，用这条查询按 `<ID>` 生成那个
shell 单词，只复制粘贴它。先用同一个 `<ID>` 跑上面的控制字符查询。会话先切到不加引号、不加表头的输出：SQLite 输入 `.mode list`
与 `.headers off`；PostgreSQL 在上面的 `SET client_encoding = 'UTF8';` 与 `SHOW client_encoding;`（必须显示 `UTF8`）之后输入
`\pset format unaligned` 与 `\pset tuples_only on`（不这样做，SQLite 的默认表格会给像数字的
文字加引号，PostgreSQL 的对齐输出会补空格，复制下来的就不是那个值）。`<名>` 换成下面之一，连同单引号照写：
- `'P'`：登记的报告路径（`local_path`），服务看到的样子（相对路径相对于容器里的 `/app`）；
- `'T'`：临时文件（`local_pending_rename`），服务看到的样子；
- `'P_DIR'`、`'T_DIR'`：它们所在的目录，以 `/` 结尾。

结果恰好一行，就是那个词：单引号括起，其中每个 `'` 写成 `'\''`，所以空格、`$`、反引号、`\`、`'`、`"` 都原样到达。一行都没有，
或这一行以 `STOP` 开头：**停下**交接。用到这个词的命令都在服务的容器里运行，工作目录是 `/app`（相对路径与服务解析得一样），
在它前面写 `--`，以 `-` 开头的路径也不会被当成选项（DR-R22-4）：
`docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/bin/<工具> rss-ai-news-scheduler <参数> -- <词>`。
`ls`、`stat`、`mkdir` 以服务的用户运行（不加 `--user`；`mkdir` 建出的目录归服务所有）。因为权限看不了
（`Permission denied`）就**停下**交接。
- SQLite：
  ```sql
  SELECT CASE WHEN v IS NULL OR v = '' THEN 'STOP: no such value'
              WHEN instr(v, char(0)) > 0
                   OR v GLOB '*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*'
              THEN 'STOP: control character'
              ELSE '''' || replace(v, '''', '''\''''') || '''' END AS word
  FROM (SELECT CASE <名>
                 WHEN 'P' THEN local_path
                 WHEN 'T' THEN local_pending_rename
                 WHEN 'P_DIR' THEN rtrim(local_path, replace(local_path, '/', ''))
                 WHEN 'T_DIR' THEN rtrim(local_pending_rename, replace(local_pending_rename, '/', ''))
               END AS v
        FROM publish_records WHERE id = <ID>);
  ```
- PostgreSQL：
  ```sql
  SELECT CASE WHEN v IS NULL OR v = '' THEN 'STOP: no such value'
              WHEN encode(convert_to(v, 'UTF8'), 'hex') ~ '^(..)*(0[1-9a-f]|1[0-9a-f]|7f|c2[89][0-9a-f])'
              THEN 'STOP: control character'
              ELSE '''' || replace(v, '''', '''\''''') || '''' END AS word
  FROM (SELECT CASE <名>
                 WHEN 'P' THEN local_path
                 WHEN 'T' THEN local_pending_rename
                 WHEN 'P_DIR' THEN rtrim(local_path, replace(local_path, '/', ''))
                 WHEN 'T_DIR' THEN rtrim(local_pending_rename, replace(local_pending_rename, '/', ''))
               END AS v
        FROM publish_records WHERE id = <ID>) AS r;
  ```

1. 核对镜像：`docker compose -f docker-compose.scheduler.yml config --images` 显示 compose **实际生效**的镜像，应只输出目标
   `<version>-scheduler`。插值时宿主 shell 里 `export` 过的 `RSS_AI_NEWS_VERSION` 优先于 `.env`，compose 把 `image:` 写死时只改
   `.env` 也无效，这两种情况这里都会暴露；一次性 migrate 经同一服务解析镜像，所以放在 migrate 之前
2. **核对实际挂载的 crontab**。外挂 crontab（`RSS_CRONTAB_FILE`，默认 `/app/crontab`）是非空普通文件时 entrypoint
   直接交给 supercronic，新镜像和新示例都改不了宿主上的这份文件。从 `docker compose -f docker-compose.scheduler.yml config`
   的 `volumes` 找到挂到 `/app/crontab` 的宿主文件（scheduler 还在运行时也可
   `docker exec rss-ai-news-scheduler sh -c 'cat "${RSS_CRONTAB_FILE:-/app/crontab}"'`），逐行核对推送行：配置了多个分类时
   必须是 `publish-all`；只发一个分类时写 `--category <KEY> publish`。裸 `publish` 在多分类配置下 exit 1，当天不会发出报告。
   `grep -nE '(^|[^[:alnum:]_-])publish([^[:alnum:]_-]|$)' <宿主 crontab>` 列出要核对的行：`publish-all` 不命中，`sh -c '… publish'`、
   `publish>>log`、`publish;` 都会命中；日志文件名之类同名片段也可能命中，逐行看即可。命中的推送行都必须带 `--category <KEY>`。每个任务只能写在一行（cron 不支持反斜杠续行）。
3. 有活动 reindex job 时先决定：用旧版二进制把它跑完，或准备升级后用新二进制 `reindex --abort <id>` 中止
   （有待应用迁移时新二进制不能续跑它）
4. 停 scheduler 并排空：确认没有 job 还在跑；同时停宿主 cron / systemd timer 和所有手工 writer（手工 `run`、`backfill` 等）
5. **备份数据库**（回滚只能靠它）。备份的是服务实际用的库：先做本清单开头的身份核对，`STOP` 就停下（DR-R21-1、DR-R22-4）。
   SQLite 在写者全部停止后把核对过的库文件 `<库>` 连同同目录的 `-wal` / `-shm`（存在时）一起复制到一个单独的目录（例如
   `cp -p -- '<库>'* backup-pre-<version>/`；标准布局下就是 `cp -p data/rss-ai-news.db* backup-pre-<version>/`）：这几个文件是一个
   备份集，回滚时整组恢复；PostgreSQL 用刚核对过的同一个 `'<URL>'`（不要用宿主 shell 的 `$DATABASE_URL`，它不一定是服务拿到的
   那个）：`pg_dump --format=custom --file=rss-ai-news-pre-<version>.dump '<URL>'`。确认备份文件非空再继续
6. 预检：用新镜像跑 `migrate check`，按结果分三种：
   - exit 0：没有待应用迁移（例如本版不含新迁移），跳过第 7 步的 `migrate run`；
   - exit 1 且错误种类为 `migrate_check_pending`：消息列出本次要应用的版本和已应用的个数，与发布说明核对**完全一致**才继续。
     从 v0.10.4 升到 v0.11.0 必须是 `pending: [8, 9, 10, 11], applied: 7`：已应用的历史先经校验、是合法前缀，7 个即 1–7。
     其它集合（例如指错 SQLite 路径时写池新建的空库是 `pending: [1, …, 11], applied: 0`）都停下（DR-R9-7）；
   - exit 78（`ConfigError`）：新镜像不接受这份配置。v0.10.4 能用、现在被拒的有路径模板、分类键或输出根里的控制字符
     （`… must not contain control characters (tab, newline, carriage return, ...): found '\t'`，R20-1，见上面"启动报 `ConfigError`"一节）：先改配置，再预检；
   - 其它（`migrate_check_drift`：checksum 不同、有未成功的行、有缺口或有本镜像不认识的版本——同时缺新版本时也是它；
     或连不上库、权限不足等）：停下排查，不要 `migrate run`。

   这一步可能正常地非零退出，所以脚本里要用 `if` 包住，并加全局 flag `--output-format json`（写在 `migrate` 之前），按错误种类
   **和**完整的待应用集合放行，例如：

   ```sh
   expected='pending: [8, 9, 10, 11], applied: 7'   # 本次升级：已应用 1–7，待应用恰为 8–11
   if out=$(docker compose -f docker-compose.scheduler.yml run --rm --no-deps --entrypoint /usr/local/bin/rss-ai-news \
       rss-ai-news-scheduler --config-dir /app/configs --output-format json migrate check); then
       echo "no pending migration"
   else
       case "$out" in
           *'"kind":"migrate_check_pending"'*"$expected"*) echo "pending 8-11 on 1-7: continue with migrate run" ;;
           *) echo "$out" >&2; exit 1 ;;
       esac
   fi
   ```
7. 只跑**一次**显式 `migrate run`（单进程）。SQLite 上 sqlx 0.9.1 的迁移锁是空操作，两个新版进程同时从旧 schema 启动会重做
   同一迁移（从 0007 升级时报 `duplicate column name: stage_attempt_count`）；旧版进程遇到新迁移则因未知版本失败。
   之后再跑一次 `migrate check`，必须 exit 0，否则停下（脚本里不用 `if` 包它，让 `set -e` 生效）；若仍报活动 reindex job，只能用
   新二进制 `reindex --abort <id>` 中止后再迁移
8. **处理被隔离的旧记录**（从 v0.10.4 升级时必做；ADR 0012 §3）。迁移 0011 会把旧版进入过远端阶段、却没有回执的发布记录
   一律标成"结果未知"：旧版既不记录写到哪里，也不记录写了什么，这类记录的报告可能已经发到 GitHub。它们会一直占住快照里的文章，
   与它们重叠的、升级前已冻结的新快照也会停在发送前等待。自动核对（settle）只在 GitHub 上找到报告时确认记录，从不释放文章：
   其余结果未知的记录——failed-unknown，以及带标记、lease 已过期的 `stored_local`，不论新旧——都由 `publish-audit` 列出，只能由
   运维用 `--found` / `--absent` 处理（R8 D1）。**分两次调用**（DR-R8-5）：
   1. 先只列表：用同一服务跑 `rss-ai-news --config-dir /app/configs publish-audit`（settle 把记录交给运维时，消息里给的列表命令是
      `rss-ai-news --category='<键>' publish-audit`，键含控制字符时是 `rss-ai-news publish-audit`；这里不带分类列出全部，不用从
      消息里抄键，DR-R21-4）。列表**只读**打开数据库：不迁移、不轮换配置，
      迁移未全部应用时直接失败（exit 1，`migration failed: 4 migration(s) pending: [8, 9, 10, 11]`），什么都不写——所以它必须在第 7 步
      `migrate run` 和其后 `migrate check` exit 0 **之后**跑。每次调用只读一次 HEAD，所有证据固定在该提交上；每条记录列出 id、分类、
      状态、报告日期、`last_error`、记录的路径与候选（或 `none (legacy)`），证据按项列出，每项标明目的地、路径与提交：当前渲染路径与
      记录路径各自的树条目（`file` 及其 blob、`absent`、`symlink`、`submodule`、`directory`；读取失败为 `unknown (could not check)`）、
      近期触及它的至多 10 个提交，有候选的记录还给出候选在何处出现（`candidate seen`；查找失败、或 HEAD 与目标都没读到时
      `candidate seen: unknown`）。只有**所有 writer 都停着**（第 4 步：scheduler、宿主 cron、手工 writer）时取的列表才能作为确认的
      依据；writer 运行时也能列，但那份列表只供观察，不要据它确认（DR-R10-3）
   2. 再逐条确认，每条一次调用（确认按正常写入路径打开数据库），所有 writer 仍停着。**每条确认之前重新列一次**，在这份新列表上
      判断这一条：上一条确认、或者两次调用之间的任何写入都可能改变它的证据。确认命令先取证、不写，pretty 输出在写入前打印证据与
      `about to record: …`。确认只比较它自己这次调用里取证与写入之间的行版本，看不到你读列表之后、它开始取证之前发生的再次 claim、
      授权或释放——这一点只能靠 writer 停着、每条之前重新列表来保证；即使如此，跨机器的墙钟回拨加上 claim 计数的退还仍可能让行版本
      重复，见 [ADR 0012 §3](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md#3-多报告重试幂等) 末尾残留清单的
      "B1 的行版本可能重复"一条（待 Develata 签认）。标为 `unknown` 的证据项（读取超时、限流、截断）**不是**"不在"：不要据此
      `--absent`，稍后重新列出。确认被拒绝、说记录 "changed after its evidence was gathered"（取证之后被 claim、再次授权发送或释放过）
      时什么都没写：回到第 1 步重新列出、重新判断。确认把证据摘要（固定的 HEAD 或回执提交、各路径条目、候选、行版本）一并记入
      `last_error`：
      - 报告已在 GitHub 上：`publish-audit --found <ID>`。该路径在固定的 HEAD 上必须是**普通文件**（mode 100644 / 100755；symlink、
        submodule 一律拒绝）；有候选的记录，文件必须是候选之一，或该路径的历史中出现过候选，否则拒绝（`publish_audit_refused`，
        exit 1，什么都不写）。确认后记录转为 `published_remote`，仍待发布的文章记为已发布。有候选的记录只能确认**它记录的路径**：
        `--path` 要么省略，要么与记录的路径完全相同；手写的路径含空段、`.`、`..` 或首尾 `/` 一律拒绝；
      - 有候选的记录，你已知报告落地在某个提交 H，但它不在 HEAD 与最近 10 个提交里（之后同一路径又改了很多次，或 HEAD 上已删除）：
        `publish-audit --found <ID> --commit <H>`（40 位小写十六进制，不带 `--target`），在记录的目标与路径上核对 H 的树条目是普通
        文件、blob 属于候选，回执记为 H；
      - 记录了路径、却没有候选的行（不是 legacy，也没有可核对的 blob）：`--found` 一律被拒绝。报告确实不在时 `--absent`；报告其实已在
        远端时不要 `--absent`（会释放已发布的文章），保留这条记录、写进 handoff；
      - legacy 记录（没有记录的写入）的报告在**另一个仓库或分支**（旧版当时配置的目标不同）：
        `publish-audit --found <ID> --target='<owner/repo:branch>' --path='<P>' [--commit <SHA>]`（这两个值是操作员自己给的证据，不取自
        库，照上面的规则写在单引号里，DR-R21-2；与选项名用 `=` 连写：`--path '-news/a.md'` 这样分开写时，以 `-` 开头的路径会被当成
        选项、命令在解析参数时就退出，DR-R22-2）。`--target` 只用于 legacy 行，必须与
        `--found`、`--path` 同用；用配置的 token 在该目的地的 HEAD（或给定提交，40 位小写十六进制）上只读核对，`P` 须是普通文件，
        回执记为该目的地的（`--target` 就是配置的目标时沿用本次调用固定的 HEAD）；
      - 报告不在：`publish-audit --absent <ID>`，记录转为 `failed` / `remote_write_absent`，文章回到选稿池；带标记的 `stored_local`
        记录也由此成为终态，不会再被发送。

      发送与本地落盘之后还会遇到三种情况（R9，ADR 0012 §3）：
      - 本次运行的 settle 刚看到某目标被 GitHub 限流、等待尚未过去：同一次运行的发送阶段不 claim、不发送，`publish` /
        `publish-all` exit 1，事件为 `publish_failed`（`github_rate_limit`，`claimed = false`），消息 `not sent: <目标> is rate
        limited until <时刻> …; the record is left for a later run`。记录原样留着（没有 claim，没有写 GitHub），只有之后**命中同一条
        记录**的运行才会发送它（DR-R10-4）：普通记录要在那个时刻之后对同一天再跑一次——`rss-ai-news --config-dir /app/configs publish --from-record <ID>`（`<ID>` 是这条
        被留下的记录，DR-R21-2），或 D 在
        `target_timezone` 里仍是今天时的 scheduler 运行——它们用同一个 active 键。换了日期的运行（例如第二天的 scheduler）为那一天新建
        记录，不碰这一条，它的快照仍占着其中的文章，第二天的日报选不到它们。D 过去之后要发送它只能手工
        `rss-ai-news --config-dir /app/configs publish --from-record <ID>`（DR-R21-2；它拒绝时**停下**，消息见本清单开头的填值约定，DR-R21-4），而且**先跑下面的同日查询**（`<ID>` 是这条被留下的 active 键记录，DR-R11-1、DR-R20-1）：
        `o.id` 里除它本身以外没有别的已发布或未决记录，才可以手工发布。有别的记录（例如同一天另一条已由 `--found` 确认的 `--force`
        记录，写的是同一路径 P）就**不要发布**：这次发布会把那份已确认的报告替换成这条记录的快照，而目的地占用检查只拦其他分类的
        记录。这时**停下**交接，写进 handoff（DR-R22-2）。`--force`
        记录连同一天的普通重跑也命中不了（普通发布用 active 键，不用它的 render 版本）：停在中间状态（`pending` /
        `snapshot_frozen` / `rendered` / `stored_local`）、没有恢复标记的 `--force` 记录同样**停下**交接，不要自己照
        [ADR 0012 §Consequences](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md#负面后果--代价) 里 `--force` 记录无法
        定向续跑一条去核实、改动它（DR-R22-2）
      - 本地报告已提交、临时文件却没改名到位：每次 `publish` / `publish-all` 入口的维护步骤都会重试，失败时发 `publish_local_rename_pending`
        警告（`report recorded but not yet in place at <P>: <错误>; later maintenance runs retry it; while the cause of a refusal
        remains the mark stays, unless a newer commit of the same path supersedes it`，R15-5：同一路径有更新的提交时，旧的临时文件被
        丢弃、旧标记被清掉，即使拒绝的原因还在）。临时文件已不在、`P` 也不是那份报告时发
        `publish_local_file_missing`（消息为 `the report of publish record <ID> is not in place at <P> and its temp file is gone; regenerate
        it with …` 接着反引号里的补救命令 `rss-ai-news rebuild-report --publish-id <ID> --to-registered-path`，再是 `(the pending rename
        is kept until the report is in place)`；`<P>` 含控制字符时显示成带引号的转义形式），补救命令只含记录 id（DR-R21-2）：在服务的容器里照做（见回滚第 3 步 `report_missing` 一条的命令：
        登记的路径是相对路径时按进程的工作目录解析，服务的容器以 `/app` 为工作目录，同服务一样）。它拒绝、什么都不写时**停下**交接：
        `rebuild-report --to-registered-path: publish record <ID> has no registered report path; nothing was written (stop and hand off)`，
        或登记的路径含控制字符（T2 之前登记的）时
        `rebuild-report --to-registered-path: the registered report path of publish record <ID>, "<转义后的路径>", contains a control character (registered before such paths were rejected); nothing was written (stop and hand off)`，
        或这条记录的分类不在当前配置里时 `config: category "<键>" not found`（DR-R21-4）。改名标记在报告就位之前一直保留（同样除非被同一路径更新的提交取代）。P 不是普通文件（符号链接、FIFO、socket、设备、目录）时这条命令拒绝、什么都不写，
        按回滚第 3 步的同一做法停下交接（DR-R11-3、DR-R21-3）。`publish_local_rename_pending` 的说明是 `now resolves to the directory …`（路径上
        的链接在提交之后改指过），或 `the directory <暂存> … was staged in cannot be resolved` 时，不要改指链接、不要重建、不要手工清
        标记：按回滚第 3 步的停下清单记下来，等人决定（DR-R13-1）。说明是 `the temp file <T> is <种类>, not a regular file; …` 时
        （Linux，R14-1：临时文件被换成了链接、FIFO 等），或 `the temp file <T> has <n> links, not 1 …` 且 `<n>` 大于 1 时（Linux，
        R15-1：临时文件还有别的名字），或 `the temp file <T> does not hold the report its name records …` / `… has no blob id in
        its name …` / `… changed size while it was checked …` 时（R18-1、R19-1：临时文件的内容与名字不符、名字里没有 blob id，
        或核对期间长度变了），同样停下，不要动 T、它的别的名字和它指向的文件，
        不清标记，做法见回滚第 3 步 `failed` 里临时文件的一条（`cannot read the temp file <T> to check what it holds: …` 时排除原因
        后重跑）；
        说明是 `the temp file <T> was removed after it was opened (it has no other name); nothing was renamed` 时不同（R17-2，链接数为 0）：T 在这次打开之后被另一个服务进程删掉了，没有别的名字：重跑并以新结果为准
        （重新运行 `publish-maintenance`，按这一次的结果处理）。说明是
        `invalid path: the report path <P> is a symbolic link; replace or remove it by hand` 时（R15-4：P 在暂存之后才变成符号链接），
        按回滚第 3 步 `failed` 里 P 是符号链接的一条处理；是 `the access ACL of <P> changed while it was read; nothing was renamed`
        时（Linux，R15-3），等没有人在改 P 的 ACL 或权限时重跑即可
      - 报告路径的最后一级是符号链接（R15-4，Develata L1，所有平台）：发布**不替换**它，在写任何东西、提交任何东西之前拒绝——
        `publish` exit 1，`store_local=Failed { error_kind: "invalid_path" }`，记录转为 `failed`；消息在这条记录的 `last_error` 和
        `publish_failed` 事件里：`invalid path: the report path <P> is a symbolic link; replace or remove it by hand`。链接的目标不变。
        路径上**目录**里的链接照旧跟随（I2/J2），这里只管最后一级。处理（写者都已停下；DR-R16-1）：
        1. **先**查这个路径上的其他记录，不分分类、日期与状态，在动这个链接、做任何 `--force` 之前。`<ID>` 是被拒的这条记录。
           被拒的记录没有 `local_path`（暂存之前就拒绝，什么都没记下），路径由查询从它的 `last_error`（上面那条消息）里按头尾两段
           固定文字取出，不手输（DR-R20-1）。先用 `<ID>` 跑本清单开头的控制字符查询，再在交互式会话里执行（两方言通用）：
           ```sql
           WITH r AS (
             SELECT id,
                    last_error_kind = 'invalid_path'
                    AND substr(last_error, 1, length('invalid path: the report path ')) = 'invalid path: the report path '
                    AND substr(last_error, length(last_error) - length(' is a symbolic link; replace or remove it by hand') + 1)
                        = ' is a symbolic link; replace or remove it by hand' AS message_ok,
                    CASE WHEN length(last_error) > length('invalid path: the report path ') + length(' is a symbolic link; replace or remove it by hand')
                         THEN substr(last_error, length('invalid path: the report path ') + 1,
                                     length(last_error) - length('invalid path: the report path ') - length(' is a symbolic link; replace or remove it by hand')) END AS p
             FROM publish_records WHERE id = <ID>)
           SELECT r.id AS refused, r.message_ok, r.p, h.id AS holder, h.category_key, h.report_date, h.state,
                  h.local_stored_at, h.local_pending_rename
           FROM r LEFT JOIN publish_records h
             ON r.message_ok AND h.local_path = r.p AND h.id <> r.id AND h.local_stored_at IS NOT NULL
           ORDER BY h.id;
           ```
           与发布时的路径占用检查一样按 `local_path = …` 的拼写比较：经别的拼写、别的链接到达同一文件的记录查不出来。
           - 一行都没有（`<ID>` 不对或连错了库），或 `message_ok` 不是 `1`（PostgreSQL 为 `t`；这条记录的 `last_error` 不是上面那条
             消息）：**停下**交接；
           - 有一行的 `holder` 不为空：**停下**——链接留着，不要 `--force`，交给人。这是路径碰撞（另一条记录，可能是另一个分类、另一天的，登记
             的就是这个 P：删掉或换掉链接，它的报告就从登记的路径上消失了，而它没有标记可供恢复），或是一条已提交、还没就位的记录
             （`stored_local`、带 `local_pending_rename`：`--force` 的新记录会取代它，它的临时文件被丢弃、标记被清掉，这份报告就丢了）。
             把查询结果、链接和它的目标写进 handoff；
           - 只有一行、`holder` 为空：同样**停下**交接（DR-R21-1）。替换或删除这个链接要在宿主上写出它的路径，手册不给这样的
             命令；接手的人看清这个链接和它的目标之后**有意识地**手工替换或删除它——删除链接不动它的目标；不要改它的目标——把决定
             和理由写进 handoff。
        2. 链接处理好之后补发这一天：只有被拒的记录持有这个分类这一天的 active 键（普通发布的记录）时，同一天的普通重跑才命中它，报
           `publish record is in conflicting state: failed`；它本身是 `--force` 记录时不会命中。要补发，按下面的同日守卫（`<ID>` 是被拒的这条；
           只有锚行、`o.id` 为空才 `--force`，有别的记录就留给之后的日报），与模板渲染出非法路径时相同
      - `path_template` 或 `github_path_prefix` 渲染出空段、`.` 或 `..`（例如含 `//`、`./`）的报告路径：发送时以 `invalid_path` 拒绝，
        不授权、不写 GitHub；但这是永久错误，本地报告已经写出，记录转为 `failed`（DR-R10-4）。改正模板后，同一天的普通重跑只报
        conflict（`publish-all` 记 `record_failed`）。要补发这一天，按下面的同日守卫处理（`<ID>` 是这条 `failed` 记录）：只有锚行、`o.id` 为空才 `--force`，有别的记录就留给
        之后的日报；之后按 active 键核实，才恢复这个分类的普通发布

   `--absent` 的记录报告日期是**今天**，或是**昨天**而文章已接近选稿窗口下沿时，先查这个分类、这一天还有没有已发布、已确认
   找到或仍未决的记录（DR-R9-6；这一节的查询都在数据库的交互式会话里输入，见本清单开头，先做身份核对，DR-R22-4。`<ID>` 是 `--absent` 释放的那条记录，
   或上面被拒、要补发那一天的那条；分类 `<K>` 与日期 `<D>` 由查询从它取，结果的第一列 `anchor` 就是它，DR-R20-1）：
   ```sql
   SELECT a.id AS anchor, a.category_key, a.report_date, o.id, o.state, o.idempotency_key
   FROM publish_records a LEFT JOIN publish_records o
     ON o.category_key = a.category_key AND o.report_date = a.report_date
    AND (o.state IN ('published_local', 'published_remote') OR o.last_error_kind = 'remote_write_unverified')
   WHERE a.id = <ID>
   ORDER BY o.id;
   ```
   一行都没有：`<ID>` 不对或连错了库，**停下**。只看有没有行、`o.id` 是否为空，不从结果里抄任何值（DR-R21-2）；下面说的
   `<K>`、`<D>` 指锚行这条记录的分类与日期。
   - 有一行的 `o.id` 不为空：**不要** `--force` 这一天。`--force` 按此刻的候选池重建这一天的报告、写到同一路径，覆盖已发布（或可能已落地）的
     那份：被 `--found` 确认的文章已是已发布，不会再入选，于是从当天的报告里消失（dry run #3，证明里实测复现）。被释放的文章留给
     之后的日报；若它们会在那之前掉出窗口，临时调大 `candidate_window_hours`，那次运行之后按下面的比较核对它们确实入报。
   - 只有一行、`o.id` 为空：**确认后立即补发**：`rss-ai-news --config-dir /app/configs publish --from-record <ID> --force`（`<ID>` 就是
     锚行那条；分类与日期由程序从它取，DR-R21-2；它拒绝时什么都不发布，**停下**，消息见本清单开头的填值约定，DR-R21-4）。释放的记录若正是
     D 的 active 键记录，这个键已是终态（`failed`），普通 `publish` 只报 conflict；`--force` 新建一条 render 记录，并按此刻的窗口选稿，
     被释放的文章才不会在等下一份日报时掉出窗口。窗口是从运行时刻往前
     `candidate_window_hours`（默认 48）小时：更早的文章不会被选中，确有需要时临时调大 `candidate_window_hours` 再补发。

   两种情况下——以及本步任何 `--found` 确认过、日期在 `target_timezone` 里还没过去的记录——**普通发布也不能碰这一天**，直到下面的
   核实通过（DR-R10-2）：scheduler（crontab 的推送行与 `run` 行）、宿主 cron 和
   手工的 `publish` / `publish-all` / `run` 不带 `--date` 时按 `target_timezone` 取当天，只要当天还是 D 就发布 D，用的是 D 的
   active 键（`<K>-<D>-v<当前 active render 规则的 id>`）。这个键下还没有记录时——例如 A、B 都是旧版 `--force` 建的，或 D 的报告
   刚由上面的 `--force` 补发——普通发布为 D 新建记录、按此刻的候选池选稿（`--found` 确认的、刚补发的文章都已发布，不会再入选，
   入选的是之后抓到的文章）、写到同一路径，覆盖那份报告（证明里两种都实测复现）。所以第 9 步启动之前查 D 的 active 键记录：
   ```sql
   SELECT a.id AS anchor, a.category_key, a.report_date, p.id, p.state
   FROM publish_records a LEFT JOIN publish_records p
     ON p.category_key = a.category_key AND p.report_date = a.report_date
    AND p.idempotency_key = a.category_key || '-' || a.report_date || '-v'
                            || (SELECT r.id FROM rule_versions r WHERE r.kind = 'render' AND r.status = 'active')
   WHERE a.id = <ID>;
   ```
   一行都没有：**停下**。恰好一行、`p.id` 不为空且 `state` 为 `published_local`、`published_remote` 或 `failed`，才算核实为终态：普通发布对它什么都不做，或报 conflict
   （`publish-all` 记 `record_failed`、跳过这个分类），可以照常启动。`p.id` 为空，或是 `pending` / `snapshot_frozen` / `rendered` /
   `stored_local`：这个分类的普通发布一直停着，直到 D 在 `target_timezone` 里已经过去——scheduler 不启动，或先注释掉 crontab 里的
   推送行和 `run` 行、只留 `ingest` / `ai-run`（`publish-all` 与 `run` 覆盖所有分类，不能只关一个分类；只发这个分类的
   `--category <K> publish` 行可以单独注释），也不要手工 `publish` / `publish-all` / `run`。

   两种情况都比较完整的文章 id 集合：`--absent` 释放的文章（`<ID>` 是那条记录）与之后收入它们的已发布记录。按文章 id 关联，不按记录
   创建的先后：之后那天的记录可能在 `--absent` 之前就已建好（id 比 `<ID>` 小），在释放之后才选稿（DR-R10-2，证明里实测复现）：
   ```sql
   SELECT r.article_id, p.id AS published_in, p.report_date, p.state,
          COALESCE(p.remote_published_at, p.local_stored_at) AS landed_at
   FROM publish_items r
   LEFT JOIN publish_items i ON i.article_id = r.article_id AND i.publish_record_id <> r.publish_record_id
   LEFT JOIN publish_records p ON p.id = i.publish_record_id AND p.state IN ('published_local', 'published_remote')
   WHERE r.publish_record_id = <ID>
   ORDER BY r.article_id, p.id;
   ```
   释放时仍为 `ready_for_publish` 的每一篇，都要至少有一行 `published_in` 非空（收入它的已发布记录，`landed_at` 是它的回执时刻）；
   掉出窗口的除外，记进 handoff。D 过去之后再核对 D 的报告没有被换掉：
   ```sql
   SELECT a.id AS anchor, o.id, o.state, o.idempotency_key
   FROM publish_records a LEFT JOIN publish_records o
     ON o.category_key = a.category_key AND o.report_date = a.report_date
    AND o.state IN ('published_local', 'published_remote')
   WHERE a.id = <ID>
   ORDER BY o.id;
   ```
   一行都没有：**停下**。`o.id` 只应是守卫查到的已发布记录（`--found` 确认的那条），或上面补发的那条 `--force` 记录；多出一条已发布记录，说明它写过同一路径、
   换掉了那份报告，记进 handoff。

   优先处理两类记录：文章仍在选稿窗口内的；**或**与待发快照重叠的——即使文章已出窗，它也挡着那份快照（以及快照里的新稿）。
   后者用这条只读查询列出（两方言通用）：
   ```sql
   SELECT DISTINCT u.id AS unresolved_id, p.id AS waiting_id, p.category_key, p.report_date, p.state
   FROM publish_records u
   JOIN publish_items ui ON ui.publish_record_id = u.id
   JOIN publish_items pi ON pi.article_id = ui.article_id AND pi.publish_record_id <> u.id
   JOIN publish_records p ON p.id = pi.publish_record_id
   WHERE u.last_error_kind = 'remote_write_unverified' AND u.state IN ('failed', 'stored_local')
     AND p.state IN ('snapshot_frozen', 'rendered', 'stored_local')
     AND COALESCE(p.last_error_kind, '') <> 'remote_write_unverified'
   ORDER BY u.id, p.id;
   ```
   拿不准时先不确认，代价只是这些文章暂缓发布，不会重复发布。列表为空即可跳过这一步。

   随后按条件做两项一次性修复（都只读查询判断，非 0 才需要）：
   - 历史 `publish_skipped`（v0.10.x 中过滤结果先完成，就把有保留结果的文章留在 `publish_skipped`，DR-S6）：
     ```sql
     SELECT fs.category_key, COUNT(*) AS articles
     FROM articles a
     JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
     JOIN feed_sources fs ON fs.id = fe.source_id
     WHERE a.state = 'publish_skipped'
       AND EXISTS (SELECT 1 FROM article_ai_results r
                   WHERE r.article_id = a.id AND r.state = 'succeeded' AND r.keep_decision = 1)
     GROUP BY fs.category_key ORDER BY fs.category_key;
     ```
     有行的分类各跑一次 `rss-ai-news --config-dir /app/configs <词> backfill --target ai --repair-publish-skipped`（可加 `--date-from` /
     `--date-to`；只修复，不入队、不调 AI；见 [cli-reference](./cli-reference.md) `backfill`）。`<词>` 不从上面的结果里抄，由下面这条
     查询按同样的条件生成，每个分类一行 `--category='<键>'`（`=` 连写，以 `-` 开头的键也不会被当成选项；键里的 `'` 写成 `'\''`），
     原样粘贴；会话先切到取词查询那样的输出（SQLite `.mode list`、`.headers off`；PostgreSQL 先 `SET client_encoding = 'UTF8';`、`SHOW client_encoding;`——必须显示
     `UTF8`，不是就停下——再 `\pset format unaligned`、
     `\pset tuples_only on`），含非 ASCII 的键按本清单开头的规则在 UTF-8 终端里粘贴；某一行以 `STOP` 开头就停下交接（DR-R21-2）：
     ```sql
     SELECT CASE WHEN instr(fs.category_key, char(0)) > 0
                      OR fs.category_key GLOB '*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*'
                 THEN 'STOP: control character'
                 ELSE '--category=''' || replace(fs.category_key, '''', '''\''''') || '''' END AS word
     FROM articles a
     JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
     JOIN feed_sources fs ON fs.id = fe.source_id
     WHERE a.state = 'publish_skipped'
       AND EXISTS (SELECT 1 FROM article_ai_results r
                   WHERE r.article_id = a.id AND r.state = 'succeeded' AND r.keep_decision = 1)
     GROUP BY fs.category_key ORDER BY fs.category_key;
     ```
     PostgreSQL 用同一条，只把 `CASE WHEN` 的条件换成
     `encode(convert_to(fs.category_key, 'UTF8'), 'hex') ~ '^(..)*(0[1-9a-f]|1[0-9a-f]|7f|c2[89][0-9a-f])'`
   - v0.5.2 及更早版本遗留的 `discovered` 条目：`SELECT COUNT(*) FROM feed_entries WHERE state = 'discovered';` 非 0 时跑
     `rss-ai-news --config-dir /app/configs backfill --target extract --include-legacy-discovered`。这个计数是上限：守卫只恢复可安全
     重抓的行（canonical、无文章、无 lease、同链接无文章），其余照旧计入 `feed_entries_discovered_skipped`。注意这条命令同时是一次
     普通的 extract 回填：窗内的 `failed` 条目也会重置为待抓取，不给 `--date-from` / `--date-to` 时是全部；用 `--category` 与时间窗
     限定范围
9. 第 8 步处理过（`--found`、`--absent` 或补发）、在 `target_timezone` 里还没过去的每个（分类，日期）都按第 8 步核实过 active 键
   之后（DR-R10-2），启动第 1 步核对过的镜像
   （`docker compose ... up -d`），再恢复宿主 cron

回滚：**回滚就是恢复升级前的备份**（第 5 步）。CLI 没有 down 迁移（`migrate` 只有 `run` / `check`），而旧版二进制拒绝含有
它不认识的迁移版本的库：写命令打开库时 sqlx 报版本缺失，只读命令报迁移历史不一致。所以只换回旧镜像不行。

当前不保证跨 minor 的向下兼容。**跨 minor 回滚（从 v0.11.x 回到 v0.10.4，唯一支持的回滚目标，DR-R12-4）是重大事件**：按下面的步骤逐条执行，任何一步失败
就停下，事后写 handoff（DR-R8-4）。恢复备份会同时撤回升级之后的发布回执和文章状态，而已经发到 GitHub（或写进 `output/`）的报告
还在：跳过第 3、7、8 步，旧版会把这些文章再选进别的日报，或为同一天重新生成报告并覆盖它。所用脚本在 [rollback/](./rollback/)，
取**升级后版本**对应 tag 里的那一份。镜像里没有数据库客户端：第 1–3 步每次打开库之前先做本清单开头的身份核对（升级后的镜像有 `database-identity`，DR-R22-4）；SQLite 用宿主上的 `sqlite3`（库在挂载的 `./data`）；PostgreSQL 的
`psql` / `createdb` / `pg_restore` 用本机的，或临时容器（例如 `docker run --rm -it -v "$PWD:/work" -w /work postgres:16 psql …`）。
所有命令都在 compose 目录（`docker-compose.scheduler.yml`、`data/` 与升级第 5 步的备份所在的目录）里执行；第 3、7、8 步读写
`rollback-export/` 的命令写成子 shell `(cd rollback-export && …)`，当前 shell 不离开 compose 目录，第 4 步起的相对路径
（`data`、`backup-pre-<version>/`、`rss-ai-news-pre-<version>.dump`、`data-restored`、compose 文件）因此都能找到（DR-R11-2）。

1. 停 scheduler、宿主 cron 和所有手工 writer，确认没有 job 在跑（同升级第 4 步）
2. 仍用**升级后**的镜像处理结果未知的记录：writer 已在第 1 步停下，先 `publish-audit` 列表，再逐条 `--found <ID>` /
   `--absent <ID>`，每条之前重新列一次（同升级第 8 步）。
   确认不了的会在下一步以 `unresolved` 导出，它们的文章按已发布处理、日期也被关上：宁可暂不发布，也不重复发布
3. **恢复之前**，先让本地报告全部就位，再导出（DR-R10-1）。恢复出的 v0.10.4 库没有 `local_pending_rename` 列：本地已经提交、
   报告却还在临时文件里（没有改名到 `local_path`）的记录，回滚之后再没有任何东西会把它改名到位。
   1. 第 1 步已停掉所有 writer；从最后一个 writer 停下起，至少再等一个发布 lease（`[lease].publish_duration_seconds`，默认
      600 秒）。在这之前恢复、复制或迁移过输出目录的，先看下面"从备份恢复、复制或迁移过输出目录之后"一段（DR-R18-2）。第一次运行
      maintenance 之前，先在库的交互式会话里跑本清单开头的**全库闸门**：`hits` 不是 `0` 就**停下**交接，不运行 maintenance——它会
      按这些登记的路径改名、清标记（DR-R21-1）。然后在
      compose 目录（`docker-compose.scheduler.yml` 所在的目录）里，用**升级后**的镜像运行，并保存**这一次**的输出与退出码。`n` 是第几次运行：第一行取下一个还没用过的序号，所以每次运行（包括之后的重跑）都原样执行这一整段，已保存的输出不会
      被覆盖：
      ```sh
      n=1; while [ -e "maintenance-$n.json" ]; do n=$((n + 1)); done
      rc=0
      docker compose --progress quiet -f docker-compose.scheduler.yml run --rm --no-deps -T \
        --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs --output-format json \
        publish-maintenance </dev/null >"maintenance-$n.json" || rc=$?
      printf '%s\n' "$rc" >"maintenance-$n.exit"
      ```
      它只运行发布 maintenance（回收过期的 lease、终结预算耗尽的记录、把待改名的本地报告改名到位），与每次发布入口用同一套改名、
      最终权限（沿用被替换文件的权限）、fsync 与内容核对；只处理本地文件，不访问 GitHub；按正常写入路径打开数据库。`-T` 不分配
      终端，stdout 里只有 JSON（日志在 stderr）；`</dev/null` 让 compose 不去读终端里接着粘贴进来的行（否则它会把下一行
      保存退出码的那一行当作容器的输入吞掉）；`|| rc=$?` 让 shell 开着 `set -e`（`errexit`）时也不会在预期的 exit 1 处直接退出，
      退出码照样写进 `.exit`；全局选项 `--progress quiet` 抑制 Compose 进度输出，服务继续使用身份核对时的环境变量解析数据库地址（DR-R16-2）；全局 flag `--output-format` 写在子命令**之前**，写在后面会以参数错误 exit 2
      （DR-R14-1）。必须 **exit 0**（`maintenance-$n.exit` 是 `0`，JSON 的 `summary.pending_renames_left` 是 `[]`）才继续。
      exit 1 时 `summary.pending_renames_left[]` 每条给出 `publish_record_id`、`local_path`（P）、`temp_path`（T）、`reason`、
      `detail`，`report_missing` 还有 `hint`；按 `reason` 处理，下面引用的消息都是 `detail`。判断与取证都读**这一次**保存的输出：
      不要为了看 JSON 再跑一次 maintenance——它会写库、改名、处理上一次没轮到的记录，第二次的输出已不是这一次的现场（DR-R15-1）。
      下面说"再运行 `publish-maintenance`"时，都是原样再执行这一整段（它自己换到下一个 `n`）：
      - `within_lease`：提交不到一个 lease，没有处理。说明刚有 writer 写过：回到第 1 步确认都已停下，等满一个 lease 再运行。等满之后
        仍是 `within_lease`（例如 `local_stored_at` 记在未来：主机时钟偏差），停下排查；
      - `not_taken`：一次至多处理 500 条，本次没轮到：再运行一次；
      - `report_missing`：临时文件已不在，`P` 上也不是提交的那份报告（或不是普通文件）。这条的 `hint` 是
        `rss-ai-news rebuild-report --publish-id <ID> --to-registered-path`：只含记录 id，不含路径，什么都不用从 JSON 里抄（DR-R21-2）。
        在服务的容器里运行它——登记的路径是相对路径时按进程的工作目录解析，服务的容器以 `/app` 为工作目录，同服务一样：
        `docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs rebuild-report --publish-id <ID> --to-registered-path`，
        再运行 `publish-maintenance`。它拒绝、什么都不写时（没有登记路径、登记的路径含控制字符，或分类不在当前配置里；三条消息见上面第 8 步的
        `publish_local_file_missing` 一条）**停下**交接。`--to-registered-path` 与 `--output` 一样原子写入（R11-5）：在 P 的目录里新建一个临时文件（0600）写入并 fsync，按发布
        的同一规则给最终权限（沿用被替换文件的权限，没有旧文件时取该目录的默认创建权限；Linux 上经临时文件的一个描述符、按固定顺序
        做，R14-1、R15：先核对临时文件是普通文件、只有一个链接，给它加锁、设为 0600，**然后**才看 P、探测默认创建权限；P 的访问 ACL
        读两次，不一致即拒绝；P 有 ACL 时只在 P 的属主与属组都和临时文件相同时复制它，否则拒绝，复制是最后一次权限修改；P 没有 ACL 时
        去掉临时文件从目录默认 ACL 继承来的 ACL，再设 P 的权限位，R13-1），改名替换 P（改名之后才放开锁），再 fsync 目录（只在 Unix 上，包括容器内；原生 Windows 不 fsync 目录，DR-R12-3）。P 已存在却
        不是普通文件（符号链接、FIFO、socket、设备、目录）时它拒绝，exit 1（JSON `errors[]` 的 kind `rebuild_output_not_a_regular_file`，
        消息 `rebuild-report --to-registered-path <P>: it is a <symlink|FIFO|socket|device|directory>, not a regular file; nothing was written and it was not opened (inspect it; replace or remove it only deliberately, then run again)`；
        `--output` 的同一拒绝把参数名换成 `--output`），什么都不写，也不打开 P：这时**停下**交接（DR-R11-3、DR-R21-3）。消息括号里
        的 "inspect it; replace or remove it…" 是程序的说明，不是手册的步骤：不要替换或删除 P（P 是链接时同上面第 8 步的链接一条，
        停下交接），把查询结果与消息写进 handoff。P 的目录不存在时它同样 exit 1，消息为 `publish: local IO failure: …`（JSON `errors[]` 的 kind
        `runtime`，DR-R12-3）。Linux 上权限这一步不成时同样 exit 1、kind `runtime`，P 不被替换、保留它的 ACL，临时文件**尽力**删除（删除
        本身失败时只记一条 warning 日志 `failed to remove publish temp file`，字段 `temp` 是临时文件的路径，按它人工处理）：拒绝是
        `publish: local IO failure: cannot keep the access ACL of <P>: <原因>; <P> keeps its ACL and is left as it is`（原因见下面
        `failed` 里的 ACL 一条），其它失败是 `cannot read the access ACL of <P>: …`、`the access ACL of <P> changed while it was read;
        nothing was renamed`、`cannot copy the access ACL of <P>: <错误>; the temp file was made private again (mode 600)`（或
        `…; the temp file could not be made private again (<错误>): its permissions are not confirmed`）、`cannot read the owner of
        <P>: …`、`cannot remove the access ACL the temp file <T> inherited (it replaces <P>, which has none): …`、`cannot set the mode
        <八进制> on the temp file <T>: …`，临时文件本身的几种（见下面 `failed` 里临时文件的一条，这里的 T 是重建自己的，已尽力删除），
        以及只有重建（和不分步的发布）才会报的 `the temp file <T> disappeared before its rename; nothing was renamed`：重建自己的临时
        文件在改名之前不见了，说明有别的进程动了这个目录（第 1 步应已停掉所有 writer），查明之后再重建。按
        下面 ACL 一条的做法处理后再重建；在那之前不能进入 G2 人工出口（G2 的第 1 步就是这次重建，DR-R13-2）。
        重建之后仍是 `report_missing`，说明提交之后改过渲染相关的配置（显示名、模板），重建的字节与提交时不同（ADR 0012 §3 B2）：先把
        配置恢复成提交时的那份再重建；做不到时走下面的 **G2 人工出口**。

        **G2 人工出口**（ADR 0012 §3 B2；**只用于**上面重建后仍是 `report_missing` 的情形——目录问题不走 G2，见下面 `failed` 的
        停下清单，Develata J2），**按这个顺序**：
        1. 用上面的 `rebuild-report --publish-id <ID> --to-registered-path` 重建 P（同上，在服务的容器里运行：登记的相对路径按
           工作目录 `/app` 解析），不要用别的方式写 P。它原子写入，文件数据已 fsync；目录的 fsync 只在 Unix（包括容器内）上做——原生 Windows
           上持久性只覆盖文件的数据，不覆盖改名后的目录项（DR-R12-3）；
        2. 确认重建的报告就是这条记录的快照（`rebuild-report` 按记录的快照渲染，文章相同），写进 handoff；
        3. 在升级后的库上手工清掉这一条的标记，**必须恰好影响 1 行**。先用 `<ID>` 跑本清单开头的控制字符查询，再在数据库的交互式
           会话里输入（见本清单开头，先做身份核对，DR-R22-4；SQLite 这里不加 `-readonly`）；PostgreSQL 的会话里先执行 `SET standard_conforming_strings = on;`
           （DR-R18-3、DR-R19-1），再执行（这里仍要填 `<temp_path>`：UPDATE 已按 `id = <ID>` 限定，填错只会是 0 行，清不到别的记录，
           DR-R20-1）：
           `UPDATE publish_records SET local_pending_rename = NULL WHERE id = <ID> AND local_pending_rename = '<temp_path>';`（`<temp_path>`
           仍由操作员填：这条 UPDATE 按 `id = <ID>` 限定，填错只是 0 行，DR-R21-2）
           `<temp_path>` 取自最近一次保存的 maintenance 输出里这条记录的 `temp_path`（`summary.pending_renames_left[]`）。从左往右读
           这个 JSON 字符串：`\\` 是一个 `\`，`\"` 是一个 `"`；还有别的以 `\` 开头的转义（这一步不还原它们，例如 `\n`、`\t`、
           `\/`、`\u0009`）就**停下**交接，不清标记（DR-R19-1、DR-R20-2）。还原之后再把其中每个 `'` 写成 `''`。SQLite 在同一个 `sqlite3` 会话里接着
           `SELECT changes();`，应为 `1`；PostgreSQL 的 psql 应打印 `UPDATE 1`。0 行说明 id 或 `temp_path` 不对，或标记已经变了：不要
           换别的值重试，重新运行 `publish-maintenance` 看当前状态；
        4. 然后再运行 `publish-maintenance`；
      - `failed`：附错误（权限、磁盘等），排除之后再运行。其中几种要特别注意（DR-R11-3、DR-R13-1）：
        - 报告路径现在通向另一个目录（R11-1）：`not completed: invalid path: the report path <P> now resolves to the directory <当前>,
          not <暂存> where its report was staged (a link on the way was changed, or the working directory <cwd> is not the one it was
          staged from); nothing was renamed`。`<当前>` 与 `<暂存>` 都是**报告所在的父目录**（例如 `/app/output/AI/2026`），不是某个链接的
          目标。什么都没改名，标记保留。输出根是相对路径时，`publish-maintenance` 必须从 writer 当时的工作目录运行——上面的
          `docker compose … run` 用镜像的工作目录 `/app`，与 scheduler 相同；确认是这样运行的、仍报不一致，就**停下**（Develata J2）：
          不要改指任何链接（链接常被多份报告共用，改回去会遮住只在当前目标里的报告），不要重建（经当前路径重建可能写到另一个分类的
          同名报告、写到输出根之外，或把原来 0600 的报告建成 0644），也不要手工清标记。回滚在这里等人决定；先把下面的**停下清单**写进
          handoff；
        - 有一处目录解析不出：两种消息都含 `cannot be resolved`，按它说的是哪一处、以及括号里的操作系统错误处理（这两种都是 `failed`，
          **不是** `report_missing`，也没有 `rebuild-report` 提示；都不要重建，也不要手工清标记）：
          - `the directory <暂存> the report of <P> was staged in cannot be resolved (<错误>); …`：暂存目录解析不出——**停下**，同上一条，
            写停下清单；
          - `the directory <P 的目录> of the report path <P> cannot be resolved (<错误>; working directory <cwd>); …`：按 `<错误>`：
            - `No such file or directory (os error 2)`：P 的目录不存在（被删除，或路径上的链接悬空）。以 scheduler 的身份重建它，例如
              `docker compose -f docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/bin/mkdir rss-ai-news-scheduler -p -- <词:P_DIR>`（`<词:名>` 是本清单开头的取词查询按 `<ID>` 生成的那个词，原样粘贴，DR-R21-2），
              悬空的链接则修好它的目标，再运行 `publish-maintenance`；
            - 其它错误（`Permission denied`、`Too many levels of symbolic links`、I/O 错误等）：排除原因，再运行 `publish-maintenance`；

            重跑之后若报上面 R11-1 的目录不一致，或暂存目录解析不出，按上面**停下**；
        - P 的访问 ACL 不能保留（Linux，R13-1，Develata J1）：`detail` 为 `not completed: local IO failure: cannot keep the access ACL
          of <P>: <原因>; <P> keeps its ACL and is left as it is`。`<原因>` 是 `owner <P 的 uid> ≠ <T 的 uid>`、`group <P 的 gid> ≠
          <T 的 gid>` 之一，或两者以 `, ` 连接（R15-4 之后 P 是链接时不到这一步，见下面 P 是符号链接的一条）。ACL 只在 P 的属主与属组
          都和临时文件 T 的相同时才会被复制，否则换上新文件可能让别人读到原来读不到的报告。比较的是 T 的数字 uid 与 gid——拒绝消息里 `≠` 右边的值——**不是**固定的 10001:10001：在设了 setgid 的目录里，
          T 的 gid 是目录的 gid（DR-R14-2）。消息只列出不同的那一项。T 的两项从哪里取（DR-R15-1）：maintenance 的拒绝，T 是保存的
          JSON 里这条的 `temp_path`，在服务里用 `… --entrypoint /usr/bin/ls rss-ai-news-scheduler -ldn -- <词:T>`（`<词:名>` 是本清单开头的取词查询按 `<ID>` 生成的那个词，原样粘贴，DR-R21-2）看；`rebuild-report` 的拒绝（上面 `report_missing` 一条）涉及的是重建自己
          新建的 T——它已被尽力删除，也**不是** JSON 里的 `temp_path`（`report_missing` 时那个 T 已经不在）：只从拒绝消息取，列出的那
          一项取 `≠` 右边，没列出的那一项与 P 的相同。其它失败：`cannot read the access ACL of <P>: …`（ACL 的大小一直在变时以 `(os error 34)` 结尾）、
          `cannot copy the access ACL of <P>: <错误>; the temp file was made private again (mode 600)`、`cannot read the owner of <P>:
          …`、`cannot remove the access ACL the temp file <T> inherited (it replaces <P>, which has none): …`、`cannot set the mode
          <八进制> on the temp file <T>: …`。这几种都是：什么都没改名，P 和它的 ACL 不变，标记保留。T 的权限看最后做完的一步（见下面
          "不要手工 `mv`"一段，DR-R16-3）：`cannot set the mode …` 是最终 chmod 失败，T 的权限没有确认；复制失败的消息说 T 有没有
          再次收紧（`the temp file could not be made private again (<错误>): its permissions are not confirmed` 时没有）；其余几种都在
          设最终权限之前，T 是 0600。权限没有确认时，先在服务里查看 T 的权限（`… --entrypoint /usr/bin/ls rss-ai-news-scheduler -ldn -- <词:T>`），写进 handoff；
          T 的 ACL 看不了，要看就**停下**交接（DR-R22-4）。再在服务里查看 P 的数字属主与属组：`docker compose -f
          docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/bin/ls rss-ai-news-scheduler -ldn -- <词:P>`（`<词:名>` 是
          本清单开头的取词查询按 `<ID>` 生成的那个词，原样粘贴，DR-R21-2）。查看或去掉 P 的 ACL（`getfacl`、`setfacl -b`）**停下**交接：
          服务镜像里没有这两个工具，宿主上也没有可用的路径（DR-R22-4）。把看到的写进 handoff，然后**停下**交接，按下面的**停下清单**
          记下——怎么处置 P 要先看 P 的 ACL，服务镜像里没有查看 ACL 的工具，宿主上也没有可用的路径（DR-R22-7）。
          **不要**手工清标记，也不要走 G2 人工出口（DR-R13-2）；
        - P 的访问 ACL 在读取期间变了（Linux，R15-3）：`not completed: local IO failure: the access ACL of <P> changed while it was
          read; nothing was renamed`。ACL 读了两次，两次不同：有人正在改 P 的 ACL 或权限。ADR 0012 支持的模型（Develata L2、M1）里，
          发布进行时只有服务账号的进程写输出树；人工改动只在写者都停下时做，而且只做运行手册让做的那些（Develata P2）；也没有管理员与
          发布并发地改 P 的 ACL 或权限。什么都没改名，P 不变，标记保留，T 是 0600。确认没有人（管理员、别的工具）还在改 P 之后，再运行
          `publish-maintenance`；
        - P 是符号链接（R15-4，Develata L1）：`not completed: invalid path: the report path <P> is a symbolic link; replace or remove it
          by hand`。P 在这条记录暂存之后才变成了链接；发布从不替换最后一级的链接（替换会让链接目标所在目录的访问限制失效）。什么都没
          改名，P 和它的目标不变，标记保留，T 是 0600。**停下**交接（DR-R21-1）：替换或删除这个链接要在宿主上写出它的路径，手册不给
          这样的命令；按下面的**停下清单**记下。接手的人看清这个链接和它的目标之后**有意识地**手工替换或删除它——删除链接不动它的目标；
          不要改它的目标——把决定和理由写进 handoff，再运行 `publish-maintenance`：P 上没有链接之后，改名把这条记录的报告放到 P。这只管
          最后一级；路径上目录里的链接改指过时，按上面 R11-1 的一条停下；
        - 临时文件本身不对（Linux，R14-1、R15）。这几种都是：什么都没改名，P 不变，标记保留。收紧之前就停下的几种（T 不是普通文件、
          链接数不是 1、读或打开 T、读 T 的属主、加锁失败、内容核对不过、读不出或核对期间长度变了，R18-1、R19-1），**T 保持原样**——它的权限没有确认，可能是之前某次尝试留下的最终权限与
          ACL，别的 uid 可能读得到；收紧本身失败（`cannot make the temp file <T> private …`）时 T 的权限同样没有确认，而且可能已被改了
          一部分（见下面"不要手工 `mv`"一段，DR-R18-3）：
          - `not completed: local IO failure: the temp file <T> is <种类>, not a regular file; nothing was renamed`，`<种类>` 是 `a symbolic link`、`a directory`、`a FIFO`、`a socket`、`a device` 或 `a special file`：程序不会把
            临时文件写成这样，有别的东西换掉了它。**停下**：在同一服务里用 `docker compose -f docker-compose.scheduler.yml run --rm
            --no-deps -T --entrypoint /usr/bin/ls rss-ai-news-scheduler -ldn -- <词:T>`（`<词:名>` 是本清单开头的取词查询按 `<ID>` 生成的那个词，原样粘贴，DR-R21-2）查看它是什么、是链接时指向哪里（`-d` 只列 T 这一项
            本身：T 是目录时不列它的内容，读不了这个目录时也照样列出它，DR-R15-1）；不要删除或改动它，也不要动它指向的文件；不要手工清标记、不要重建。按下面的**停下清单**记下（这条消息只给出 T，清单里"消息里的目录"取 T 所在的目录，即 P 的目录），
            等人决定；
          - `not completed: local IO failure: the temp file <T> has <n> links, not 1 (another name of the same file exists); nothing was
            renamed`（R15-1）：T 还有别的名字（硬链接），那可能是另一份报告；程序不会这样建临时文件。**停下**，交给人：用同一服务里的
            `… --entrypoint /usr/bin/ls rss-ai-news-scheduler -ldn -- <词:T>` 记下它（第二列是链接数）；不要删除 T 或它的别的名字，不要改它们的权限，**不要**手工清标记，不要重建。
            按下面的**停下清单**记下（同上，清单里"消息里的目录"取 T 所在的目录，即 P 的目录），等人决定；
          - `not completed: local IO failure: the temp file <T> was removed after it was opened (it has no other name); nothing was renamed`（R17-2；链接数为 0，R17 之前这种情况也报 `has 0 links, not 1`）：没有别的名字可找
            ——这个进程打开 T 之后，另一个服务进程把 T 删掉了（例如同一路径更新的提交丢弃旧临时文件）。标记保留；不用停下：重跑并以新
            结果为准——重新运行 `publish-maintenance`，按这一次的结果处理（通常是"临时文件已不在"那一支；同一路径更新的提交也可能已经
            清掉了这个标记，DR-R18-3）；
          - `not completed: local IO failure: the temp file <T> does not hold the report its name records (blob <want>, found <got>); nothing was renamed`（R18-1）：从 T 读出的字节算出的 git blob id（`found`）不是它名字记下的那个
            （`want`），例如从备份恢复、复制时放进了别的字节；maintenance 若照常改名，会把别的报告放到 P、清掉标记。**停下**，交接：不要
            删除 T，不要清标记，不要重建；按下面的**停下清单**记下（清单里"消息里的目录"取 T 所在的目录，即 P 的目录），等人决定；
          - `not completed: local IO failure: the temp file <T> has no blob id in its name, so what it holds cannot be checked; nothing was renamed`（R18-1）：这个版本写出的、登记报告内容的临时文件名字里都有 blob id，这样的 T 不是它写的。同样
            **停下**交接，不删 T、不清标记；
          - `not completed: local IO failure: the temp file <T> changed size while it was checked (<len> bytes by its metadata, <read> read); nothing was renamed`（R19-1）：从 T 读出的字节数（`<read>`）与核对开始时它的元数据记下的长度
            （`<len>`）不同。在受支持的条件下不会出现（T 已加锁，条件 1）。核对在第一次改权限之前，T 的权限没有被这次改动。**停下**
            交接：不要删除 T，不要清标记，不要重建；按下面的**停下清单**记下（清单里"消息里的目录"取 T 所在的目录，即 P 的目录），
            等人决定；
          - `not completed: local IO failure: cannot read the temp file <T> to check what it holds: <错误>; nothing was renamed`（R18-1）：核对用的句柄打不开（Linux 以外，核对自己打开 T）、取不到 T 的长度
            （元数据），或读的时候出错（例如 `Input/output error (os error 5)`）；Linux 上读权限不足在第一次打开 T 时就报，是下一条的
            `cannot open the temp file <T>: …`（DR-R19-3、DR-R20-2）。按 `<错误>` 排除原因，再运行
            `publish-maintenance`；仍然报这一条就停下交接；
          - `cannot read the temp file <T>: …`（`lstat`）、`cannot open the temp file <T>: …`、`cannot read the owner of the temp file
            <T>: …`（`fstat`）、`cannot make the temp file <T> private (mode 600): <错误>; its permissions are not confirmed and nothing
            was renamed`：按括号里的操作系统错误排除原因（例如 T 的属主不是 scheduler 时 `Operation not permitted`），再运行
            `publish-maintenance`；排除之前先确认 T 当前的权限（同一服务里 `… -ldn -- <词:T>`；看 ACL 就停下交接，见上面一条），必要时把这一情况写进 handoff。
            T 以只读方式打开，所以挂载只读、T 不可改这类问题都在收紧时报出来，是 `cannot make the temp file <T> private (mode 600): …`
            （DR-R17-1）：
            - `Operation not permitted (os error 1)`：T 的属主不是服务的 uid，或 T 带着不可改一类的标志（例如 `chattr +i`）。用同一服务里的
              `… -ldn -- <词:T>` 看一眼写进 handoff，然后**停下**交接：不要清标志、不要改 T（DR-R22-7）；
            - `Read-only file system (os error 30)`：输出所在的挂载变成了只读。让**原来的**挂载恢复可写，再运行；不要换一个卷挂上去，
              那会遮住已经提交的报告；
          - `cannot lock the temp file <T>: <错误>; nothing was renamed`（R15-2），按 `<错误>`（Develata P1、S1；DR-R18-1、DR-R18-3）：
            - `Bad file descriptor (os error 9)`：输出目录在 NFS 上，而且锁由服务器管（NFS 的默认；在 NFSv4.2、`local_lock=none` 上
              实测）。T 以只读方式打开，服务器管的排他锁要求可写打开，所以失败。`local_lock=flock` / `all` 的挂载上锁只在本机生效、可能
              成功，同样不受支持（见 [docker-and-scheduler.md 的挂载约定](./docker-and-scheduler.md#挂载约定)）。标记保留，什么都没改名。
              **停下**，交接：把输出目录迁到本地文件系统由接手的人做，必须满足下面的迁移要求，手册不给迁移命令；
            - `No locks available (os error 37)`（`ENOLCK`）或 `Operation not supported (os error 95)`（`EOPNOTSUPP`）：标记保留。先查清
              输出目录实际在什么文件系统上——同一服务里 `stat -f /app/output`（`Type:` 一项），宿主上 `findmnt -T <宿主上的输出目录>`
              （具名卷看它在宿主上的挂载点）——以及锁资源：`ENOLCK` 在本地 Linux 上也可能是锁表耗尽（宿主上看 `/proc/locks` 的行数）。
              只有确认它不在受支持的本地文件系统上，才按下面的迁移要求停下、交接；在本地文件系统上时，排除锁资源的原因后再运行
              `publish-maintenance`；
            - 其它错误：按操作系统错误排除原因，再运行 `publish-maintenance`。

            迁移到本地文件系统（Develata S1）由接手的人做，下面每一条都要满足；任何一条做不到，就在切换之前**停下**：
            - 所有写者都已停下；
            - 从 NFS **服务器**那一侧的底层文件系统复制（ACL 在那里才是准的），绝不从 NFS 客户端的挂载复制：客户端读不到 POSIX ACL
              （`system.posix_acl_access` 得 `EOPNOTSUPP`），从那里复制会丢掉具名项、放宽属组；
            - 在接收的一侧以 root 运行，数字属主与属组原样保留；
            - 目标是一个新的、空的本地目录。**复制第一个文件之前**，先按下面"树外也比"一条查它（它就是将来挂到 `/app/output` 的
              那个目录）连同它的每一级祖先：更宽或确认不了就停下交接，不复制——复制进去的报告在切换之前就可能被别人读到（DR-R21-1）；
            - 迁移核对完成之前，源目录不做任何改动；
            - 切换之前，树里的**每一项**逐一比对（DR-R19-2）：输出根本身、每个目录、每个符号链接、每个普通文件（已提交的报告与隐藏的
              `.rss-ai-news.*.tmp` 都算）。两边的项按相对路径一一对上，多一项、少一项都算不一致；每一项比：类型；符号链接的目标
              （`readlink` 的原样字符串）；普通文件的字节（比较内容本身，不是大小加修改时间）；数字 uid 与 gid；完整的权限位（含
              setgid、sticky）；访问 ACL，目录再比默认 ACL。树里有别的类型（FIFO、socket、设备）就停下。服务的 uid 10001 必须能写每一个
              目录；
            - 树外也比（DR-R20-2；复制第一个文件之前查一次，切换之前再查一次，DR-R21-1）：宿主上目标的挂载点（换过去之后挂到
              `/app/output` 的那个目录）连同它的每一级祖先直到 `/`，按权限位与访问 ACL 算谁能一路进入（每一级都要有执行权限），这些
              uid 不能多于能一路进入源目录的 uid（源的挂载点连同它在服务器上的每一级祖先）；更宽或确认不了，就**停下**交接（复制之前
              查出的不复制；切换之前查出的不切换）——不要去收紧宿主上的祖先目录，别的东西可能共用它；
            - 确认不了任何一项等同（例如没有能在两侧读出 ACL 的工具），就在切换之前停下；
            - 再从服务的挂载视图核对已提交报告的登记路径（DR-R19-2）：`local_stored_at` 不为空、没有标记的每条记录，它的 `local_path`
              换到新树之后要打得开、字节与换之前相同。先跑本清单开头的**全库闸门**：`hits` 不是 `0` 就停下交接，不写 `paths.hex`、
              不算哈希（DR-R21-1）。再在数据库的交互式会话里把这些路径以十六进制（路径里的任何字符都不经过 shell）
              写进 compose 目录里的 `paths.hex`（用临时容器运行 psql 时照上面的例子挂上 compose 目录）。SQLite：`.output paths.hex`、
              `SELECT hex(local_path) FROM publish_records WHERE local_stored_at IS NOT NULL AND local_pending_rename IS NULL AND
              local_path IS NOT NULL ORDER BY id;`、`.output stdout`；PostgreSQL：`\pset tuples_only on`、`\pset format unaligned`、
              `\o paths.hex`、`SELECT encode(convert_to(local_path, 'UTF8'), 'hex') FROM publish_records WHERE local_stored_at IS NOT NULL
              AND local_pending_rename IS NULL AND local_path IS NOT NULL ORDER BY id;`、`\o`。没有这样的记录（`paths.hex` 为空）时跳过
              这一项。然后在 compose 目录里运行下面这段两次：第一次在挂载换过去之前（`v=before`）；第二次在把目标挂到同一个配置路径
              （容器里仍是 `/app/output`）之后、运行任何别的东西之前（`v=after`）：
              ```sh
              v=before   # 第二次写 v=after
              rc=0
              docker compose --progress quiet -f docker-compose.scheduler.yml run --rm --no-deps -T \
                --entrypoint /usr/bin/perl rss-ai-news-scheduler \
                -ne 'chomp; $n++; system("sha256sum", "--", pack("H*", $_)) == 0 or $bad++; END { exit($n ? ($bad ? 1 : 0) : 3) }' \
                <paths.hex >"sums-$v.txt" || rc=$?
              printf '%s\n' "$rc" >"sums-$v.exit"
              ```
              清单经标准输入交给服务（运行这段的 root shell 读 `paths.hex`，服务的 uid 不用能读这个文件），服务以自己的身份逐个打开
              登记路径、各算一次 SHA-256（DR-R20-2）。两个 `.exit` 都必须是 `0`，`cmp sums-before.txt sums-after.txt` 必须 exit 0；
              任何一条不满足，把挂载改回原来的，停下；
            - 都确认之后，按下面"从备份恢复、复制或迁移过输出目录之后"一段运行 `publish-maintenance`；
        - 没有 `local_path`（`local_path` 为 `null`，`detail` 为 `not completed: no local_path is recorded: where its report goes is
          unknown`），或 `local_stored_at` 为空、读不出（`… local_stored_at is missing or unreadable: when it committed is unknown`）
          的行（R11-4）：程序不会这样写，停下排查。后一种行 maintenance 不会去改名，只在最后的清单里列出（R12-2）。

      **停下清单**（DR-R13-1；每条停下的记录都写进 handoff）：
      - 这条记录：`SELECT id, category_key, report_date, state, local_path, local_pending_rename, local_stored_at FROM publish_records
        WHERE id = <ID>;`
      - P（`local_path`）、`temp_path`，以及消息里的两个目录（`<当前>` / `<P 的目录>` 与 `<暂存>`）；
      - T 本身（还在时）：同一服务里 `… --entrypoint /usr/bin/ls rss-ai-news-scheduler -ldn -- <词:T>`（DR-R15-1）（`<词:名>` 是本清单开头的取词查询按 `<ID>` 生成的那个词，原样粘贴，DR-R21-2）；
      - 两个目录各自的内容，在同一服务里看（与 maintenance 看到的一样）：`docker compose -f docker-compose.scheduler.yml run --rm
        --no-deps -T --entrypoint /usr/bin/ls rss-ai-news-scheduler -la -- <词:P_DIR>.` 与 `… -la -- <词:T_DIR>.`（粘贴的词后面紧接着写 `.`，
        shell 把它们连成 `<目录>/.`；P 的目录即消息里的 `<当前>` / `<P 的目录>` 所在，T 的目录即 `<暂存>`）。结尾的 `/.` 让 `ls` 列出目录里面的东西：最后一级是
        目录链接时列它的目标，是悬空链接时报错；不加时 `ls -la` 只列链接本身，悬空链接也照样 exit 0（DR-R14-1）。解析不出的目录记下
        `ls` 的报错；
      - P 所在目录下的其他记录：按 `local_path` 的前缀找，前缀由查询从这条记录（`<ID>`）的 `local_path` 去掉文件名得出（`dir` 列，
        带结尾的 `/`），不手输（DR-R20-1）；两方言通用，在数据库的交互式会话里输入（见本清单开头，先做身份核对，DR-R22-4）：
        ```sql
        SELECT s.id AS stopped, rtrim(s.local_path, replace(s.local_path, '/', '')) AS dir,
               o.id, o.category_key, o.report_date, o.state, o.local_path, o.local_pending_rename
        FROM publish_records s LEFT JOIN publish_records o
          ON o.id <> s.id AND rtrim(s.local_path, replace(s.local_path, '/', '')) <> ''
         AND substr(o.local_path, 1, length(rtrim(s.local_path, replace(s.local_path, '/', ''))))
             = rtrim(s.local_path, replace(s.local_path, '/', ''))
        WHERE s.id = <ID>
        ORDER BY o.id;
        ```
        一行都没有，或 `dir` 为空：记下这一点（这条记录没有可用的 `local_path`）。它只找到拼写相同的路径；经别的链接、别的拼写
        到达同一目录的记录不会出现，`ls -la` 里的文件要逐个对上；
      - 停下时那一次 maintenance 保存的输出与退出码：`maintenance-$n.json` 与 `maintenance-$n.exit`（`summary.pending_renames_left[]`
        里有 `temp_path` 与 `detail`）。不要为了取证再跑一次 maintenance：它会写库、改名，记下的就不是停下时的现场（DR-R15-1）。

      排除不了的 `report_missing` 或 `failed`：停下，不要继续回滚，不要绕过导出的拒绝。

      不要手工 `mv` 临时文件。留下的临时文件 T 的权限看**最后做完的一步**（Linux，R14-1、R15-5、R16；DR-R16-3）。T 先被核对、加锁、
      核对内容（R18-1），再收紧为 0600，之后才看 P、探测默认创建权限、设最终权限，最后改名：
      - 收紧之前就停下：T 保持它之前的权限（可能是之前某次尝试留下的最终权限与 ACL，权限没有确认）。包括 R11-1 的目录拒绝（报告路径
        通向另一个目录、目录解析不出——这时还没有打开 T），T 不是普通文件、链接数不是 1，读 T（`lstat`）、打开 T、`fstat` 失败，加锁
        失败，以及内容核对（加锁之后、收紧之前，R18-1、R19-1）不过、读不出或核对期间长度变了；
      - 收紧本身（第一次 `fchmod(0600)`）失败：T 的权限没有确认——例如 ext4 可能已经改了权限位，在 ACL 上才失败（DR-R17-3）；
      - 收紧做完、最终权限还没设：T 是 0600。包括 P 是符号链接、ACL 读取期间变了、J1 拒绝、读 ACL 或 P 的属主、权限失败、默认权限
        探测失败、移除继承来的 ACL 失败。手工改名得到的报告别的 uid 读不了，原来的权限也丢了（DR-R10-1）；
      - 最终 chmod 失败（`cannot set the mode <八进制> on the temp file <T>: …`）：T 的权限没有确认；
      - 复制 ACL（`fsetxattr`）失败：T 已尽力再收紧，消息说成没成（`the temp file was made private again (mode 600)`，或
        `… could not be made private again (<错误>): its permissions are not confirmed`）；
      - 最终权限已装上、改名失败：T 带着最终权限——替换 P 时是 P 的（权限位与 ACL，DR-R13-2），新报告时是默认创建权限，以及从目录
        默认 ACL 继承来的具名项（复用之前某次留下的 T 时，还有它原有的具名项）；
      - 已改名、目录 fsync 失败：T 的名字已经不在，P 已就位。

      从备份恢复、复制或迁移过输出目录之后（例如按上面的迁移要求从 NFS 迁过来），照常运行 `publish-maintenance`（Develata S2，
      DR-R18-2）。运行之前，先只读确认服务配置的就是升级后的那个库、它就在（DR-R19-3）：maintenance 按正常写入路径打开库，
      SQLite 的库文件不在时它新建一个空库，exit 0、清单为空，什么都没核对。SQLite：同一服务里 `docker compose -f
      docker-compose.scheduler.yml run --rm --no-deps -T --entrypoint /usr/bin/ls rss-ai-news-scheduler -ln -- /app/data/rss-ai-news.db`
      要列出一个非空的普通文件，而且本清单开头的身份核对（`<库>` 写 `data/rss-ai-news.db`）通过（DR-R21-1、DR-R22-4）；PostgreSQL：
      身份核对通过之后，在交互式会话里（`<URL>` 见本清单开头）`SELECT version, success FROM _sqlx_migrations ORDER BY version;` 要是 1–11、全为 `t`。不是这样就停下。然后跑本清单开头的
      全库闸门：`hits` 不是 `0` 就停下交接（DR-R21-1）。
      这一次 maintenance 实际要改名的每个临时文件 T，改名之前先核对内容（lease 内的、超过每次 500 条的、已被同一路径更新的提交
      取代的记录照原有规则处理：`within_lease`、`not_taken`，取代时丢弃旧 T、清掉它的标记，DR-R19-3）。T 的名字
      `.rss-ai-news.<40 位十六进制>.<…>.tmp` 里的 40 位十六进制是这份报告内容的 git blob id；从 T 读出的字节算出的 blob id 必须与它
      相同（R18-1），不同就拒绝这一条：它的 T 与 P 都不变（字节、权限、名字），不改名，它的标记保留。四种拒绝都在上面 `failed`
      里临时文件的一条：
      - `the temp file <T> does not hold the report its name records (blob <want>, found <got>); nothing was renamed`：T 的字节不是名字记下的那份报告（例如恢复、复制时放进了别的字节）。**停下**，交接；不要删除 T，不要清标记；
      - `the temp file <T> has no blob id in its name, so what it holds cannot be checked; nothing was renamed`：同样**停下**交接（这个版本写出的、登记报告内容的临时文件名字里都有 blob id），不删 T、不清标记；
      - `the temp file <T> changed size while it was checked (<len> bytes by its metadata, <read> read); nothing was renamed`：读到的字节数与核对开始时元数据记下的长度不同（R19-1；受支持的条件下不会出现）。**停下**，交接；不要删除 T，不要清标记；
      - `cannot read the temp file <T> to check what it holds: <错误>; nothing was renamed`：核对用的句柄打不开（Linux 以外）、取不到 T 的长度，或读的时候出错（例如 `Input/output error (os error 5)`）。按操作系统错误排除原因，再运行 `publish-maintenance`；仍然报这一条就停下交接。

   2. 再从升级后的库导出升级以来发布过的记录，以及仍结果未知的记录：记录 id、分类、日期、远端回执
      （`remote_target` / `commit_sha` / `remote_published_at`）、本地回执（`local_path` / `local_stored_at`）、未决写入的证据
      （`unverified_write_path` / `unverified_write_blob_shas` / `unverified_write_authorized_at`）和快照文章 id。在 compose
      目录里新建一个空目录（例如 `rollback-export/`），把 [rollback/](./rollback/) 的四个 SQL 脚本复制进去，在子 shell 里进入这个目录
      运行（只读；当前 shell 留在 compose 目录）：
      - SQLite：`(cd rollback-export && sqlite3 -readonly -bail ../data/rss-ai-news.db < rollback-export.sqlite.sql)`。
        库是 WAL 模式。writer 退出之后 `-wal` / `-shm` 可能仍在，也可能已被删掉（例如刚 exit 0 的 `publish-maintenance`）；这两个文件不在时，sqlite3
        即使用 `-readonly` 也要新建它们，所以运行者要能写 `data/`：照本清单在 Linux 宿主上以 root 或数据目录的属主运行。实测
        Debian 的 sqlite3 3.40 和 3.46 都能这样打开；不能写 `data/` 时报 `attempt to write a readonly database (8)`。macOS 自带的
        `/usr/bin/sqlite3`（Apple 构建）在这两个文件都不在时用 `-readonly` 打不开库，报 `unable to open database file (14)`。两种失败都
        exit 非零、不写输出，在同一台机器上重跑也一样失败：换到 Linux 宿主上运行，不要去掉 `-readonly` 或改用别的打开方式
      - PostgreSQL：`(cd rollback-export && psql '<升级后的库 URL>' -X -v ON_ERROR_STOP=1 -f rollback-export.pg.sql)`（只建临时
        视图；用临时容器时同样放进子 shell，`-v "$PWD:/work"` 挂的就是 `rollback-export/`）

      仍有任何记录带 `local_pending_rename`（不论状态）时导出拒绝，不写任何输出文件：SQLite 先逐条列出
      `pending local rename: record <ID> …`，再报 `CHECK constraint failed: run_publish_maintenance_until_it_exits_0`，exit 1；
      PostgreSQL 报 `rollback export refused: pending local renames remain …`，psql exit 3。这时回到上一步。`publish-maintenance`
      列出所有带 `local_pending_rename` 的行（不论 `local_path`、提交时刻，R11-4），所以它已经 exit 0、导出却仍然拒绝，说明两者看到的
      不一致（例如两步之间又有 writer 写过）：停下排查，不要继续回滚（DR-R11-3）。

   得到 `rollback-list.txt`（给人看：每条记录一行，`export_kind` 为 `published` 或 `unresolved`，末列是快照文章 id）和
   `rollback-data.sql`（第 7、8 步读它）。第 3 步保存的每一份 `maintenance-$n.json` / `.exit` 与这两个文件一起随 handoff 保存。恢复出的 v0.10.4 库没有
   0008–0011 加的列（`unverified_write_*` 等），这些信息此后只在导出清单里。"升级以来"从 `_sqlx_migrations` 里本次升级的第一条迁移
   （版本 ≥ 8）的 `installed_on` 往前留一天余量：SQLite 的 `installed_on` 是秒级的 `YYYY-MM-DD HH:MM:SS`（UTC），程序写的时间是
   RFC 3339（`…T…Z`），脚本两边都经 `datetime()` 规范化后再比较；PostgreSQL 的 `installed_on` 取数据库时钟，余量也覆盖它与程序
   主机时钟的偏差。余量多导出的、升级前就已发布的记录在第 7 步什么都不改
4. 把备份恢复到**新的空库或空目录**，校验后再切换；不要覆盖升级后的库，它留作对照：
   - PostgreSQL。`<恢复库 URL>` 由你写出（DR-R21-1）：与 `<升级后的库 URL>` 同一台服务器、同一用户与连接参数，库名
     `rss_ai_news_restored` 写在路径里；不要从服务的 URL 机械替换得出——查询串里的 `dbname=` 会盖过路径里的库名，`pg_restore` 就会
     连进升级后的库。第二行用将要传给 `pg_restore` 的同一个 URL 核对它连到的库：库名在服务器上比较，shell 只接受查询成功、输出
     恰好是 `t`（不在 shell 里比库名：`$(…)` 会删掉结尾的换行，名为 `rss_ai_news_restored` 加一个换行的另一个库也会通过，
     DR-R22-2；psql 自己的退出码也算：它非零退出就停下，DR-R23-2）。没有输出（exit 0）才继续；打印 `STOP`（exit 1）就**停下**，不运行 `pg_restore`（一条一条输入时也看得见；写成
     脚本时 `set -e` 在这一行停下）：
     ```sh
     createdb --maintenance-db='<升级后的库 URL>' -T template0 -E UTF8 rss_ai_news_restored
     ok=$(psql '<恢复库 URL>' -X -At -c "SELECT current_database() = 'rss_ai_news_restored'") && test "$ok" = t || { echo 'STOP: this URL does not reach rss_ai_news_restored; do not run pg_restore' >&2; false; }
     pg_restore --exit-on-error --single-transaction --dbname '<恢复库 URL>' rss-ai-news-pre-<version>.dump
     psql '<恢复库 URL>' -c "SELECT version, success FROM _sqlx_migrations ORDER BY version"   # 只有 1–7，全为 t
     psql '<恢复库 URL>' -c "SELECT to_regclass('ai_fresh_share_state')"                       # 空：0009 的表不在
     psql '<恢复库 URL>' -c "SELECT id, category_key, report_date, state FROM publish_records ORDER BY id DESC LIMIT 5"
     ```
     最后一条应是升级前的最后几条记录。**不要**用 `pg_restore --clean` 恢复进升级后的库：`--clean` 只删除备份里有的对象，0009 新建的
     `ai_fresh_share_state` 会留下，账本却退回 0007，下次升级在 0009 失败（PostgreSQL 16 实测：
     `relation "ai_fresh_share_state" already exists`）
   - SQLite：把**整个备份集**（库文件，以及备份时一并复制的 `-wal` / `-shm`）放进一个空目录，不要放到当前库的 `-wal` / `-shm`
     旁边（库文件配上不属于它的 WAL 可能损坏库，见 [SQLite: mispaired](https://www.sqlite.org/howtocorrupt.html#mispaired)）：
     ```sh
     mkdir data-restored
     chown --reference=data data-restored       # 与原数据目录同属主、同组（GNU coreutils）
     chmod --reference=data data-restored       # 同权限
     getfacl -p data | setfacl --set-file=- data-restored   # 仅当原目录用了 ACL（getfacl 列出 user: / group: 条目）
     cp -p backup-pre-<version>/rss-ai-news.db* data-restored/
     sqlite3 data-restored/rss-ai-news.db "PRAGMA integrity_check"                               # 必须是 ok
     sqlite3 data-restored/rss-ai-news.db "SELECT version, success FROM _sqlx_migrations ORDER BY version"   # 只有 1–7
     ```
     恢复目录必须继承原数据目录的属主、组、权限和 ACL（DR-R9-5）：`cp -p` 只保留文件的属性，root 以 umask 022 新建的目录归 root、
     权限 0755，scheduler（uid 10001）在里面建不了 `-wal` / `-shm`，需要而建不了时写探针失败（例如报 `attempt to write a readonly database`，或打不开库）。这种目录里旧版的
     `migrate check` 可能失败，也可能 exit 0（看打开时要不要新建 `-wal` / `-shm`），不能据它判断能否写入：能否写入由第 5 步的
     写事务确认
   - 再确认恢复出的库还能重新升级：复制一份，用**升级后**的镜像对副本跑 `migrate run`（应 exit 0），然后删掉副本，恢复出的库本身
     仍是 1–7。服务的 `DATABASE_URL` 非空时优先于 `--db-path`，所以对副本运行时把它显式设成副本（PostgreSQL）或空（SQLite）：
     不这样做，`migrate run` 打开的是服务的库，副本根本没被检查（DR-R21-1）。每一行都必须 exit 0；核对行打印 `STOP` 就停下。PostgreSQL
     （`<副本 URL>` 同样由你写出，库名 `rss_ai_news_reupgrade_check`，见上面 `<恢复库 URL>`；库名同样在服务器上比较，DR-R22-2）：
     ```sh
     createdb --maintenance-db='<升级后的库 URL>' -T rss_ai_news_restored rss_ai_news_reupgrade_check
     ok=$(psql '<副本 URL>' -X -At -c "SELECT current_database() = 'rss_ai_news_reupgrade_check'") && test "$ok" = t || { echo 'STOP: this URL does not reach rss_ai_news_reupgrade_check' >&2; false; }
     docker compose -f docker-compose.scheduler.yml run --rm --no-deps -e DATABASE_URL='<副本 URL>' \
       --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs migrate run
     v=$(psql '<副本 URL>' -X -At -c 'SELECT max(version) FROM _sqlx_migrations') && test "$v" = 11 || { echo 'STOP: the copy is not at 11' >&2; false; }
     v=$(psql '<恢复库 URL>' -X -At -c 'SELECT max(version) FROM _sqlx_migrations') && test "$v" = 7 || { echo 'STOP: the restored database is not at 7' >&2; false; }
     dropdb --maintenance-db='<升级后的库 URL>' rss_ai_news_reupgrade_check
     ```
     SQLite 的副本由下面第二行的 `cp -a` 复制（`-a` 保留目录的属主、权限和 ACL；root 的 `cp -R` 会得到 root 的 0755 目录，
     scheduler 写不进去），再以 scheduler 的身份运行（`-e DATABASE_URL=` 让 `--db-path` 生效）。复制之前先确认
     `data-reupgrade-check` 不存在：上一次中断留下它时，`cp -a` 会把这次的副本放进它里面的 `data-restored/`，下面检查的仍是上一份
     副本（DR-R22-2）。第一行打印 `STOP` 就**停下**：查明它是哪一次留下的，确实不再需要时有意识地删掉它，再从第一行重新开始：
     ```sh
     test ! -e data-reupgrade-check && test ! -L data-reupgrade-check || { echo 'STOP: data-reupgrade-check already exists (left by an earlier attempt)' >&2; false; }
     cp -a data-restored data-reupgrade-check
     docker compose -f docker-compose.scheduler.yml run --rm --no-deps -e DATABASE_URL= \
       -v "$PWD/data-reupgrade-check:/app/data-reupgrade-check" \
       --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs \
       --db-path /app/data-reupgrade-check/rss-ai-news.db migrate run
     v=$(sqlite3 -readonly data-reupgrade-check/rss-ai-news.db 'SELECT max(version) FROM _sqlx_migrations') && test "$v" = 11 || { echo 'STOP: the copy is not at 11' >&2; false; }
     v=$(sqlite3 -readonly data-restored/rss-ai-news.db 'SELECT max(version) FROM _sqlx_migrations') && test "$v" = 7 || { echo 'STOP: the restored database is not at 7' >&2; false; }
     rm -r data-reupgrade-check
     ```
5. 把 `.env` / compose 改回旧版本，`docker compose -f docker-compose.scheduler.yml config --images` 确认显示的是旧镜像。
   SQLite 在切换之前，用旧镜像以 scheduler 的 uid 10001、在同一个宿主文件系统上对恢复目录做一次写事务，必须 exit 0。它是一次
   普通的 `backfill --target extract`（DR-R10-4）：执行真实的窗口 UPDATE（把窗内 `failed` 条目重置为待抓取），写 `run_started` /
   `run_completed` 两条运行事件；按正常写入路径打开数据库，所以也按当前配置登记配置版本（配置与备份时不同就轮换出一个新版本）。
   **前提是这个未来窗口里没有条目**，UPDATE 影响 0 行；窗内若有 `failed` 条目，探针会把它们重置（DR-R11-4）。窗口与 v0.10.4 的
   UPDATE 完全一样：`created_at` 取前 19 个字符、`T` 换成空格之后落在 `[2099-01-01 00:00:00, 2099-01-02 00:00:00)`（v0.10.4
   `RESET_FAILED_IN_WINDOW_SQLITE_SQL`，`--date-to` 取次日零点、不含）。先在宿主上用第 4 步检查恢复库的同一种方式、用同一个窗口查
   一次（只读查询；数整个窗口，不论状态），结果必须是 `0`，不是 `0` 就停下排查，不要运行探针（DR-R12-2）：
   ```sh
   sqlite3 data-restored/rss-ai-news.db "SELECT COUNT(*) FROM feed_entries WHERE replace(substr(created_at, 1, 19), 'T', ' ') >= '2099-01-01 00:00:00' AND replace(substr(created_at, 1, 19), 'T', ' ') < '2099-01-02 00:00:00'"
   ```
   然后运行探针（`-e DATABASE_URL=` 让 `--db-path` 生效：服务的 `DATABASE_URL` 非空时优先于 `--db-path`，探针就会写到服务的库，
   DR-R21-1）：
   ```sh
   docker compose -f docker-compose.scheduler.yml run --rm --no-deps -e DATABASE_URL= -v "$PWD/data-restored:/app/data-restored" \
     --entrypoint /usr/local/bin/rss-ai-news rss-ai-news-scheduler --config-dir /app/configs \
     --db-path /app/data-restored/rss-ai-news.db backfill --target extract --date-from 2099-01-01 --date-to 2099-01-01
   ```
6. 切换：PostgreSQL 把 `DATABASE_URL` 改成第 4 步核对过的 `<恢复库 URL>`；SQLite 换掉 compose 挂载的整个 `./data`：
   先确认没有上一次回滚留下的 `data-upgraded`（打印 `STOP` 就**停下**交接）：
   `test ! -e data-upgraded && test ! -L data-upgraded || { echo 'STOP: data-upgraded already exists (left by an earlier rollback)' >&2; false; }`；再
   `mv data data-upgraded && mv data-restored data`，升级后的库文件连同它的 `-wal` / `-shm` 一起留在 `data-upgraded`。`data/` 里
   若还有别的文件，单独搬过去，或改 `[database].sqlite_path` 指向恢复出的目录。再用旧镜像跑 `migrate check`（应 exit 0）
7. **启动任何旧版 writer 之前**（第 5 步的写事务探针是唯一的例外：确认过窗口为空时它不重置条目，也不发布），在恢复出的库上运行
   标记脚本，同样在
   子 shell 里进入 `rollback-export/`（`rollback-data.sql` 在那里；`../data` 此时是第 6 步换上的恢复目录）：
   - SQLite：`(cd rollback-export && sqlite3 -bail ../data/rss-ai-news.db < rollback-mark.sqlite.sql)`
   - PostgreSQL：先 `ok=$(psql '<恢复库 URL>' -X -At -c "SELECT current_database() = 'rss_ai_news_restored'") && test "$ok" = t || { echo 'STOP: this URL does not reach rss_ai_news_restored' >&2; false; }`（没有输出、exit 0 才继续；打印 `STOP` 就停下；库名同样在服务器上比较，见第 4 步，DR-R21-1、DR-R22-2），再 `(cd rollback-export && psql '<恢复库 URL>' -X -v ON_ERROR_STOP=1 -f rollback-mark.pg.sql)`

   脚本在一个事务里：
   - 先把导出的文章**一次性**解析成恢复库里的文章 id：同一 id 且同一 `content_hash`，或同一 `canonical_link`（升级后被 reindex
     改了 `content_hash` 的文章、旧版重新抓到的文章都靠后者认出）。只按 id 不行：恢复后 id 会被重新分配，同一个 id 可能已是另一篇
     文章。这个集合里仍为 `persisted` / `ai_pending` / `ai_done` / `ready_for_publish` / `publish_skipped` 的改为 `published`；
     `published` / `retired` 不动。下一条关闭快照也用**同一个**集合（DR-R9-2）
   - 把导出的报告日期"关上"。每个导出的（分类，日期）关两个幂等键：导出记录自己的键，以及旧版普通 `publish` / `publish-all`
     会用的键——v0.10.4 的键是 `<分类>-<日期>-v<render 规则 id>`，普通发布取恢复库里**当前 active** 的 render 规则（v0.10.4
     `PublishFlow::build_idempotency_key`、`active_rule_or_register`），与导出记录用的 render 无关（例如旧版 `--force` 留下的记录
     用的是它自己的 pending 规则，DR-R9-1）。尚未完成的记录，只要幂等键是这两类之一，或它的快照含有导出的文章（例如升级后被
     `--absent` 释放、文章又进了别的日报的记录；旧版续发它会把文章再发一次），就改为 `failed`
     （`last_error_kind = rolled_back_published`）；快照是否含导出的文章按上一条解析出的 id 集合判断；库里没有的键，在其规则版本也在库里时补一条 `failed` 记录。旧版对这些日期再跑
     `publish --date` 报 `publish record is in conflicting state: failed`（exit 1），`publish-all` 记 `record_failed` 跳过该分类
     （这一天 exit 1），都不会重发或覆盖报告
   - 输出 `articles marked published` / `records closed` / `closing records added` 的计数，以及两类遗留：
     `article not in this database`（升级之后才首次抓到的文章，备份里没有）和 `report date not closed`——旧版仍可能为之发布的
     日期：它的 active 键没有终态记录，或恢复库里没有 active 的 render / selection_policy 规则、算不出旧版会用的键

   可以重复执行，第二遍的计数都是 0
8. 第 7 步列出 `article not in this database` 时：scheduler 仍停着，用旧镜像只跑 `ingest`（不要 `run` / `publish`），旧版会
   重新抓到这些文章；然后照第 7 步（同样的子 shell）再运行一遍标记脚本，它按 `canonical_link` 把它们标为已发布。

   **在旧版上恢复发布之前**（启动 scheduler，或恢复 crontab 里的 `run` / `publish` / `publish-all` 行），每一行
   `article not in this database` 都必须处理掉（DR-R9-3）：要么等源再次列出它，再跑一次 `ingest` 和第 7 步的脚本，直到这一行
   不再出现；要么在 handoff 里逐条写明接受风险（文章 id、链接、为什么接受）。标记只作用于库里已有的行：第二遍标记之后才首次
   抓到的文章，旧版会当作新文章选进日报，再发一次（证明里实测复现）。这是 Develata 签字接受的剩余风险（E1 / B10），见
   [ADR 0012 §3](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md#3-多报告重试幂等) 末尾残留清单的
   "回滚中旧版首次重新抓取的文章"一条。

   第 7 步列出 `report date not closed` 时：旧版不得为这些日期发布。不要手工 `publish --date <日期>`（也不要 `--force`）。旧版
   `publish` / `publish-all`（以及包含它的 `run`）不带 `--date` 时按 **UTC** 取当天日期（v0.10.4 `today_utc`），与
   `target_timezone` 无关：若其中有 UTC 的今天，等 UTC 这一天过去再启动 scheduler，或在那之前注释掉 crontab 里的推送行和 `run`
   行（只留 `ingest` / `ai-run`）
9. 第 8 步的两项都处理完以后，启动旧镜像（`docker compose ... up -d`），再恢复宿主 cron。`doctor --deep` 会对第 7、8 步标记的文章报 I5
   （`articles.published => successful publish record`）：它们的发布记录在导出清单里，不在这个库里。这是回滚的预期结果，不要
   "修复"
10. 写 handoff：回滚原因与时间、第 3 步保存的每一份 maintenance 输出与退出码（以及走 G2 人工出口的每条记录，和按第 3 步停下清单记下的
    每条记录，DR-R13-1）、`rollback-list.txt`、第 7、8 步的输出，以及逐条接受的
    `article not in this database` 与仍开放的日期

## 相关文档

- 设计：[../plan/11-error-and-recovery.md](../plan/11-error-and-recovery.md) 错误模型
- 设计：[../plan/07-observability.md](../plan/07-observability.md) 可观测性
- 子命令验收：[../acceptance-cases/commands/doctor.md](../acceptance-cases/commands/doctor.md)
- PG 切换：[./postgres-deployment.md](./postgres-deployment.md)
- 本地开发：[./local-dev.md](./local-dev.md)
