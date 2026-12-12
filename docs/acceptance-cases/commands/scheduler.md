# AC-C-08: scheduler 镜像与外挂调度

## 功能描述

`rss-ai-news` 二进制本身**不**内置定时器（详见 [../../plan/13-non-goals.md](../../plan/13-non-goals.md)）。
"scheduler" 是一个独立**镜像**：在 runtime 镜像基础上加 supercronic + entrypoint，
通过 cron 表达式周期触发底层 single-shot CLI。

两种调度形态（优先级从高到低）：
1. **外挂 crontab 文件**（`RSS_CRONTAB_FILE`，默认 `/app/crontab`）：多行表达式 + 完整命令
2. **单行 env 模式**（`RSS_CRON_SCHEDULE` + `RSS_CRON_COMMAND`）：简单场景

面向场景：1panel 风格容器面板部署、需要常驻 + cron 触发但又不想引入宿主 cron。

## 验收标准

### 命中条件（success path）

- scheduler 镜像 release 时与 runtime 镜像同 tag 同时构建发布
- entrypoint 在 `RSS_CRONTAB_FILE` 是非空普通文件时使用文件模式，跳过 env 模式；不存在或为空时走 env 模式
- 文件模式：把挂载的 crontab 完整交给 supercronic
- env 模式：拼一行 `<RSS_CRON_SCHEDULE> /usr/local/bin/rss-ai-news --config-dir /app/configs <RSS_CRON_COMMAND>`
  给 supercronic；supercronic 以 `/bin/sh -c` 执行命令部分，`RSS_CRON_COMMAND` 只经一次 shell 解析，
  带引号的含空格参数（如 `--output 'daily report.md'`）保持为一个 argv 元素
- cron job 的 stdout/stderr 经 supercronic 包装为它自己的日志行（0.2.49 默认 `-passthrough-logs=false`，写到 supercronic 的
  stderr），`docker logs` 可见；不是原样透传（R3-21）
- entrypoint 自身不 migrate；cron 触发的第一条写命令（`run` / `ingest` / `publish` 等，经 `open_write_storage`）会自动应用
  pending migrations。推荐在首次启动前与每次升级前用一次性 runtime 容器显式执行 `migrate run`
  （见 [../../plan/12-deployment.md](../../plan/12-deployment.md) §5）

### 失败条件（failure path）

- `RSS_CRONTAB_FILE` 文件不存在或为空 + env 也未设 → entrypoint 退出非 0
- `RSS_CRONTAB_FILE` 存在但不是普通文件（例如 bind-mount 的宿主文件不存在时 Docker 自动建出的目录），或是悬空符号链接
  （`-e` / `-f` 都为假，所以同时检查 `-L`，R3-16）→ entrypoint 报错退出 1，**不**静默降级到 env 模式（镜像自带默认
  `RSS_CRON_*`，降级会悄悄换成默认调度）；指向普通文件的符号链接照常使用
- `RSS_CRON_SCHEDULE` / `RSS_CRON_COMMAND` 含换行或回车 → entrypoint 退出 1（否则会拼出额外的 crontab 行）
- supercronic 启动失败 → 容器立即 Exit
- 触发的 `rss-ai-news <cmd>` 返回非 0 → cron job log 可见，supercronic 继续运行（不连锁退出）
- 触发命令缺 binary 路径 / 缺 `--config-dir` → cron 内对应行失败但不影响其它 cron 行

### 镜像层验收

- `docker/Dockerfile` 中 scheduler stage `FROM runtime`，无源代码重编译
- supercronic 静态二进制位于 `/usr/local/bin/supercronic`
- ENTRYPOINT 指向 `/usr/local/bin/scheduler-entrypoint.sh`
- CI release workflow 一次推送同 tag 的两套镜像到 GHCR

## 测试覆盖

scheduler 镜像与 entrypoint 的验收**没有**专门的 Rust 测试；验收通过以下方式保证：

| 验收项 | 验证方式 |
|---|---|
| 镜像构建可重复 | `.github/workflows/ci.yml` 的 `docker-build` job |
| 双镜像发布 | `.github/workflows/release.yml`（push tag 触发） |
| env 模式真实执行一个 job、含空格参数不被拆分 | `ci.yml` `docker-build` 的 `smoke scheduler runs a job` 步骤与 docker lane 的 `docker-scheduler-job-contract`：每 2 s 一次的 7 段表达式，命令 `validate-config 'spaced arg'`（clap 在读配置前即拒绝，无副作用），断言 75 s 期限内的 `docker logs` 轮询见到 `unexpected argument 'spaced arg'`（期限后读到的日志只作诊断，不判通过） |
| 目录型 / 悬空符号链接 crontab 拒绝、指向文件的符号链接可用、换行与回车拒绝、空文件降级、缺 env 失败、文件模式优先 | `docker/scheduler-entrypoint-test.sh`（static lane 的 `scheduler-entrypoint` 步骤；把 entrypoint 复制一份、supercronic 换成打印参数的 stub 后运行，不启动真实调度） |
| Compose 挂载 crontab，失败任务与成功任务共存 | `docker/scheduler-compose-test.sh` 供 CI 和 docker lane 共用；使用发布用 Compose 服务与本地镜像，覆盖错误的 env schedule，检查失败任务的参数错误、成功迁移写入宿主 bind mount，以及相同服务内的 `migrate check` |
| 触发命令 single-shot 语义 | 由 runtime 镜像的全套 Rust 测试间接覆盖（每次 cron 触发即一次完整 run） |

## 当前状态

`partial`

已知缺口：
- env 与挂载文件两种模式均有真实容器用例。生产 1Panel 的外部网络、凭据和具体文件权限仍需部署环境验证。
- crontab 表达式没有 CI lint；supercronic 自带 `-test <crontab>`（只解析不执行），运维可在部署前手动预检
  （见 [docker-and-scheduler.md](../../operations/docker-and-scheduler.md) §日志查看）。实际执行 job 的 CI smoke 保留

## 相关文档

- 设计：[../../plan/12-deployment.md](../../plan/12-deployment.md) §4 scheduler 入口
- 边界约束：[../../plan/13-non-goals.md](../../plan/13-non-goals.md) §不内置 cron
- 入口脚本：[`docker/scheduler-entrypoint.sh`](../../../docker/scheduler-entrypoint.sh)
- compose：[`docker/docker-compose.scheduler.yml`](../../../docker/docker-compose.scheduler.yml)
- 决策：`../../adr/0001-single-shot-cli-no-builtin-cron.md`
