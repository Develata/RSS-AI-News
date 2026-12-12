# 固定输入、Jev 筛稿与旧发布快照的本地候选

2026-12-13 · Codex · `codex/pinned-ai-jev-stale-snapshots` · 本地审查，未发布。基线为 `a8113e87848057f244c4bd408e30173b05add0b3`。以外部 `run.json` 的 `head` 和输入摘要识别实际受验版本。每次重跑使用新目录。

## 审查顺序

| 提交 | 代码和数据契约 |
| --- | --- |
| `bb5c32f` | 接续已有的抓取覆盖、可观测性和精确发布恢复。包含迁移 0012 与 0013，见 [ADR 0012](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md)。示例新增七天发现窗口，旧配置省略时继续保留历史稿。 |
| `d002b73` | AI、CLI、runtime 与 storage 固定[回填请求](../plan/10-replay-and-backfill.md#52---target-ai)，迁移 0014。普通与固定请求共用的客户端都禁用自动重定向，需配置最终端点。 |
| `a6841ba` | decision、config、CLI、runtime 与 storage 按来源筛稿和记账，迁移 0015。见 [ADR 0013](../adr/0013-jev-first-llm-gate.md)。 |
| `6ad6f20` | 配置、发布、维护与两种数据库共同约束[旧快照终结](../adr/0014-stale-snapshots.md)。ADR 0014 与编号相同的回填迁移是两个独立事项。 |
| `9380836`、`1f78d37` | 可复用性能脚本与[用户旅程](../operations/user-journeys.md)、回执验证器、Compose 测试。旧运行产物和机器路径留在本地快照。 |

## 复现和回执判读

在 Mac 上用独立构建目录、Docker Compose、可用的 IPv4 环回接口运行。模型由本机 HTTP 夹具应答。脚本清除继承的数据库地址，为迁移及深查创建独立的 PG16 容器，PG 旅程另起临时 PG16。无需宿主 PostgreSQL。详细命令和单项 JSON 见[验收矩阵](../operations/acceptance-matrix.md#一次性-postgresql-全量验收)。

```sh
evidence=$(mktemp -d)
export CARGO_TARGET_DIR="$evidence/build" CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=5
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_STRIP=none
export CARGO_PROFILE_DEV_BUILD_OVERRIDE_STRIP=none CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none
python3 -B tools/acceptance/full.py "$evidence/run" >"$evidence/full.log" 2>&1
python3 -B .ci/check_acceptance_receipt.py "$evidence/run/receipt.json" "$evidence/run/plan.json" static workspace sqlite postgres docker release
```

核对脚本和独立检查均退出 0，`run.json` 的 HEAD 与受验提交相同、输入前后一致、PG 已清理、六通道无跳过和未进入项。单个步骤通过无法替代完整回执。该流程包含本地发布重试、远端写入歧义的模拟端和镜像检查，不向真实 GitHub 仓库交付。

- 保留的首轮 152 步中 146 通过、5 失败、J-58 跳过。PG 存储检查曾在建连接时遇到 EOF，同一测试二进制重新运行 7 项通过，原因未证实。深查契约漏列 I10，已补齐 13 项。
- 镜像内脚本曾只有属主可读，非 root 调度失败，影响三步。现用显式 0755，Docker 单通道复验 18/18。
- 实际环回 307 曾重发正文。修复后地址漂移与登记失败均零收件，发送后回执写失败有一次收件并留下 `unknown`，活跃租约不重发，307 仅原端点收件。单任务永久失败可能随命令成功返回，须核对任务与逐模型尝试。上游是否执行或计费未知，租约回收后再次尝试存在重复成本。
- 已复现旧判断缺输入摘要或正文变化仍被采纳。修复后分别记 `missing_input` 和 `input_mismatch`。默认不确定策略仍可能拦截。批准的策略或模型漂移降为观察。缺批准绑定仅告警，显式 enforce 仍能拦截。并发配额以 SQLite 写事务或 PG 路由锁串行结算。
- SQLite 曾在预定重试前 1 微秒提前终结。修复后对照到期前、到期和重跑。批量测试覆盖 208 条，按分类上限与顺序依次终结 100、103、3、0 条。另测目标时区和 UTC 不同日。PG 还需验证跳过锁定行，解锁后再处理。两方言检查历史与渲染字节，CLI 检查重复运行仅交付一次。

## 同一批五篇合成文章

[可执行对照](../../tools/acceptance/probes/jev_screening.py)逐场景创建临时库，按服务器实收计次，以本地成功交付集合差统计潜在漏收。第五篇来源未配置，走 LLM。基线交付 2、3、4、5。成功的 Jev 夹具每次报告 17 个输入 token，错误应答未报告用量。

| 场景 | LLM 次数 | 少发 | Jev 次数 | Jev 输入 token | 相对基线漏收的文章 ID |
| --- | ---: | ---: | ---: | ---: | --- |
| 仅配置 decision | 5 | 0 | 0 | 0 | 无 |
| 先运行影子 decision-run | 5 | 0 | 5 | 85 | 无 |
| observe | 5 | 0 | 4 | 68 | 无 |
| enforce，默认 block | 2 | 3 | 4 | 68 | 2、3 |
| enforce，dispatch | 3 | 2 | 4 | 68 | 2 |
| 批准策略漂移 | 5 | 0 | 4 | 68 | 无 |
| 429 或 503，block（各一次实验） | 1 | 4 | 1 | 未知 | 2、3、4 |
| 503，dispatch | 5 | 0 | 1 | 未知 | 无 |
| 预取后缺摘要或正文变化，dispatch | 5 | 0 | 5 | 85 | 无 |

以上数据只验证调用、故障和漏收机制。没有真实供应商成本、历史生产召回或上线结论。保留默认关闭。试用时按来源配置 [Jev 路由](../plan/18-typed-decision.md#9-正式筛稿)，先 observe，按[只读查询](../../tools/acceptance/probes/jev-observe.sql)累计至少七个完整日。门限组至少 100 篇拟跳过，核对其中主模型保留率不高于 3% 且实际交付零漏收。额度组每日 Top 10、Top 30 覆盖目标分别为 95%、85%。补齐未知结果和实际用量，再由维护者决定策略。

## 升级与回退

1. 停止写入并备份数据库、配置与报告，检查旧待执行任务。按[存储计划](../plan/05-storage.md)迁移后核对版本及深查。0014 将存量标为 legacy。处理时只有可识别的内置普通任务沿用现场配置，其余缺证据任务暂停且不增加尝试次数。恢复应核对原定义或显式新建实验，不能用新模板推断旧证据。
2. 0015 留下任何筛稿结论（含观察）就会拒绝直接降级。关闭功能只停止新筛稿。需要恢复被拦稿件时，经审核限定分类和日期，使用 `backfill --target ai --rescreened-only`。永久降级需要保全、迁移已有结论及处理依赖该依据的跳过状态，或恢复经验证的整套备份。
3. 回退到 0014 之前，先处理 0015。pending/running 的固定输入任务和这两种状态的暂停行会拒绝降级。允许降级仍会丢失定义、输入和尝试证据，保留业务结果与成功模型名。再次升级无法重建丢失证据。
4. 旧快照默认关闭。需先确认无需精确续跑，再按目标时区显式设置正整数 `publish.stale_snapshot_hours`。仅普通定时路径及维护命令适用，排除活跃租约、未来重试、已落盘和远端疑点。关闭开关不恢复已终结记录。
