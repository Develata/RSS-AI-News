# 预取早到与并发日报漏收

- 日期 2026-12-16
- 作者 Codex
- 分支 `codex/pinned-ai-jev-stale-snapshots`
- 起点 `716c1cc567ed898d8b7064c206b1dfb154e2e5be`
- 文档提交前 HEAD `ca912afaad776f24b64bfcb48bdbcaf470b8660a`
- 状态 `validated`（本地专项）。未合并、打标签或上线。

## 工作摘要

原候选在两种库上都有两个时序问题。若预取早于进站，在线零预算强制筛稿可能把未判新稿永久跳过。若预取与日报重叠，观察模式下文章会在 AI 阶段恢复，但错过同日已冻结的日报。

## 影响范围

- 首判和分类冻结涉及 runtime、storage、cli，真相源为文章、判断、首次筛稿记录、AI 任务、发布记录和条目。
- [ADR 0013](../adr/0013-jev-first-llm-gate.md)、[筛稿](../plan/18-typed-decision.md#9-正式筛稿)、[发布](../plan/04-publish.md#21-候选选取)和[退出码](../plan/11-error-and-recovery.md#5-exit-code-速查)已同步。无新迁移，无生产配置变化。

## 关键变更

1. `85814cc` 让实际强制且配置零补判预算和 block 的在线路径等待未判或待重试的文章。首次判定、额度和任务一起保留到后续处理。离线回填按原不确定策略执行。
2. `ca912af` 在领取新快照租约前检查相同窗口内的筛稿及关联在线 AI 进度。按数据库判断，覆盖独立发布和证据变化导致的提交失败。受影响分类返回 `ScreeningPending`，退出 1。续传和已发布记录不重选。没有改变影子模式和 AI 关闭路径。

## 验证与验收

- `cargo test --test user_journeys screening:: -- --include-ignored --test-threads=1` 在 SQLite、一次性 PG16 上共 19 项通过。两个新增旅程各有旧代码失败、新代码通过的双库对照。按环回接收端实收请求同步，分别在 Jev 请求和 LLM 请求期间发起独立发布。
- `cargo fmt --all -- --check` 和 `cargo clippy --workspace --all-targets --jobs 1 -- -D warnings` 已通过。
- [J-73 至 J-76](../operations/user-journeys.md) 同时检查错误回执、重试额度、其他分类、原始记录 ID、条目、文件和重跑。按[矩阵](../operations/acceptance-matrix.md)对最终干净提交重新执行六通道，证据单独归档。

## 结果与风险

提交维护者审查。零补判预算必须有预取和及时重试，持续故障会推迟整个受影响分类。跨日重试应明确原报告日，来源时间窗仍会滚动。已跳过的稿件和已发出的报告不自动改写。启用前核查正预算故障下的漏收风险、实际成本和真实召回。升级前按原流程预检旧队列、停写、备份和验证可恢复性。

## 给下一位 Agent 的备注

从 `tests/user_journeys/screening_delivery.rs` 和 `crates/storage/src/repo/screening.rs` 看判定和冻结的交接。不要只检查暂缓计数或退出码。候选身份以最终验收的 `run.json` 和本地提交为准。
