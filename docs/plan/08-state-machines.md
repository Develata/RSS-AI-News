# 08 — 状态机集中说明

本章集中说明系统的 4 个核心状态机及其跨状态机不变量。这是"阶段驱动"模式的骨架体现。
每段管线在自己的章节里只描述能力实现，状态契约的真相源在本章。

## 1. 状态机总览

| 状态机 | Rust 类型 | 持久化表 | 关联管线段 |
|---|---|---|---|
| FeedEntry | `FeedEntryState` | `feed_entries.state` | [./01-feed.md](./01-feed.md) / [./02-extract.md](./02-extract.md) |
| Article | `ArticleState` | `articles.state` | [./02-extract.md](./02-extract.md) / [./03-ai.md](./03-ai.md) / [./04-publish.md](./04-publish.md) |
| AiResult | `AiResultState` | `article_ai_results.state` | [./03-ai.md](./03-ai.md) |
| Publish | `PublishState` | `publish_records.state` | [./04-publish.md](./04-publish.md) |

四者协同推进，但**没有任何一个状态机直接读改另一个状态机的状态字段**。跨状态机
推进只在事务边界发生（见 §6）。

辅助状态轮（不在 4 状态机内，但同等重要）：

- `DecisionResultState`（`decision_results.state`）：typed-decision 影子运行的 pending / running / succeeded / failed，
  定义在 `crates/storage/src/repo/decision_result.rs`（不进 domain，随功能整体移除），见
  [../adr/0011-decision-run-shadow-runner.md](../adr/0011-decision-run-shadow-runner.md) §2 与 [./18-typed-decision.md](./18-typed-decision.md) §8
- `ReindexJobState`：规则版本升级任务轮，见 [../adr/0004-active-rule-resolver-partial-unique.md](../adr/0004-active-rule-resolver-partial-unique.md)
- `RuleVersionStatus`：`rule_versions` 的 pending / active / superseded 三态。
  reindex 管理的 kind 单向推进（pending → active → superseded）；**仅
  `kind='config'` 额外开放 superseded → active 复活**（config 回滚 A→B→A 时
  rotate 复用原行并清 `retired_at`，见 [./16-config-versioning.md](./16-config-versioning.md) §4）

## 2. 通用约定

### 2.1 状态即真相

任何 worker 重启后必须只读数据库状态字段就能恢复行为。**禁止**用进程内缓存推断状态。
这是宪法 §3.4 单一真相源的直接推论。

### 2.2 transition 原子性

每次 transition 必须在**同一个事务**内完成"读 state → 校验前置 → 写 state + 副作用"。
不允许"读完 state、做点事、再写 state"这种拉长事务的写法。

实际落地用 `UPDATE ... WHERE state IN (允许的前置)` + 比较 affected rows，影响 0 行 = 并发被
抢走，本次操作放弃。

### 2.3 lease 模型

需要租约的状态：`fetching` / `extracting`（FeedEntry）、`running`（AiResult）、`running`（ReindexJob）、
`pending → snapshot_frozen` 中间态（Publish）。租约持有方信息：

- `lease_owner` — worker 标识
- `lease_expires_at` — 绝对过期时间
- `attempt_count` — 已尝试次数

reclaim 任务扫到过期租约，把状态回退到 `pending` 类前置态，清空 lease 字段，**不**重置
attempt_count（避免无限重试）。执行时机：**各 flow 启动期、首次 claim 前**（非常驻任务），
连同耗尽 sweep 一并执行，见 [./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md) §5。

### 2.4 retry budget

每个状态机的 retryable 失败次数有上限：

| 状态机 | 配置项 | 默认值（`configs/app.toml.example`） |
|---|---|---|
| FeedEntry | `retry.feed_entry_max_attempts` | 5 |
| AiResult | `retry.ai_max_attempts` | 3 |
| Publish | `retry.publish_max_attempts` | 5 |

ReindexJob 无 retry 预算：claim 不过滤 attempt_count，失败经 `mark_failed` 直转终态。

超限后 retryable 失败也会转为终态（FeedEntry/Publish → `failed`，AiResult →
`permanent_failed`）。执行点与兜底 sweep 见
[./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md)。
详细配置见 [./06-config.md](./06-config.md)。

### 2.5 错误分类

错误模型见 [./11-error-and-recovery.md](./11-error-and-recovery.md)。本章只关注 transition
触发，不重复定义错误类型。

## 3. FeedEntry 状态机

承载"发现 → 去重 → 抓取 → 提取 → 入库"。Rust 定义：
[`crates/domain/src/state.rs`](../../crates/domain/src/state.rs) `FeedEntryState`。

### 3.1 状态集合

| 状态 | 持久化值 | 终态 | 含义 |
|---|---|---|---|
| Discovered | `discovered` | 否 | 刚被 ingest 发现 |
| DedupSkipped | `dedup_skipped` | 软终态 | 三层去重命中 |
| PendingFetch | `pending_fetch` | 否 | 等待详情页抓取 |
| Fetching | `fetching` | 否 | worker 在抓 HTML |
| Extracting | `extracting` | 否 | HTML 已抓，正在提取正文 |
| Persisted | `persisted` | 成功终态 | 正文入库，Article 已生成 |
| FallbackPersisted | `fallback_persisted` | 软终态 | 提取失败但 summary fallback 入库 |
| Failed | `failed` | 失败终态 | 超 retry budget 或永久错误 |

### 3.2 软终态语义

`DedupSkipped` 与 `FallbackPersisted` 是"已达成阶段目标但不属于成功正路"的状态：
- **不参与 lease**：claim SQL 的 `WHERE state IN (...)` 白名单不包含软终态
- **状态不可回退**：禁止从软终态转回非终态
- **`backfill --target extract`** 默认只作用于 `Failed`，显式加 `--include-legacy-discovered` 可同事务恢复满足守卫的旧 `Discovered`。软终态行保留。

### 3.3 关键 transition

完整 transition 表在旧 design 文档中有详细列出（[../../docs-backup/design/state-machine.md](../../docs-backup/design/state-machine.md) §3.2）。
本章只列出**非显然**的 transition：

- **去重三层语义不同**：UID 与 link 层是 INSERT 前/时的判定，**不产生新行**；hash 层是
  `extracting → dedup_skipped`，**有真实状态转移**
- **lease 过期 reclaim**：`Fetching` / `Extracting` 经 reclaim 回 `PendingFetch`，attempt_count
  保留
- **失败分支**：retryable 错误回 `PendingFetch` 并写 `next_attempt_at` 冷却截止点（截止前
  不被 claim）；预算内最后一次尝试（`attempt_count == max_attempts`）失败或不可重试转
  `Failed`，写 `last_error*` 列

## 4. Article 状态机

承载文章在 AI / Publish 间的派生状态。Rust 定义：`ArticleState`。

### 4.1 状态集合

| 状态 | 持久化值 | 终态 | 含义 |
|---|---|---|---|
| Persisted | `persisted` | 否 | 正文入库，待 AI |
| AiPending | `ai_pending` | 否 | 已创建 AiResult pending 行 |
| AiDone | `ai_done` | 否 | 至少 1 行 AiResult succeeded，但未达发布门槛 |
| ReadyForPublish | `ready_for_publish` | 否 | 符合发布门槛（有分数的保留结果达门槛，DR-R8-3） |
| PublishSkipped | `publish_skipped` | 软终态 | AI 判定过滤、不符发布条件，或 `screening_outcomes` 的 enforce + skip。I10 核对依据。 |
| Published | `published` | 成功终态 | 被 PublishItem 引用且 PublishRecord 成功 |
| Retired | `retired` | 终态 | 软删除（首版预留，未启用） |

### 4.2 派生规则（critical）

**`articles.state` 永远是派生**：

- `articles` **没有** lease 字段
- 任何 `articles.state` 变更必须发生在 `article_ai_results` 或 `publish_records` 状态变化的**同一事务**内
- **`articles` 不承载阶段错误**：失败信息写在对应真相源行，`articles` 表本身无 `last_error*` 列

例外：
- **AI 关闭直通模式**（`config.ai.enabled = false` + `config.publish.include_unscored = true`）
  时，`publish::freeze` 在选稿事务内直接把 `Persisted → ReadyForPublish` 升格，不经过 AI 路径。
  详见 [./03-ai.md](./03-ai.md) §AI-off 直通 与 [./06-config.md](./06-config.md) ai/publish 真值表。
- 首次 Jev 强制拦截把 `persisted` 与筛选结论在同一事务推进至 `publish_skipped`，不生成 AI 行。显式 `--rescreened-only` 仅当原强制拦截和无 AI 行仍成立时随固定输入任务转到 `ai_pending`。[筛稿契约](./18-typed-decision.md#9-正式筛稿)
- **历史 `publish_skipped` 的一次性修复**（DR-S6b，`backfill --target ai --repair-publish-skipped`）：只改 `articles`，
  不改任何 `article_ai_results` 行。它不引入新状态来源，只按已提交的 AI 结果重新推导（§5.2 的联合规则），在单个事务内
  `PublishSkipped → ReadyForPublish / AiDone`。详见 [./03-ai.md](./03-ai.md) §8.1。

### 4.3 `include_unscored` 不是 AI failure fallback

明确语义边界：

- `ai.enabled = true` 时，`include_unscored=true` **不会**让 AI 失败的 article 自动直出
- AI 永久失败的 article 保持 `AiPending`，不进入 freeze 选稿
- 唯一恢复路径：`backfill --target ai`（新模型 / 修 prompt）重跑成功

## 5. AiResult 状态机

承载单次 AI 调用结果。Rust 定义：`AiResultState`。

### 5.1 状态集合

| 状态 | 持久化值 | 终态 | 含义 |
|---|---|---|---|
| Pending | `pending` | 否 | 已创建任务行，等 claim；retryable 失败回落到此 |
| Running | `running` | 否 | worker 已 claim 在调 AI |
| Succeeded | `succeeded` | 成功终态 | LLM 调用成功 + JSON 解析成功 |
| PermanentFailed | `permanent_failed` | 失败终态 | 重试耗尽或永久错误 |
| Filtered | `filtered` | 软终态 | AI 明确判定 `keep_decision=0` |

回填输入无法验证时，Running 退回 Pending，清空租约并退回这次尝试。`input_block_reason` 非空的 Pending 暂停领取和预算终结。启动复核通过后才恢复领取资格。原有结果和任务 ID 保留。详见[回填](./10-replay-and-backfill.md)。

### 5.2 多版本并存

一篇 article 可以有多行 `article_ai_results`（不同 `prompt_version` × `output_schema_version` ×
`model_id`）。`articles.state` 由所有 AiResult 行**联合决定**：

- 任一 Succeeded → 至少 `AiDone`，分数达门槛 → `ReadyForPublish`；没有分数的保留结果不算达门槛（门槛为 0 也一样），
  因为选稿只取有分数的保留结果（DR-R8-3）。是否达门槛看所有 Succeeded 保留结果中最高的非 NULL 分数：task_gen 对仍为
  `persisted` 的文章对账、`--repair-publish-skipped` 修复都这样取（DR-R9-8），只有 NULL 分数时为 `AiDone`
- 全部 Failed 且无 Succeeded → 保持 `AiPending`（等待新版本补跑）
- 全部 Filtered → `PublishSkipped`

各行完成时逐次推导：过滤结果在尚无 Succeeded 时就把文章置为 `PublishSkipped`（软终态）。之后完成的 Succeeded 保留结果
把它向上改为 `AiDone` / `ReadyForPublish`（DR-S6），所以最终状态与完成顺序无关。`ReadyForPublish` 不被迟到的低分结果降级，
`Published` / `Retired` 不被任何 AI 结果改变。转换守卫在写入时按已提交的行判断：`PublishSkipped` 只能从 `AiPending` 进入，
所以并发完成时，读到旧状态的过滤结果不会覆盖同时提交的保留结果（PostgreSQL 由 UPDATE 重新求值保证，SQLite 由写锁串行保证）。

### 5.3 retryable 不作为持久状态

retryable 失败**不**作为独立状态。语义上"暂时失败、稍后再试"由 worker 把 `Running` 直接
转回 `Pending`（保留 attempt_count）。

## 6. Publish 状态机

承载发布批次的"冻结 → 渲染 → 落盘 → 推送"。Rust 定义：`PublishState`。

### 6.1 状态集合

| 状态 | 持久化值 | 终态 | 含义 |
|---|---|---|---|
| Pending | `pending` | 否 | PublishRecord 已建，等待选稿冻结 |
| SnapshotFrozen | `snapshot_frozen` | 否 | PublishItem 已写入，内容冻结 |
| Rendered | `rendered` | 否 | Markdown 渲染完成（无持久副作用，可回放） |
| StoredLocal | `stored_local` | 否 | 已写本地 fs target |
| PublishedLocal | `published_local` | 成功终态（仅本地模式）| 本地模式下不推 GitHub 即结束 |
| PublishedRemote | `published_remote` | 成功终态 | GitHub 推送成功 |
| Failed | `failed` | 失败终态 | 中途任一步永久失败 |

**无候选不是失败**：freeze 选不到候选（`SnapshotEmpty`）时，记录释放回可再领取的 `pending`，
清 lease、退还本次 claim 计入的 `attempt_count` 与 `stage_attempt_count`，并记 `last_error_kind = 'snapshot_empty'`。
同一天后续运行在有新文章时仍能冻结发布；反复空跑不消耗重试预算。

**重试预算按阶段计**（ADR 0012）：每个阶段态（pending / snapshot_frozen / rendered / stored_local）
各自最多 `retry.publish_max_attempts` 次 claim（`stage_attempt_count`），阶段推进成功即清零；
某阶段耗尽才转 `failed`。`attempt_count` 为跨阶段累计值，仅供审计。

**failed-unknown（2026-11-24，R6；2026-11-25 R7 / R8，ADR 0012 §3）**：`failed` 且 `last_error_kind = remote_write_unverified` 的
记录——候选集合非空时的永久失败与预算耗尽，或 migration 0011 隔离的旧行（无记录路径）——报告是否已在远端未知。它在选稿、freeze
事务内的复查与发送前的归属检查中都持有快照的文章（R7 L4），直到被判定：有记录写入的行由该分类下一次 freeze 之前的 settle 只读
**查找**（HEAD 与该路径自首次授权以来的历史），找到即判定；没有找到的行与旧行只由运维 `publish-audit --found` / `--absent` 判定
（R8 D1：缺失只由运维判定）。找到 → `failed → published_remote`（写回执、晋升仍为 `ready_for_publish` 的文章；这是唯一一条离开
`failed` 的转移，守卫要求行仍是 failed-unknown）；运维确认缺失 → 保持 `failed`、kind 改为 `remote_write_absent`，文章释放。
带恢复标记、lease 已过期的 `stored_local`（R8 P4）同样由 settle 只读查找（找到 → `stored_local → published_remote`）与
`publish-audit` 处理；`--absent` 使其成为终态 `stored_local → failed`（`remote_write_absent`），从不重新发送。

**退还 claim 的释放**（不是一次发布尝试，两个计数都退、清 lease、保持阶段态，2026-11-22）：远端写入歧义且只读核对未完成
（`remote_write_unverified`，R3F-B2；远端已有报告、回执落库失败同此，R5-1）与所有限流（`github_rate_limit`，R3F-S12 / R4-4，期限在未来时同时写 `next_attempt_at`）；空快照（`snapshot_empty`）；
freeze 输掉归属竞争（`article_owned_by_active_snapshot` / `article_state_conflict`）；store_local / remote 写前发现存量
重复归属的败方（`article_owned_by_active_snapshot`，R1-P-B1）。按 ID freeze 的分类不符（`category_mismatch`）自 R3F-S15 起根本不领取记录，因此无需退还。

**限流等待**（R1-P-S12）：`next_attempt_at` 非空且未到时，任何阶段的 claim 都不领取该记录；远端限流的 release
写入它（≤ 1 h；限流一律用 `release_deferred_retry`、不计预算，R3F-S12 / R4-4），核对未完成的歧义写入在核对被限流时也写入它
（R3F-B2），其它 retryable release 与每次阶段推进清空它。见 ADR 0012 §3a。

### 6.2 不可变契约

`SnapshotFrozen` 之后，`publish_items.frozen_*` 列**只读不改**。即使源 article 后续被
`backfill ai` 改了 AI 结果，已冻结的 PublishItem 仍然引用旧值。这是
[../adr/0003-publish-snapshot-immutable.md](../adr/0003-publish-snapshot-immutable.md) 固化的边界。

### 6.3 重放语义

`Rendered → StoredLocal → PublishedRemote` 是可回放阶段：`rebuild-report` 子命令从
`SnapshotFrozen` 重新渲染并对比 byte-equal。详见 [./04-publish.md](./04-publish.md)。

## 7. 跨状态机不变量

任何 worker 在任何时刻看 4 个状态机的联合视图，以下必须成立：

1. `feed_entries.state = persisted` ⇒ 存在 `articles` 行且 `feed_entries.article_id` 指向它
2. `articles.state = ai_pending` ⇒ 存在 ≥1 行 `article_ai_results` (state ∈ {pending, running, succeeded, filtered, permanent_failed})
3. `articles.state = ai_done` ⇒ 存在 ≥1 行 `article_ai_results.state = succeeded`
4. `articles.state = ready_for_publish` ⇒ §3 不变量 + 分数达门槛 + keep_decision=1
5. `articles.state = published` ⇒ 存在 `publish_items.article_id = articles.id` 且对应
   `publish_records.state ∈ {published_local, published_remote}`
6. `publish_records.state = snapshot_frozen` ⇒ 存在 `publish_items` 行引用本 record

`doctor --deep` 会全表扫描验证这 6 条。详见 [./07-observability.md](./07-observability.md)。

## 8. 当前实现入口

| 内容 | 路径 |
|---|---|
| 4 个状态 enum 定义 | [`crates/domain/src/state.rs`](../../crates/domain/src/state.rs) |
| transition 实现（FeedEntry / Article / AiResult） | [`crates/runtime/src/flows/`](../../crates/runtime/src/flows/) |
| claim + lease SQL | [`crates/storage/src/repo/`](../../crates/storage/src/repo/) |
| state-machine 契约测试 | `#[cfg(test)]` 模块在 [`crates/domain/src/state.rs`](../../crates/domain/src/state.rs) + 集成测试在 [`crates/runtime/tests/`](../../crates/runtime/tests/) |
| doctor 深度扫描（不变量校验） | [`crates/cli/src/commands/doctor.rs`](../../crates/cli/src/commands/doctor.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。
