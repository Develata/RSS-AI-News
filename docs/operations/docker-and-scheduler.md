# Docker 镜像与外挂调度

## 镜像形态

CI release workflow（push tag `v*` 触发）同时发布两套镜像：

| 镜像 | tag 示例 | 入口 | 用途 |
|---|---|---|---|
| runtime | `ghcr.io/develata/rss-ai-news:0.12.0` | `rss-ai-news` 二进制直跑 | 一次性命令（migrate / ingest / doctor 等） |
| scheduler | `ghcr.io/develata/rss-ai-news:0.12.0-scheduler` | `scheduler-entrypoint.sh` + supercronic | 常驻容器按 cron 触发 |

GHCR 只发布 `linux/amd64`。Dockerfile 里的 cargo-chef / supercronic 同时固定了 amd64 与 arm64 的 SHA-256，
arm64 主机可本地构建（`docker build -f docker/Dockerfile --target runtime .`），或用 `--platform linux/amd64` 仿真运行。

镜像 tag 规则（详见 [./ci-and-release.md](./ci-and-release.md) §镜像 tag 规则）：
- 稳定版 `vX.Y.Z` → `X.Y.Z`；两镜像都推送成功后，最高 stable tag 才晋升 `latest`，`X.Y` 线内最高才晋升 `X.Y`；
  scheduler 为各 tag 加 `-scheduler`
- 预发 tag 不推镜像（release verify gate 只接受 `X.Y.Z`）
- workflow 不维护 `X` major-only alias

## 一次性 compose（宿主 cron 接管）

文件：[`docker/docker-compose.yml`](../../docker/docker-compose.yml)。

```bash
# 首次部署
mkdir rss-ai-news && cd rss-ai-news
curl -O https://raw.githubusercontent.com/Develata/RSS-AI-News/main/docker/docker-compose.yml
cp .env.example .env  # 编辑 OPENAI_API_KEY / GITHUB_TOKEN / RSSHUB_BASE_URL 等

# 用一次性容器初始化 DB
docker compose run --rm rss-ai-news --config-dir /app/configs migrate run

# 验证
docker compose run --rm rss-ai-news --config-dir /app/configs doctor

# 后续靠宿主 cron / systemd timer 调度。cron 的每个任务只能写在一行：crontab(5) 不支持反斜杠续行，
# 跨行写的第二行会被当成另一条（无效的）任务。多条命令放进脚本，例如 /opt/rss-ai-news/ingest-and-ai.sh：
#   #!/bin/sh
#   set -e
#   cd /opt/rss-ai-news
#   docker compose run --rm rss-ai-news --config-dir /app/configs ingest
#   docker compose run --rm rss-ai-news --config-dir /app/configs ai-run
# 然后 crontab -e（多分类的推送用 publish-all）：
# 0 */3 * * *  /opt/rss-ai-news/ingest-and-ai.sh
# 30 21 * * *  cd /opt/rss-ai-news && docker compose run --rm rss-ai-news --config-dir /app/configs publish-all
```

## 常驻 scheduler compose（容器内置 cron）

文件：[`docker/docker-compose.scheduler.yml`](../../docker/docker-compose.scheduler.yml)。镜像版本由 `RSS_AI_NEWS_VERSION`
选择（`.env` 中设置；缺省为该文件随附的 release，当前 `0.12.0`）。

凭据：compose 的 `environment` 段优先于 `env_file`，所以它显式列出的变量以插值结果为准。GitHub 发布令牌写成
`GITHUB_TOKEN=${GH_PUBLISH_TOKEN:-${GITHUB_TOKEN:-}}`：`.env` 里只填 README / `.env.example` 所说的 `GITHUB_TOKEN`
即可；旧部署的别名 `GH_PUBLISH_TOKEN` 仍有效，两者都设时它优先；都不设时容器里为空串，远端模式预检报 exit 78。
插值时宿主 shell 的同名变量优先于 `.env`。可用 `docker compose -f docker-compose.scheduler.yml config` 查看解析后的
值（输出含明文凭据，勿贴到日志或工单）。

适合 1panel 风格容器面板部署。两种调度形态（优先级从高到低）：

### 形态 1：外挂 crontab 文件（推荐）

scheduler 容器入口由环境变量 `RSS_CRONTAB_FILE` 控制（默认 `/app/crontab`）。
**只要该路径是非空普通文件**，entrypoint 直接交给 supercronic 跑，**跳过**形态 2 的 env 模式。
若文件不存在或为空，则自动降级到形态 2。若该路径存在但不是普通文件——最常见的是 compose 挂载了一个宿主上
不存在的 `./crontab`，Docker 在容器里建出了同名目录——entrypoint 报错退出，而不是悄悄改用默认调度。

```bash
# 1. 准备 crontab 文件（supercronic 兼容格式）
cat > /opt/rss-ai-news/crontab <<'CRON'
0 */3 * * *  sh -c '/usr/local/bin/rss-ai-news --config-dir /app/configs ingest && /usr/local/bin/rss-ai-news --config-dir /app/configs ai-run'
30 21 * * *  /usr/local/bin/rss-ai-news --config-dir /app/configs publish-all
CRON

# 2. compose 文件挂载 /app/crontab
volumes:
  - ./crontab:/app/crontab:ro

# 3. 启动
docker compose -f docker-compose.scheduler.yml up -d
```

推送行用 `publish-all`（`run` 内部也走它），逐分类发布。裸 `publish` 是单分类命令：配置了多个分类而未给全局
`--category` 时以 exit 1 拒绝（尚未打开数据库、不写文件、不发 GitHub 请求），当天的报告就漏发了；
只想发一个分类时写 `--category <KEY> publish`。

可通过 `RSS_CRONTAB_FILE=/custom/path` env 覆盖默认路径。

### 形态 2：单行 env 模式

```env
# .env
RSS_CRON_SCHEDULE="0 */6 * * *"
RSS_CRON_COMMAND="run --max-batches 3"
```

entrypoint 拼一行 `<RSS_CRON_SCHEDULE> /usr/local/bin/rss-ai-news --config-dir /app/configs <RSS_CRON_COMMAND>`
给 supercronic（它用 `/bin/sh -c` 执行命令部分）。`RSS_CRON_COMMAND` 按 shell 命令行书写，含空格的参数照常加引号，
例如 `RSS_CRON_COMMAND="rebuild-report --publish-id 42 --output 'daily report.md'"`（`rebuild-report` 必须带记录选择器：
`--publish-id <ID>`，或 `--date YYYY-MM-DD`，多分类时再加全局 `--category`；`42` 换成实际的 `publish_records.id`）；
两个变量都不能含换行或回车。适合简单场景。

## 首次 migrate 与升级

**v0.11.0 升 v0.12.0 请按[新版清单](./upgrade-0.12.md)执行。** 旧版任务的输入无法确认时，迁移 0014 前的检查会阻止自动升级。先暂停自动替换、停写、验证备份并只读核对旧队列。下面的 `migrate run` 示例不能替代这项检查。

迁移行为（以代码为准，见 `crates/cli/src/context_factory.rs` 的 `open_write_storage`）：
- scheduler entrypoint 自身**不** migrate；
- 任何**写命令**（`ingest`、`ai-run`、`publish`、`publish-all`、`run`、`backfill`、`reindex`（非 dry-run）、`decision-run`）打开数据库时都会先
  应用 pending migrations 并轮换 active config 版本，所以 cron 触发的第一条写命令会自动完成首次迁移；
- 有待应用迁移、且存在 `pending` / `running` 的 reindex job 时，写命令与显式 `migrate run` 一样拒绝迁移：schema 不动，命令以 exit 1
  （`pending_migrations_blocked_by_running_reindex`）退出。此时这些 job 在新二进制上也续跑不了（`reindex --target` 走同一道门），
  出路只有两条：用新二进制 `reindex --abort <id>`（不受此限，且在有待应用迁移时既不迁移也不轮换 config），或在停掉写者**之前**用旧版
  二进制把 job 跑完（DR-S3）。没有待应用迁移时活动 reindex job 不影响写命令；
- 只读命令（`doctor`、`recent-entries`、`replay`、`rebuild-report`、`reindex --dry-run`）不 migrate；遇到 pending migration 时
  `doctor` 跳过 deep scan，其余报错退出。

PostgreSQL 的库必须是 UTF-8 编码（`SELECT pg_encoding_to_char(encoding) FROM pg_database WHERE datname = current_database();`
显示 `UTF8`）：迁移 0001 里有 EUC_JP 这类编码存不下的字符，在这样的库上第一次迁移就失败（PostgreSQL 16 实测：`character with
byte sequence 0xe8 0xaf 0x91 in encoding "UTF8" has no equivalent in encoding "EUC_JP"`，DR-R21-1）。

推荐做法：首次启动前与**每次升级镜像前**，用一次性 runtime 容器显式跑 `migrate run`（必要时再跑 `migrate check`），
让 schema 变更只在一处、带可见输出地发生，而不是混在某个 cron job 的日志里；`migrate run` 在仍有活动 reindex job 时
会拒绝执行（写命令遇到待应用迁移时同样拒绝，见上）。

```bash
# 与 scheduler 同一个 compose 服务：镜像版本（.env 的 RSS_AI_NEWS_VERSION，经 compose 插值）、挂载、网络与
# 环境变量都与常驻容器一致；只把 entrypoint 换成 CLI 本身。
docker compose -f docker-compose.scheduler.yml run --rm --no-deps \
  --entrypoint /usr/local/bin/rss-ai-news \
  rss-ai-news-scheduler --config-dir /app/configs migrate run
```

不用 compose 的 single-shot 部署才直接跑 runtime 镜像；此时镜像 tag 由宿主 shell 写死，`--env-file` 只把变量传进容器、
不参与镜像名展开，所以 tag 必须手动写成与 scheduler 相同的版本（R3-11）：

```bash
docker run --rm --env-file .env \
  -v "$(pwd)/configs:/app/configs:ro" \
  -v "$(pwd)/data:/app/data" \
  ghcr.io/develata/rss-ai-news:0.12.0 \
  --config-dir /app/configs migrate run
```

### 升级顺序：先停写者，单进程迁移（DR-S2）

以下步骤仅保留给历史版本。升级到 v0.12.0 请使用[新版清单](./upgrade-0.12.md)。

升到 v0.11.0 的起点只支持 v0.10.4；v0.10.0–v0.10.3 先按 v0.10.4 自己的发布说明升到 v0.10.4，回滚也只回到 v0.10.4
（[./troubleshooting.md](./troubleshooting.md) §升级 / 回滚清单，DR-R12-4）。

迁移只能由**一个**进程执行，且执行时不能有旧版进程在写库：

- SQLite 上 sqlx 0.9.1 的迁移锁是空操作（`sqlx-sqlite-0.9.1/src/migrate.rs` 的 `lock` / `unlock` 直接返回 `Ok(())`）；
  迁移器先一次读出已应用清单，再逐个迁移、各开一个事务（`sqlx-core-0.9.1/src/migrate/migrator.rs` 的 `run_direct`）。
  两个新版 SQLite 进程同时从旧 schema 打开库（例如刚启动的 scheduler 的 cron job 与一条手工 `run`）会读到同一份旧清单，
  后到者重做对方已提交的迁移：从 0007 升级时 0008 的 `ADD COLUMN` 报 `duplicate column name: stage_attempt_count`，
  该命令在 ingest 之前就失败退出。PostgreSQL 上 sqlx 迁移持 `pg_advisory_lock`，不会重做，但同样按下面的顺序做。
- 旧版进程在新迁移提交后打开库，会因不认识的版本失败。

步骤：

1. **核对镜像**。改好 `.env` 的 `RSS_AI_NEWS_VERSION`（或换上新版 compose 文件）后执行
   `docker compose -f docker-compose.scheduler.yml config --images`，输出应只有一行
   `ghcr.io/develata/rss-ai-news:<version>-scheduler`，`<version>` 为目标版本。较早版本随附的 compose 把 `image:` 写死
   （v0.10.4 随附的文件写的是 `0.7.0-scheduler`），不读 `RSS_AI_NEWS_VERSION`，只改 `.env` 无效；输出不对就先换成新版 compose。
   第 5 步的一次性 migrate 也经同一个 compose 服务解析镜像，所以核对放在 migrate 之前。
2. **核对实际挂载的 crontab**。外挂 crontab（`RSS_CRONTAB_FILE`，默认 `/app/crontab`）是非空普通文件时 entrypoint
   直接交给 supercronic，新镜像和新示例都改不了宿主上的这份文件。从 `docker compose -f docker-compose.scheduler.yml config`
   的 `volumes` 找到挂到 `/app/crontab` 的宿主文件（scheduler 还在运行时也可
   `docker exec rss-ai-news-scheduler sh -c 'cat "${RSS_CRONTAB_FILE:-/app/crontab}"'`），逐行核对推送行：配置了多个分类时
   必须是 `publish-all`；只发一个分类时写 `--category <KEY> publish`。裸 `publish` 在多分类配置下 exit 1，当天不会发出报告。
   `grep -nE '(^|[^[:alnum:]_-])publish([^[:alnum:]_-]|$)' <宿主 crontab>` 列出要核对的行：`publish-all` 不命中，`sh -c '… publish'`、
   `publish>>log`、`publish;` 都会命中；日志文件名之类同名片段也可能命中，逐行看即可。命中的推送行都必须带 `--category <KEY>`。每个任务只能写在一行（cron 不支持反斜杠续行）。
3. **先处理活动 reindex job**。有 `pending` / `running` 的 reindex job（查
   `SELECT id, target, state FROM reindex_jobs WHERE state IN ('pending', 'running')`）时，要么现在用**旧版**二进制把它跑完，
   要么接受中止：升级后有待应用迁移，新二进制不能续跑它，只能 `reindex --abort <id>`。
4. **停止并排空所有写者**。`docker compose -f docker-compose.scheduler.yml stop`（或 `down`），确认 scheduler 容器已退出、
   `docker ps` 里没有其它 `rss-ai-news` 容器仍在跑 job；同时停掉宿主 cron / systemd timer，以及任何手工 writer
   （手工 `run`、`backfill`、`reindex`、`decision-run` 等）。
5. **只跑一次显式迁移**：先按 [./troubleshooting.md](./troubleshooting.md) §升级 / 回滚清单 备份数据库（备份的是服务实际用的库：
   先做清单开头的身份核对：服务用 `database-identity` 报告它打开的库，与宿主上 `stat` 看到的 `<库>`（SQLite）或 psql 经服务拿到的 URL 看到的库（PostgreSQL）比对，不一致或报错就停下，`pg_dump` 用同一个 URL，DR-R21-1、DR-R22-4）并用 `migrate check`
   预检（回滚只能靠这份备份，CLI 没有 down 迁移）；再用上面的 compose 一次性 `migrate run`，之后 `migrate check` 应 exit 0。
   各步逐条执行，任一步失败即停。若仍报活动 reindex job，
   写者已停、新二进制又不能续跑它，只能用新二进制 `reindex --abort <id>` 中止后再 `migrate run`。
6. **从 v0.10.4 升级时，确认被隔离的旧发布记录**：按 [./troubleshooting.md](./troubleshooting.md) §升级 / 回滚清单第 8 步，
   用同一服务一次性运行（命令里的 `<P>` 写在单引号里，其中每个 `'` 写成 `'\''`，DR-R19-1），分两次调用：先 `rss-ai-news --config-dir /app/configs publish-audit` 只读列表（第 5 步 `migrate run`
   之后、`migrate check` exit 0 之后；迁移未完成时列表直接 exit 1，不会替你迁移），再逐条
   `--found <ID>` / `--absent <ID>`。确认只在所有写者停着时做（第 4 步），每条确认之前重新列一次、在新列表上判断；写者运行时取的
   列表只供观察（DR-R10-3；跨机器墙钟回拨的残留见第 8 步）。`--found` 要求该路径在固定的 HEAD 上是普通文件，有候选的记录还要求文件是候选或候选出现在
   该路径的历史中，且只确认记录的路径；已知落地提交 H 不在最近的历史里时用 `--found <ID> --commit <H>`；记录了路径却没有候选的行
   `--found` 一律被拒绝；legacy 记录的报告在另一仓库或分支时用 `--found <ID> --target='<owner/repo:branch>' --path='<P>' [--commit <SHA>]`（操作员自己给的证据，写在单引号里，DR-R21-2；`=` 连写，以 `-` 开头的路径也不会被当成选项，DR-R22-2）
   （`--target` 只用于 legacy 行，需 `--found` 与 `--path`）。`unknown` 证据项不是"不在"；"changed after its evidence was gathered"
   的拒绝要重新列出。限流等待中的 `publish` exit 1 不发送：之后对同一天再跑（同一个 active 键）才会发送那条记录，换了日期的运行
   不碰它，`--force` 记录连同一天的普通重跑也命中不了（DR-R10-4）。D 过去之后手工 `rss-ai-news --config-dir /app/configs publish --from-record <ID>`（分类与日期由程序从这条记录取，DR-R21-2；输出的
   `  Record:   from publish record <ID>: category "<键>", date "<日期>"` 一行只用来核对；它拒绝时——`publish record not found: id:<ID>`、
   `config: publish record <ID> has category "<转义后的键>", which the loaded configuration does not hold; nothing was published (stop and hand off)`、
   `config: invalid date "<转义后的值>"; expected YYYY-MM-DD`——什么都不发布，停下交接，DR-R21-4）之前，先用这条记录的
   id 跑第 8 步的同日查询：`o.id` 里除它本身外还有已发布或未决的记录（例如同一天 `--found` 确认的 `--force` 记录）就不要发布，停下交接、写进
   handoff（DR-R11-1）；停在中间状态、没有恢复标记的 `--force` 记录也停下交接，不照 ADR 0012 的已知限制自己核对（那一步要抄
   `local_path`，DR-R22-2）；`publish_local_file_missing` 按消息里的
   `rss-ai-news rebuild-report --publish-id <ID> --to-registered-path` 补救（只含记录 id，写回这条记录登记的路径，DR-R21-2；在服务的
   容器里运行：登记的相对路径按进程的工作目录解析，服务的容器以 `/app` 为工作目录；它说 `nothing was written (stop and hand off)`——
   没有登记路径，或路径含控制字符——或 `config: category "<键>" not found`（分类不在当前配置里，DR-R21-4）时停下交接；原子写入；Linux 上 P 有访问 ACL 时只在属主、属组都与新写的临时文件相同时保留它，否则拒绝、不替换，R13-1；比较的是临时文件的数字
   uid、gid，不是固定的 10001:10001，setgid 目录里它的 gid 是目录的，DR-R14-2；P 不是
   普通文件时它拒绝、什么都不写（`rebuild-report --to-registered-path <P>: it is a …, not a regular file; nothing was
   written and it was not opened …`），停下交接，DR-R11-3、DR-R12-3、DR-R21-3）；
   `publish_local_rename_pending` 说 `now resolves to the directory …`（路径上的链接在提交之后改指过），或暂存目录 `cannot be
   resolved` 时，停下：不要改指链接（链接常被同一分类同一年的多份日报共用，改回去会遮住只在当前目标里的报告），不要重建，不要手工
   清标记；按清单回滚第 3 步的停下清单记下，等人决定（DR-R13-1）；说明是临时文件 `is <种类>, not a regular file`，或 `has <n>
   links, not 1` 且 `<n>` 大于 1 时（Linux，R14-1、R15-1），或 `does not hold the report its name records` / `has no blob id in
   its name` / `changed size while it was checked` 时（R18-1、R19-1：内容与名字不符、名字里没有 blob id，或核对期间长度变了），同样停下，不要动临时文件、它的别的名字和它指向的文件，不清标记；
   说明是 `cannot read the temp file <T> to check what it holds` 时排除原因后重跑；说明是
   `the temp file <T> was removed after it was opened (it has no other name); nothing was renamed` 时（R17-2，链接数为 0）临时文件是在打开之后被另一个服务进程删掉的，没有别的名字：重跑并以新结果为准；说明是 `the report path <P> is a
   symbolic link; replace or remove it by hand` 时（R15-4），停下交接：手册不给替换或删除这个链接的命令，接手的人有意识地处理、
   写进 handoff 后再重跑（DR-R21-1）；发布时报告路径
   的最后一级就是符号链接，记录以 `invalid_path` 失败、什么都不提交：动这个链接之前，先按 troubleshooting 本地报告一节用被拒记录的
   id 跑一次占用查询（`local_path` 相同、`local_stored_at` 不为空的其他记录，不分分类、日期与状态；路径由查询从这条记录的
   `last_error` 取出，不手输；在数据库的交互式会话里输入，DR-R19-1、DR-R20-1），锚行不在、消息对不上或查到别的记录就停下交接，
   不动链接、不 `--force`（DR-R16-1）；只查到锚行也停下交接（替换链接的命令手册不给，DR-R21-1），链接处理好之后按第 8 步的
   同日守卫补发；说明是 `the access ACL
   of <P> changed while it was read` 时，等没人在改 P 时重跑；模板渲染出空段、`.`、`..` 的路径发送时报 `invalid_path`，记录转为 `failed`，
   改正模板后按第 8 步的同日守卫补发（细节见第 8 步）。
   自动核对从不释放文章，未确认的记录
   （failed-unknown，以及带标记、lease 已过期的 `stored_local`）会一直占住其文章，与之重叠的快照也停在发送前等待；
   `--absent` 让它们成为终态。优先处理文章仍在窗口内或与待发快照重叠的记录。对今天（或接近窗口下沿的昨天）的记录 `--absent` 后，
   以 `--absent` 那条记录的 id 作 `<ID>` 跑第 8 步的同日守卫：一行都没有就停下；只有锚行、`o.id` 为空，才立即
   `rss-ai-news --config-dir /app/configs publish --from-record <ID> --force` 补发（分类与日期由程序从这条记录取，DR-R21-2；拒绝消息同上，拒绝即停下交接，DR-R21-4；按此刻的
   `candidate_window_hours` 选稿）；
   有 `o.id` 不为空的行（别的已发布、已确认找到或仍未决的记录）时不要 `--force`（会覆盖当天已发布的报告），释放的文章留给之后的日报，并按第 8 步比较文章 id 集合（DR-R9-6；按文章 id
   关联，不按记录 id 的先后）。两种情况下，以及当天任何 `--found` 确认过的记录，第 7 步启动之前按第 8 步查这一天的 active 键记录：
   没有终态（`published_local` / `published_remote` / `failed`）记录时，这个分类的普通发布（scheduler、宿主 cron、手工 `publish` /
   `publish-all` / `run`）一直停到这一天在 `target_timezone` 里过去，否则普通发布会新建记录、覆盖确认过或补发的报告（DR-R10-2）。
   之后按第 8 步的查询决定是否跑 `backfill --target ai --repair-publish-skipped`（按分类）与
   `backfill --target extract --include-legacy-discovered`（它同时重置窗内 `failed` 条目，用 `--category` / `--date-from` 限定）。
7. **启动第 1 步核对过的镜像**：`docker compose -f docker-compose.scheduler.yml up -d`，再按需恢复宿主 cron。

宿主 cron + 一次性容器的部署同理：先停宿主 cron 并等正在跑的容器退出，跑一次 `migrate run`，再恢复 cron。

## 挂载约定

| 容器路径 | 用途 | 推荐挂载 |
|---|---|---|
| `/app/configs` | `app.toml` + `categories/*.toml` | `:ro` |
| `/app/data` | SQLite DB + artifacts 文件后端 | rw |
| `/app/output` | publish local target 输出 | rw |
| `/app/logs` | tracing 日轮转目标 | rw |
| `/app/crontab` | supercronic crontab（scheduler 才需要） | `:ro` |

`/app/output` 必须在**本地文件系统**上（Develata P1，取代 M3；DR-R17-1）：Linux 宿主上本地文件系统的 bind mount（标准 compose 的
`./output`），或本地具名卷。NFS 的任何配置（包括 `local_lock=flock` / `all`，锁看起来能用也不行），以及其它网络文件系统、FUSE
文件系统，都不受支持。同一个临时文件 T 的两次提交靠 `flock` 串行（只在 Linux 上，R15-2）。NFS 上锁由服务器管时（NFS 的默认；
在 NFSv4.2、`local_lock=none` 上实测），T 以只读方式打开，排他锁失败，发布在改名之前停下：`cannot lock the temp file <T>: Bad
file descriptor (os error 9); nothing was renamed`，标记保留——这是有意的 fail closed。`local_lock=flock` / `all` 的挂载上锁只在
本机生效、可能成功，同样不受支持（DR-R18-3）。处理（停下、交接，迁移由接手的人按 S1 的要求做，手册不给命令）见 troubleshooting
回滚第 3 步 `failed` 里临时文件的一条。

## 端口

| 端口 | 来源 | 是否需 publish |
|---|---|---|
| `9090`（示例） | CLI 根参数 `--metrics-bind 0.0.0.0:9090` | 默认关闭。从宿主机抓取时将宿主端口映射到该容器端口。 |

从仓库根目录启动一次抓取，在另一终端访问 `http://127.0.0.1:9090/metrics`。作业结束后监听关闭。

```sh
docker compose -f docker/docker-compose.yml run --rm -p 127.0.0.1:9090:9090 \
  rss-ai-news --config-dir /app/configs --metrics-bind 0.0.0.0:9090 ingest
```

使用 scheduler 时，在作业命令中传入同一 CLI 参数，并为 scheduler 服务配置相应的端口映射。

## 日志查看

supercronic 0.2.49 默认**不**原样透传（`-passthrough-logs` 默认 `false`，[v0.2.49 main.go](https://github.com/aptible/supercronic/blob/v0.2.49/main.go#L32-L51)）：job 的每行 stdout / stderr 被包装成 supercronic 自己的一条 logrus 日志（带 `channel=stdout|stderr` 与 `job.command` 等字段），默认写到 supercronic 的 stderr；`docker logs` 合并两流，所以照样可见，只是带包装（R3-21）。

crontab 语法可用 supercronic 自带的 `-test`（只解析、不执行 job）预先检查，例如 `docker run --rm --entrypoint /usr/local/bin/supercronic -v "$(pwd)/crontab:/app/crontab:ro" ghcr.io/develata/rss-ai-news:<tag>-scheduler -test /app/crontab`。


```bash
docker logs -f rss-ai-news-scheduler
```

## 镜像内 binary 位置

```text
/usr/local/bin/rss-ai-news           # runtime + scheduler 镜像都有
/usr/local/bin/supercronic           # 仅 scheduler 镜像
/usr/local/bin/scheduler-entrypoint.sh   # 仅 scheduler 镜像
```

## 相关文档

- 设计：[../plan/12-deployment.md](../plan/12-deployment.md)
- 边界约束（不内置 cron）：[../adr/0001-single-shot-cli-no-builtin-cron.md](../adr/0001-single-shot-cli-no-builtin-cron.md)
- scheduler 镜像验收：[../acceptance-cases/commands/scheduler.md](../acceptance-cases/commands/scheduler.md)
- PG 切换：[./postgres-deployment.md](./postgres-deployment.md)

## 构建与供应链（2026-09-10）

Dockerfile 使用真实源码、cargo build --release --locked 与 registry/git/target BuildKit cache mounts；
不再制造 stub、忽略 build 失败或删除 fingerprints。可执行文件复制到 mount 外再进入 runtime stage。
新增 crate 无需维护额外 COPY/stub 名单。docs-backup 不进入构建上下文。

同一 builder 的 cache mounts 可复用；GitHub Actions cache exporter 默认不保存 cache mount 内容，
新 runner 的冷构建仍可能重新编译依赖，不能声称与旧 dependency layer 命中性能相等。
参见 [Docker 官方说明](https://docs.docker.com/build/ci/github-actions/cache/)。不引入 cargo-chef 或 cache-dance。

Supercronic 固定 v0.2.49，amd64/arm64 SHA-256 来自官方 GitHub release asset.digest，并逐个下载核验。
entrypoint 不打印可能带密钥的完整 crontab/命令。本机 amd64 已测版本、合法/非法 cron 和 SIGTERM；
镜像 runtime/debug/scheduler 的既有 CI smoke 仍是容器验收入口，本地无 Docker 的结果不能替代它。
