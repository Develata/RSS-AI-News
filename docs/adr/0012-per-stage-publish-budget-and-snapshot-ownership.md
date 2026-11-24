# ADR 0012: 发布按阶段计重试预算 + 文章的快照归属

- 日期：2026-11-21
- 状态：`accepted`（2026-11-21）
- 决策者：Develata（2026-11-21 按宪法 §7.1 批准本组设计：按阶段预算经 migration 0008、跨快照文章排他、
  多报告重试幂等、默认报告日期按目标时区；2026-11-24 按宪法 §7.1 批准 §3 的 R6 设计：候选集合、migration 0011、确认缺失即释放
  文章、无记录路径的旧行按报告路径是否存在判定，以及新的 kind `local_path_conflict` / `remote_candidates_full` /
  `remote_write_absent`）
- 来源：RSS-AI-News 审计报告 2026-11-21（main `f420d95`），§2 P1 第 5、6、7 项与 §2 表格"多报告重试会重复建 commit"；
  Codex 盲审与对抗核查均判 BLOCKER / SHOULD_FIX，复核后机制全部成立

## Context

发布是阶段驱动状态机（ADR 0002）：`pending → snapshot_frozen → rendered → stored_local → published_*`，
每个阶段各自 claim、各自释放 lease。审计确认了两类跨记录不变量缺失：

1. **重试预算四阶段共用。** 每次 claim `attempt_count + 1` 并过滤 `attempt_count < publish_max_attempts`，成功不清零。
   一份无故障的远端发布本身就要 4 次 claim，因此 `publish_max_attempts ≤ 3`（校验只要求 `> 0`）时远端阶段永远领不到；
   默认 5 时整条链只容忍 1 次失败，而且这 1 次额度被最先失败的阶段用掉。
2. **同一文章可进入两份活动快照。** 选稿只看 `articles.state = 'ready_for_publish'` 和时间窗；文章要到发布终态才升
   `published`。前一份记录卡在 freeze 之后时，下一份 freeze 会再选中同一批文章；两份都可能写出文件或推到 GitHub，
   之后后一份的数据库事务才因文章状态冲突回滚。AI-off 模式下还有 S9：先前快照失败后遗留的 `ready_for_publish`
   文章要求从 `persisted` 晋升，0 行即整批回滚，且 freeze 不释放 lease，每轮重复。
3. **多报告 GitHub 发布重试不幂等。** ref 更新成功但响应丢失时，重试以新 HEAD 为父再建一次提交。

约束：正确性优先于性能（宪法 §2.4）；双方言（ADR 0005）；迁移不可变、需 up + down；不引入新的常驻组件。

## Decision

### 1. 按阶段计预算（migration 0008）

- `publish_records` 增加 `stage_attempt_count`（`NOT NULL DEFAULT 0`）。
- 每次 claim 同时 `attempt_count + 1`、`stage_attempt_count + 1`；claim 过滤、retryable release 折叠
  （`stage_attempt_count >= max` → `failed`）与耗尽 sweep 一律用 `stage_attempt_count` 对比 `retry.publish_max_attempts`。
- 每次阶段推进成功（freeze 写快照、render / store_local / remote 的 advance，含终态 advance）把 `stage_attempt_count` 清零。
- `attempt_count` 保持累计语义（plan/11 §4.1），只作审计。
- 空快照（`SnapshotEmpty`）与 freeze 冲突释放（见 2）两个计数都退还。
- **存量行**：0008 之前的行 `stage_attempt_count = 0`，即当前阶段重新获得完整预算；终态行不受影响（`failed`
  不会因迁移复活）。这是有意的保守选择：旧的累计值无法拆分到阶段，给满预算最多多重试几次，不会把可恢复的行误判为耗尽。
- `publish_max_attempts = N` 的含义变为"每阶段最多 N 次尝试"。

### 2. 文章的快照归属

- **活动快照**：`publish_items` 中出现该文章、且所属 `publish_records.state <> 'failed'` 的记录。
  一篇文章同一时刻至多属于一份活动快照；记录转 `failed` 即释放归属。
- 三条选稿 SQL（AI 路径共用一条；AI-off 的 SQLite / PG 各一条）排除已被活动快照持有的文章。
  0008 同时增加 `idx_publish_items_article` 支撑这一查询。
- freeze 事务内复查（选稿在事务外）：
  1. 首条语句是带 owner/state 守卫的 record 推进（SQLite 由此持有写锁，串行化并发 freeze，避免读后升级写的 busy 失败）；
  2. PostgreSQL 按 id 顺序 `SELECT … FOR UPDATE` 锁住快照内文章——READ COMMITTED 下仅靠 `NOT EXISTS` 复查无法串行化，
     两个 freeze 都会通过检查；加锁后后到者等待，再看见先到者已提交的 items；固定顺序避免死锁。
     该推理依赖 READ COMMITTED（每条语句新快照），因此 freeze 事务的第一条语句显式
     `SET TRANSACTION ISOLATION LEVEL READ COMMITTED`（R1-P-S4）：数据库或角色默认若是 REPEATABLE READ，复查会沿用等锁前的
     快照，两个 freeze 都能提交（PostgreSQL 16 实测）；
  3. 被其它活动快照持有 → 回滚，`ArticleOwnershipConflict`；
  4. AI-off 文章按事务内读到的状态区分：`persisted` 晋升；已是 `ready_for_publish`（未被持有的遗留）保持原状冻结；
     其它状态 → 回滚，`ArticleStateConflict`；
  5. 写 publish_items，提交。
- 冲突时 runtime 立即释放 lease（`release_freeze_conflict`：记录回 `pending`、退还本次 claim、写 `last_error_kind`），
  不发生外部写入；下一次运行重新选稿时自然排除该文章。输掉竞争不是一次发布尝试，因此不消耗阶段预算——
  否则 `publish_max_attempts = 1` 时一次竞争就会让记录 `failed`。
- **存量重复归属的写前拦截（2026-11-22，R1-P-B1）**：0008 之前的库里可能已有两份未失败快照持有同一文章（迁移只建索引，
  不改数据；之后的 freeze 都会事务内复查，不会再产生新的重复）。因此 store_local 与 remote（单条与批量）在 claim 之后、
  任何外部写入（本地文件 / GitHub）之前，查询本记录快照中是否有文章同时属于另一份**胜出**的未失败记录：
  已 `published_*` 的记录无论 id 大小都胜出（其文章已是 `published`），其余情况 id 较小者胜出。
  这是**同一个排序**（先已发布、再按 id 升序，2026-11-22 R3F-P-B1）：它既决定本记录是否落败（有排在自己之前的持有者），
  也决定报告的胜方（排第一的持有者），因此三方及以上共享时所有败方报告的是同一个胜方（例如 9101、9102 与已发布的 9103
  共享文章时，9101 与 9102 都报 9103）。
  败方不写任何外部产物：立即释放 lease、两个计数都退还、**保持当前阶段态**、`last_error_kind =
  article_owned_by_active_snapshot`、`last_error` 列出文章与胜方记录 id，阶段结果为 `ArticleConflict`（exit 1）；
  批量发布中只剔除败方，其余照常提交。胜方转 `failed` 后归属释放，败方下次运行即可继续；胜方已发布时败方无法完成，
  由运维把败方置为 `failed`（冻结快照保留）。

### 3. 多报告重试幂等

建 tree / commit 之前，按刚取到的 HEAD commit sha 查询批内每个路径的 blob sha，与本地按 git 规则计算的 blob sha
（SHA-1 over `blob <len>\0` + 内容）比对。**全部**一致才认定上一次尝试已落地，直接以该 HEAD commit 记回执（每份报告一条，
按输入顺序）；任一缺失 / 不一致照常提交；查询出错按原分类失败，绝不当作"已发布"。保留 422 non-fast-forward 重试。

**同一次尝试内的歧义写入核对（2026-11-22，R1-P-B2；2026-11-24 R2 / R6 修订）**：写请求（批量的 `PATCH ref`、单报告的
`PUT contents`）已发出、但结果未知——传输失败、2xx 响应体读取中断（分类为 503）或 5xx 应答——时，释放前先做只读核对：`GET ref`
取分支 HEAD commit，再按该 commit 查每个路径的 blob（`find_published`，与上文同一比对）。全部一致 → 以 HEAD commit 记成功回执；
不一致 → 原写入错误不变，按原分类释放。4xx（含 409、422、429）表示写入被拒，不核对。**已收到 4xx / 429 状态、只是响应体读取中断**时
按真实状态分类（R6：诊断写 `response body unreadable`，与超大响应体的分支同一做法），不再合成 503：409 / 422 仍是明确拒绝，
429 仍是限流。runtime 层的远端 deadline（lease 的 80%）切断调用时，**只有本次写入已获发送授权（下文 `sent`）才核对**（R2）：
授权之前被切断的调用什么也没发出，结果就是 `RemoteTimeout`，按未发出释放。核对自己的时限为 deadline 之后再加 lease 的 10%
（其余 10% 留给数据库收尾），lease 已失时由带 owner 守卫的推进拒绝。
**核对未完成（2026-11-22，R3F-B2）**：核对本身出错（传输失败、5xx、限流）或用完时限时，既不能认定已落地也不能认定未落地，
结果为 `RemoteWriteUnverified`（`error_kind = remote_write_unverified`，可重试）。runtime 以 `release_deferred_retry` 释放：
**保持 `stored_local`**、清 lease、两个计数都退还（与空快照 / 归属冲突同一做法）、写 `last_error*`、候选集合不变（下文 R6）；
核对遇到限流时把该限流的期限（同样钳制 1 h）写入 `next_attempt_at`，否则置 NULL。因此即使是本阶段最后一次预算，记录也不会
转 `failed`、不会释放文章归属。
发布客户端不做透明重试（R3F-B1），写请求只发一次，首次的歧义结果必然进入本核对。
**下一次 claim 先恢复（2026-11-22，R4-1；2026-11-24 R6 推广到候选集合）**：claim 的投影带回 `last_error_kind`、记录的路径 P 与
候选集合 C（下文 R6）。远端阶段领到带恢复标记（`last_error_kind = remote_write_unverified`）的记录时，在**任何写请求之前**先做
只读比对（批量中每条待恢复记录各自单独比对，不与其它记录合并）：有 P 与 C → `find_remote_blobs(P, C)`：一次 `GET ref` 取 HEAD
commit，再取该 commit 上 P 处的 blob id，属于 C 即已落地（回执取该 commit，`remote_target` 指向 P），P 处缺失或 blob 不在 C 中即
缺失；没有 P 的行（目标不记录 blob）→ 按当前渲染 `find_published`，只针对这一份报告。
- 已落地 → 以该 HEAD commit 记回执，不发写请求（批量中该记录不进入本批写入）；
- 确认缺失 → 照常写入（目的地须与 P 相同，见 R5-4），**照常计预算**（此后的失败按下文的释放决定处理）；
- 比对再次出错 / 被限流 / 用完远端 deadline → `EarlierWriteUnverified`（`error_kind` 仍为 `remote_write_unverified`，
  事件里的 `operation` / `http_status` / `request_id` 取自失败的比对请求）→ `release_deferred_retry`：保持 `stored_local`、
  退还 claim、保留文章归属、恢复标记与 C（下一次 claim 继续先比对），比对遇限流时写入其期限。
比对给出结论之前，本次尝试的其它可重试失败同样不计预算、保留恢复标记：准备阶段超时（`EarlierWriteUnverified`）、
快照读取或归属检查的可重试存储错误（`release_deferred_retry`，`last_error` 写明原因，事件带 `cause_kind`）；
归属冲突的败方释放（本就退还 claim）也写 `remote_write_unverified` 而不是 `article_owned_by_active_snapshot`
（事件 `error_kind` 仍为后者，并带 `earlier_write_unverified: true`）。
**远端已有、回执未落库（2026-11-22，R5-1）**：远端阶段拿到回执（写入成功、歧义核对命中、单报告幂等命中或上一条的恢复比对命中）
之后，带 owner 守卫的终态推进（`stored_local → published_remote` 与文章晋升，同一事务）若返回存储错误，记录**不再**留着 lease
等过期：lease 过期后会被回收，阶段预算已满时被 sweep 转 `failed`、释放文章归属，而这些文章已在远端。改为与上一条相同的
`release_deferred_retry`：保持 `stored_local`、退还本次 claim、`last_error_kind = remote_write_unverified`、C 不变（发送授权已把本次
的 blob 加入 C；单报告幂等命中同样先经授权，R6）、`last_error` 以 "github holds the report but its receipt was not recorded" 开头，
事件 `error_kind = remote_write_unverified`、`cause_kind` 为存储错误的 kind。下一次 claim 走上一条的恢复比对，命中即记回执、
不发写请求。**可重试与不可重试的存储错误一样处理**：远端已有报告时，`failed` 从来不是正确终态；代价是持续失败的推进每次运行
重复一次只读比对与一次推进（与上一条"比对一直不出结论"同一代价）。推进返回的 `ArticleStateConflict`（文章不在
`ready_for_publish`）不在此列，仍按原样处理。
**恢复按记录的写入核对（2026-11-22，R5-2，migration 0010；2026-11-24 R6 / migration 0011 改为候选集合）**：此前恢复比对用当前
配置重渲染报告、重新拼路径；歧义写入之后、恢复之前改了 `github_path_prefix`（目标身份 `owner/repo:branch` 不含前缀）、路径模板
或报告模板时，比对会去新路径找、得到 404 判为"确认缺失"，再写一份。因此 0010 在 `publish_records` 上增加可空的
`unverified_write_path`（P：写入的**最终路径**，含前缀）与一个 git blob id 列，0011 把后者改为候选集合 `unverified_write_blob_shas`
（C，见下文 R6）。`PublishTarget::remote_blob(report)` 给出本次写入的（路径，blob）（GitHub：`join_path` + `git_blob_sha`，纯计算；
默认 `None`）；恢复比对在固定 HEAD commit 上只读比对**原样**的 P 与 C（不再按当前前缀拼接）。`find_remote_blobs` 的默认实现
返回可重试错误（501），使"有记录但目标查不了"的恢复保持未决，而不是当作缺失。P 与 C 只在带恢复标记的行上有意义；
阶段推进与 settle 清空它们。
**代价**：记录的是写入时的路径；恢复命中时记录被标为发布在旧路径上（这正是那次写入的去处），之后的报告才按新配置。

**R5-4 目的地改变即暂停（2026-11-22）**：恢复比对在 P 上确认缺失，但本次要写的最终路径与之不同（前缀或路径模板改了；或目标不给
路径）时，不写：结果为 `EarlierWriteUnverified { verification: RemoteDestinationChanged { recorded, current } }`，按 deferred
释放（保态、退还、保留恢复标记、P 与 C），事件带 `recorded_path` / `current_path`。原因：固定 HEAD 上的缺失不能排除先前那次
请求稍后才落地，往别处再写一份就可能留下两份。路径相同则照常写——GitHub 单文件按 `sha` 更新（无 `sha` 时已有文件的 PUT
被拒），批量的 ref 更新只接受快进，同一路径上至多留下一份内容。暂停期间每次运行仍先做同一个比对，先前的写入一旦出现即记回执。
运维处理见下文"R5-4 运维处理（普通记录）"。

**R5-5 他人占用的目的地（2026-11-22；2026-11-24 R6 修订）**：若**另一个分类**的记录占用本次写入的最终路径——它在该路径上的
写入未决（`stored_local` 或 failed-unknown、带恢复标记、P 相同、目标身份相同），或它已 `published_remote` 于该路径（回执
`remote_target` 相同）——则不写，按路径占用释放：保态、退还、不计预算；C 按下文的释放决定处理（新记录清空，恢复中的记录保留），
没有恢复标记的记录持久化 `remote_path_conflict`；事件 `error_kind = remote_path_conflict`，带 `path` 与 `holder_record_id`。每次运行
重复同一检查，直到运维改开路径模板 / 前缀。同一分类不在此列（重跑、`--force` 本就覆盖自己的文件；不含日期的路径模板已被
validate-config 拒绝，不是正常场景）。权威检查在发送授权里（下文 R6）；任何读取之前另有一次只读检查
（`find_remote_destination_holder`），只为让被占用的记录跳过 GitHub 读取。批量中同一路径上的多个成员：id 最小者留在本批，
其余按被它占用释放（R6），因此一次批量授权不会让一个成员挡住另一个。`PublishTarget::receipt_target(path)` 给出该路径的回执形式
（GitHub：`github://owner/repo/branch/path`；默认 `None`，不检查）。
**R5-8 大小写（2026-11-23）**：GitHub 的 owner 与 repo 不区分大小写。占用比较对目标身份、记录的路径与回执都只把 ASCII 字母折成小写
（SQLite 内建 `lower()` 只折 ASCII；PostgreSQL 用 `translate` 做同样的事，两方言对非 ASCII 文本答案一致）；分支与路径一并折叠
会多拦，与 validate-config 的大小写不敏感碰撞规则同向。存储的身份与回执原样不变（改动会让现存 `stored_local` 行触发目标漂移）。

**候选集合（2026-11-24，R6，migration 0011；Develata 按宪法 §7.1 批准，见文首）**。取代 2026-11-22/23 的 R5-3 写前登记、
R5-6 写回规则、R5-7 原子登记与 R5-9 发送前复核（演变过程见 handoff `2026-11-22-audit-fixes.md`）。根因：写前登记把记录上的
（路径，blob）换成本次的 blob，先前可能仍在途的写入的 blob 只留在 worker 内存里，于是每一种释放都要决定写回什么，这个决定在复审中
一再以新的方式出错（授权前超时、被拒的 PATCH 之后"已发出"不复位、闸口与复核之间崩溃、PG 闸口提交结果未知、被合成 503 掩盖的
拒绝）。新规则：**数据库是唯一真相；只有发送授权会加入候选，任何释放都不写回候选。**
- **术语**：恢复标记 = `last_error_kind = remote_write_unverified`；P = `unverified_write_path`；C = `unverified_write_blob_shas`：
  本记录获准发往 P、是否落地尚未确定的全部 git blob id，去重，按授权顺序以逗号分隔，至多 8 个（`MAX_UNVERIFIED_CANDIDATES`）。
  不变量：记录 blob 的目标（GitHub）上，C 非空 ⇔ 带恢复标记且 P 非空；不记录 blob 的目标三者皆空、按当前渲染比对（R4-1）。
  C0 = claim 时的 C；**新记录** = C0 为空；**恢复中** = claim 时带恢复标记。**failed-unknown** = `state = 'failed'` 且带恢复标记：
  报告是否已在远端未知，它在选稿中继续持有快照的文章，直到下文的 settle 判定。
- **发送授权**：`LeaseGuard::confirm` 在每个改动分支的请求（单报告的 `PUT contents`、批量的 `PATCH ref`，422 重建后再问一次）之前、
  在该请求所依赖的读取之后被调用；幂等命中（单报告不发 PUT、批量不建 commit）时也在报告回执之前调用一次，回执未落库时这个 blob
  同样被核对。
  `authorize_remote_write` 在**一个**存储事务中：
  1. 本 worker 以 `stored_local` 持有全部成员（一条语句，按 lease owner、不看过期时间），否则 `LeaseLost`；
  2. 逐个成员：没有另一个分类的记录占用其目的地（R5-5 的谓词），否则 `HeldBy`；然后把本次的 blob B 加入其 C（去重；超过 8 个 →
     `CandidatesFull`），写恢复标记、P 与"写入意图已登记，是否发出与结果未知"的 `last_error`，保留 lease 与计数；后检查的成员看得到
     前面成员刚写入的记录；
  3. 除 `Authorized` 之外整个事务回滚。SQLite 先执行带守卫的 UPDATE 取得写锁（§2 freeze 的写先行约定）；PostgreSQL 先显式
     `READ COMMITTED`，再按折叠后的目的地排序、逐个取事务级 advisory lock：并发的两个授权串行，后者必然看到前者，同一条空路径
     只放行一个。
  只有 `Authorized` 才置 `sent = true` 并发送；其余结果一律 `WriteNotConfirmed`、不发送，runtime 按授权结果释放：
  `LeaseLost` → 未发出的 deferred 释放（已被接手的记录 0 行）；`HeldBy` → R5-5 的路径占用释放；`CandidatesFull` → **计预算**的
  可重试释放并保留 C（事件 `error_kind = remote_candidates_full`；持久化的 kind 按最终 kind 规则为恢复标记），预算耗尽即成为
  failed-unknown，由 settle 判定，不会不计预算地无限循环（A5）；存储错误 → 提交结果可能未知（PG），按未发出处理（新记录清空：
  B 没有发出，清掉一个可能已提交的 B 是安全的；恢复中的记录保留：多出的、未发出的 B 永远找不到，无害），可重试的 deferred、
  不可重试的计预算（不会不计预算地一直重复）。批量中，授权才发现的占用或满集合使本次整批不发送：被点名的成员按上述释放，
  其余成员按未发出释放（deferred）。不记录 blob 的成员只做租约检查（`owns_publish_records`）。
- **释放决定**（A5；`UnverifiedWriteUpdate` = `Keep | Remove(B) | Clear`；`sent` = 本次至少一个请求获授权）：

  | 情形 | C 的更新 |
  |---|---|
  | 未发出（任何错误：占用、授权失败、授权前超时、准备失败……），C0 为空 | `Clear` |
  | 未发出，C0 非空 | `Keep` |
  | 单报告路径：唯一一次获授权的 PUT 被明确拒绝（`is_definite_refusal`：4xx，含 409 / 422 / 429），且 B ∉ C0 | `Remove(B)` |
  | 其它已发出的情形（5xx、传输失败、超时、核对失败 / 未完成、B ∈ C0、批量的任何结果） | `Keep` |
  | `EarlierWriteUnverified`（恢复比对未出结论、R5-4 暂停）；R5-1 回执未落库 | `Keep` |

  批量从不 `Remove`：一次批量调用可能发出不止一个 `PATCH`（422 重建）。B ∈ C0 时不删：先前一次带同一 blob 的请求仍可能落地。
  **最终 kind 规则**：每一条释放 SQL（deferred、计预算、永久、耗尽 sweep）在更新之后 C 仍非空时持久化恢复标记，而不是真实 kind；
  事件里的 `error_kind` 仍是真实错误，另带 `recovery_mark_kept`。因此 C 非空的永久失败与预算耗尽都成为 **failed-unknown**，而不是
  普通 `failed`——这关闭了"写入之后、核对之前崩溃，预算已耗尽时 sweep 转 `failed`、释放归属"的旧残留。计预算与 deferred 的分类不变。
- **failed-unknown 的归属**（A3）：三条选稿 SQL 把"活动快照"改为 `state <> 'failed' OR last_error_kind = 'remote_write_unverified'`，
  failed-unknown 的文章不会进入新快照。freeze 事务内的冲突复查与阶段写前的归属检查仍是 `state <> 'failed'`：升级前已冻结的
  活动记录不会被新标记的行挡住。
- **settle（B1）**：分类的 freeze（`freeze_record`，claim 与选稿之前）在配置了带目标身份的远端目标时，先判定该分类的
  failed-unknown 记录：
  1. 列出 `remote_target` 等于当前目标身份、`report_date` 不早于下限的记录，按 `updated_at`、`id` 升序，至多 10 条（A4）。
     下限 = 选稿时间窗（`candidate_window_hours`）再加 1 天，按 UTC−12 的日历日取（任何时区里最早的日期）；时间窗为 0（不限）时
     不设下限。选稿还能选中其文章的记录都在范围内。初始化为其它目标身份（或没有远端目标）的记录只报告为 `skipped`，不改动。
  2. 每条在远端 deadline（与远端阶段同一预算）内只读核对：有 P 与 C → `find_remote_blobs`；没有 P 的旧行（0011 (a) / (b) 转来的）
     → `find_report_path`：在固定 HEAD 上，按当前配置渲染的报告路径**存在即算找到**，不比内容（A2：v0.10.4 渲染的字节可能不同；
     误判"缺失"会释放文章、重复发布，误判"找到"只是把文章标为已发布）。
  3. 找到 → 同一事务内转 `published_remote`、写回执（`remote_target`、`commit_sha`、`remote_published_at`），清恢复标记、P 与 C，
     晋升仍为 `ready_for_publish` 的文章（已 `published` 的跳过，不算冲突）。缺失 → `last_error_kind = remote_write_absent`、清 P 与 C，
     文章随之释放，本次运行的选稿即可再选中。两者都以 `state = 'failed' AND last_error_kind = 'remote_write_unverified'` 与 id 为守卫，
     0 行即已被他人判定（报告为 `skipped`）。
  4. 核对出错或超时 → 记录不变，只刷新 `updated_at`，下次运行先试其它记录；deadline 已到时剩余的记录不再尝试（`skipped`）。
  5. 每条记录一个 `publish_settle` 事件：`outcome` 为 `found` / `absent` / `unsettled` / `skipped`，带 `reason` 与 `report_date`，
     找到时带回执。settle 的任何失败都不使该分类的发布失败。
  **同一天的空档（2026-11-24，接受）**：settle 只在 freeze 时运行。一份在当天远端阶段才成为 failed-unknown 的记录，当天不会再有
  它那个分类的 freeze（同一幂等键的重跑返回同一记录），其文章在下一个日期的 freeze 选稿之前被判定——与普通 `failed` 记录的文章
  要到下一次 freeze 才被选中相同。
  **settle 够不到的行**：目标身份已变、只本地发布的分类或运行（没有远端目标）、`report_date` 早于下限的 failed-unknown 行继续持有
  其文章。早于下限的无害（时间窗本就选不到其文章）；其余在核实之后按下文"释放 failed-unknown 记录"的守卫语句人工处理。
- **批量的原子性**：`PublishTarget::batch_is_atomic()`（默认 `false`；GitHub 为 `true`：一个 commit、一次快进 ref 更新，全有或全无）。
  批量的释放规则（从不 `Remove`、所有成员同一结论）只对原子目标成立；非原子目标的批量由 runtime 逐个成员走单报告路径发布：
  每个成员各自的结果与释放、单报告的 `Remove` 规则，没有批次 commit。这也替代了"默认 `publish_many` 丢逐项回执"的旧残留。
- **migration 0011**（两方言同文；up 钉内容哈希）：列改名（存量的单个 blob 成为一元集合）。数据部分：(a) `stored_local`、带恢复
  标记、P 为空的行（0010 之前的代码留下，无法按记录核对，曾占用其目标的所有路径）→ `failed`、清 lease、保留标记，即
  failed-unknown，由 settle 按 A2 判定；占用谓词随之去掉 P 为空的分支，"0010 之前的恢复行占用其目标所有路径"的保守规则不再需要。
  (b) v0.10.4 远端阶段的失败里结果未知的那些（`failed`、`local_stored_at` 非空、有 `remote_target`、`remote_published_at` 为空，
  kind 不是 `github_auth_failed` / `invalid_path` / `local_io_error` / `remote_write_absent` / `remote_write_unverified`）→ 改为
  恢复标记，`last_error` 前缀 `outcome unknown after upgrade (was <旧 kind>): `，同样由 settle 判定。down 把列名改回、只保留最后一个
  blob；数据部分不还原（有损，已在 down 文件中注明）。

**B2 本地路径跨日期冲突（2026-11-24；Develata 批准）**：validate-config 与 publish-all 的碰撞检查只按一个日期渲染（plan/04 §4.1.1），
`{MM}/{DD}` 与 `{DD}/{MM}` 这样的模板会在不同日期把两个分类映射到同一文件。store_local 在写文件之前查询另一个分类、`local_path`
相同的记录（任何状态，取 id 最小者；按存储的拼写比较，即 `LocalFsTarget` 报告的 `local_output_dir` 与相对路径的拼接，不再规范化）。
存在则不写：记录以 `local_path_conflict` 终态 `failed`，`last_error` 写明路径、两个分类与持有记录的 id，并建议在路径模板中加入
`{category_key}`；`publish_failed` 事件带 `local_path` / `holder_publish_record_id` / `holder_category_key`。查询本身的存储错误
按分类释放。同一分类不在此列（它覆盖自己的文件）。

**R5-4 运维处理（普通记录）**：§Consequences 中的守卫式 UPDATE 写给 `--force` 记录（其第 1 步按 `force-%` 筛选，选不中普通
记录）。因目的地改变而暂停的普通记录（`stored_local`、带恢复标记，事件带 `recorded_path` / `current_path`）**首选恢复原前缀 /
路径模板，再定向续跑**：
1. 读出 `SELECT id, category_key, report_date, render_version, state, last_error_kind, unverified_write_path FROM publish_records
   WHERE id = <id>`。
2. 恢复原配置后运行 `rss-ai-news --category <category_key> publish --date <report_date>`。定时运行只处理当天的日期，更早日期的
   暂停记录不会自行续跑。
3. 核对输出里的 `publish_record_id` 等于 `<id>`。幂等键含 render version：active render 版本变了时 init 会建一条新记录，原记录
   不被续跑，新记录也选不到原记录持有的文章；此时恢复原 render 版本再跑，或按下面的步骤终结原记录。
只有接受"先前那次请求日后仍可能落地、其文章已随之再次发布"的风险时，才按下面步骤置 `failed`——一次 HEAD 缺失、本地早已超时都
不能证明那次请求不会晚到，协议层没有这样的证据：
1. 读出该记录（记下每一列的原值）：`SELECT id, state, render_version, updated_at, last_error_kind, remote_target,
   unverified_write_path, unverified_write_blob_shas, lease_owner, lease_expires_at FROM publish_records WHERE id = <id>`；
   要求 `state = 'stored_local'`、`last_error_kind = 'remote_write_unverified'`、无有效 lease。
2. 在目标分支 HEAD 上核对 `unverified_write_path` 处的 blob（`GET contents/<path>?ref=<branch>` 的 `sha`）不在
   `unverified_write_blob_shas`（逗号分隔）之中；在其中则不要终结：记录会在下一次运行记回执。
3. 守卫式 UPDATE（同时清空 P 与 C，终态行不再占用目的地），恰好一行才提交，0 行即回滚并从第 1 步重来：
   - SQLite：`BEGIN IMMEDIATE; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
     last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL,
     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = <id> AND state = 'stored_local'
     AND last_error_kind = 'remote_write_unverified' AND render_version = <读到的值> AND updated_at = '<读到的原文>'
     AND unverified_write_path IS '<读到的路径>' AND unverified_write_blob_shas IS '<读到的集合>'
     AND (lease_expires_at IS NULL OR julianday(lease_expires_at) < julianday('now')) RETURNING id;` → 恰好一行 `COMMIT;`，
     否则 `ROLLBACK;`
   - PostgreSQL：`BEGIN; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
     last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL, updated_at = now()
     WHERE id = <id> AND state = 'stored_local' AND last_error_kind = 'remote_write_unverified' AND render_version = <读到的值>
     AND updated_at = '<读到的值>'::timestamptz AND unverified_write_path IS NOT DISTINCT FROM '<读到的路径>'
     AND unverified_write_blob_shas IS NOT DISTINCT FROM '<读到的集合>' AND (lease_expires_at IS NULL OR lease_expires_at < now())
     RETURNING id;` → 恰好一行 `COMMIT;`，否则 `ROLLBACK;`

**释放 failed-unknown 记录（settle 够不到时，A4）**：核实其报告确实不在远端之后，人工得到与 settle 的"缺失"相同的结果：
1. 读出该记录（记下每一列的原值）：`SELECT id, category_key, report_date, state, updated_at, last_error_kind, remote_target,
   unverified_write_path, unverified_write_blob_shas FROM publish_records WHERE id = <id>`；要求 `state = 'failed'`、
   `last_error_kind = 'remote_write_unverified'`。
2. 在该记录 `remote_target`（init 时的 `owner/repo:branch`）的分支 HEAD 上核对：有 `unverified_write_path` 时，该路径处的 blob 不在
   `unverified_write_blob_shas` 之中；没有时，按记录的分类与日期渲染的报告路径（含 `github_path_prefix`）上没有文件。
   在其中则不要释放：报告已发布；恢复该目标身份，让下一次 settle 记回执。
3. 守卫式 UPDATE，恰好一行才提交，0 行即回滚并从第 1 步重来（NULL 的列写 `IS NULL` / `IS NOT DISTINCT FROM NULL`）：
   - SQLite：`BEGIN IMMEDIATE; UPDATE publish_records SET last_error_kind = 'remote_write_absent', unverified_write_path = NULL,
     unverified_write_blob_shas = NULL, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = <id> AND state = 'failed'
     AND last_error_kind = 'remote_write_unverified' AND updated_at = '<读到的原文>' AND unverified_write_path IS '<读到的路径>'
     AND unverified_write_blob_shas IS '<读到的集合>' RETURNING id;` → 恰好一行 `COMMIT;`，否则 `ROLLBACK;`
   - PostgreSQL：`BEGIN; UPDATE publish_records SET last_error_kind = 'remote_write_absent', unverified_write_path = NULL,
     unverified_write_blob_shas = NULL, updated_at = now() WHERE id = <id> AND state = 'failed'
     AND last_error_kind = 'remote_write_unverified' AND updated_at = '<读到的值>'::timestamptz
     AND unverified_write_path IS NOT DISTINCT FROM '<读到的路径>' AND unverified_write_blob_shas IS NOT DISTINCT FROM '<读到的集合>'
     RETURNING id;` → 恰好一行 `COMMIT;`，否则 `ROLLBACK;`
   之后的 freeze 即可选中它的文章。

**代价（未解决）**：每次尝试都以"写入歧义 + 核对未完成"结束、此后比对也一直不出结论的记录（例如 GitHub 长期对读写都不可达）
不会耗尽预算、一直持有文章归属；它每次运行最多再发一次只读比对。因此 `publish_max_attempts = 1` 或默认预算的最后一次尝试里
"PATCH 已落地、响应丢失"也会记为 `published_remote`，而不是 `failed` 并释放文章归属。限流（`GitHubRateLimit`）不核对，
避免在限流窗口内追加请求。比对**本身**的任何错误都不出结论，包括永久类的（401 / 认证 403 / 分支 404 等）：与 R3F-B2 的
核对一样，它们也走 deferred，因此 token 失效或分支被删时，待恢复的记录会一直保持 `stored_local`、持有归属而不转 `failed`；
唯一的信号是 `publish_failed` 事件里该比对请求的 `operation` / `http_status`（以及每次运行重复出现的 `remote_write_unverified`），
需运维处理（恢复凭据 / 分支，或按 §Consequences 的人工核对步骤）。比对之前的永久错误不在此列：目标漂移（`remote_target_mismatch`）
与永久的渲染错误仍直接 `failed`（C 非空时为 failed-unknown：永久渲染错误的行由 settle 判定，目标漂移的行属于上文
"settle 够不到的行"）。
**残留（2026-11-24，R6 之后仍未处理，Develata 决定记录在案）**：
- **授权之后的窗口**：授权通过之后、请求到达 GitHub 之前被接手的，lease 本身无法排除。GitHub 只检查请求自身的条件——单文件 PUT 的
  `sha`（必须是被替换文件当前的 blob；创建时不带 `sha`，文件已存在即被拒）与 ref 更新是否快进——因此只有接手者**已经**改动了该文件
  或分支时这次请求才会被拒；接手者尚未写入时，这次请求会被接受，随后接手者的恢复比对按 C 处理（本次的 blob 在授权时已加入 C）。
  接手需要接手者看到 lease 已过期；本 worker 的请求虽在远端 deadline（lease 的 80%）之前发出，到达 GitHub 的时刻却没有上界，两机
  时钟也可能不一致，所以这个窗口不能靠时间余量排除。彻底关闭需要目的地一侧的围栏令牌（fencing token），GitHub 不提供，不在本 ADR 范围。
- 目标漂移守卫逐字节比较身份：只改 owner / repo 的大小写会让现存 `stored_local` 记录按漂移失败（R5-8 只用于占用比较）。
- 公开的 `GitHubTarget::with_client` 接受调用方的 Octocrab：文档要求它不重试（默认 `Simple(3)` 会重发 5xx / 429 与传输失败的请求），
  但 Octocrab 不暴露其重试配置，构造器无法检查；仓库自身只用关闭重试的构造器。
- 回执串无法区分分支与路径的边界（`release` + `2026/x.md` 与 `release/2026` + `x.md` 同串），R5-5 可能误判占用。
- 含 `.` 段的路径（`news/./day.md`）在跨运行占用比较中与规范路径不同键；GitHub 是否规范化点段未核实。
- 0010 与 0011 的 down 只做存在性与配对检查，未像 up 一样钉内容哈希。
- 非 GitHub 目标的默认 `find_published` 返回 `Ok(None)`，被当作缺失（默认的 `find_remote_blobs` / `find_report_path` 返回可重试
  错误，不出结论）。
- 私库权限丢失时 Contents 的 404 被当作文件缺失。
- PostgreSQL 终态推进的提交结果未知时（回执已落库、客户端收到错误），本次运行报告失败；下一次运行的状态是 `published_remote`。
- B2 的查询与写文件不在同一把锁下：两个分类并发写同一本地路径时都可能通过检查；比较的是存储的拼写，大小写不敏感卷上的别名与
  符号链接别名不在此列（同一日期的碰撞由 §4.1.1 的 preflight 覆盖）。
- 同一路径上连续 8 次授权都未出结论的记录以 `remote_candidates_full` 计预算，最终成为 failed-unknown，等待 settle。

### 3a. 限流等待写入记录（2026-11-22，R1-P-S12，同属未发布的 migration 0008）

- `publish_records.next_attempt_at`（SQLite `TEXT` / PG `TIMESTAMPTZ`，可空）：远端阶段遇 `GitHubRateLimit` 时，
  release 写入 GitHub 要求的最早重试时刻——所有适用期限中**最晚**的一个（2026-11-22，R3F-S12：`retry-after`；
  配额耗尽 `x-ratelimit-remaining: 0`、或没有可用 `retry-after` 时再加 `x-ratelimit-reset`；都没有 → now + 60 s；见 plan/04 §7），
  并钳制到 `[now, now + 1 h]`——记录在等待期间仍持有文章归属，过远的时刻（或恶意头）不能把它长期挂起。
  **有意的取舍**：GitHub 要求超过 1 h 时（如两小时的 `retry-after`），记录在 1 h 后即可再领取，那次请求大概率再被限流，
  再写一次期限；用多一次请求换取归属不被长期挂起。其它 retryable release 把它写回 NULL，每次阶段推进（含 freeze）清零。
- **限流不计阶段预算（R3F-S12；2026-11-22 R4-4 扩展到所有限流）**：任何 `GitHubRateLimit` 尝试都用 `release_deferred_retry`
  释放（与 §3 核对未完成相同）：保持阶段态、退还本次 claim，因此最后一次预算遇到限流也不会转 `failed`、不会释放文章归属。
  期限在未来 → 写入 `next_attempt_at`，节流由它负责；期限已到或已过（`Retry-After: 0`，或正数期限在释放前刚好过去）→
  不写等待（NULL），下一次运行即可再领取。**有意的取舍**：已过期限的限流因此可以不计预算地反复重试；节流来自运行节奏本身
  （每次运行每条记录至多一次尝试），且发布客户端不在一次 claim 内重发 429（R3F-B1）。GitHub 拒绝请求不是一次失败的发布尝试，
  按预算把记录转 `failed` 会释放可能仍在等待发布的文章归属（R3F-S12 的本意）。
- 四个 claim 入口（按状态扫描的 SQLite / PG SQL 与两个按 ID 的构造器）都要求 `next_attempt_at IS NULL OR <= now`；
  SQLite 照 lease 的做法按 `julianday` 比较（写入向上、now 向下取整到毫秒），不会提前领取。
- 等待期内的运行领不到记录：`NothingToClaim`（verdict `skipped`，exit 0），不发任何 GitHub 请求、不耗预算；
  `publish_failed` 事件带 `retry_not_before`。耗尽 sweep 不看该列（耗尽行本就不会被领取）。
- 存量行为 NULL；down 迁移删除该列。

### 4. 默认报告日期按目标时区

未给 `--date` 时，`publish` / `publish-all` 取运行时刻在有效目标时区（`--timezone` / `[publish].target_timezone`）下的日期。
时区经 jiff 按 IANA 库解析（有系统 zoneinfo 用系统库，否则用内置库），validate-config、doctor 与运行时用同一查询；
未知时区在任何写入之前报错，不回退 UTC。三处共用 `config::validate::parse_target_timezone`（2026-11-22，R1-P-S14）：
不 trim，且拒绝 jiff 的特殊 `Etc/Unknown`（`TimeZone::is_unknown()`，任意大小写都能查到、按 UTC 运算）。

## Alternatives considered

- **保留共享预算，校验 `publish_max_attempts ≥ 4`。** 改动最小，但只修掉"小预算必然失败"这一表象：每阶段可用的失败次数
  仍取决于前面阶段花掉多少，默认 5 时整链仍只容忍 1 次失败；而且把一个阶段机的内部细节（阶段数）泄漏成配置下限，
  阶段数一变配置就要跟着改。未采用。
- **只在冲突时检测（conflict-only），不在选稿时排除。** 即沿用现状：重复入选，等到发布终态推进文章时再以
  `ArticleStateConflict` 回滚。问题是冲突发现得太晚——两份快照都可能已经写出本地文件或推到 GitHub，回滚只回滚数据库。
  归属必须在任何外部写入之前确定，因此选稿排除 + freeze 事务内复查。未采用。
- **用唯一约束表达归属。** 归属依赖另一张表的状态（`state <> 'failed'`），无法用 `publish_items` 上的普通或部分唯一索引表达；
  另建归属表会引入第二个真相源。未采用。
- **多报告幂等改为查整棵 tree（`git/trees?recursive=1`）。** 大仓库响应可能超过 16 MiB 上限且被截断，截断的列表不能作为
  "全部存在"的证据；按路径查询 N 次（N = 本批分类数，通常个位数）更稳。未采用。

## Consequences

### 正面后果
- `publish_max_attempts` 的语义与阶段数解耦；小预算的无故障运行可以完成。
- 同一文章不会同时出现在两份活动快照里，也就不会先外部写入、后数据库回滚。
- AI-off 遗留文章不再卡住整批 freeze；freeze 冲突不再占着 lease 等到过期。
- 多报告重试不会在 ref 已更新时再叠一个提交。
- 默认报告日期与目标时区一致（如上海早上 8 点前不再落到前一天）。

### 负面后果 / 代价
- 选稿多一个 `NOT EXISTS` 子查询（有索引）；多报告批次在建 commit 前多 N 次 `GET contents`。
- 迁移 0008 改变 `publish_max_attempts` 的含义：同一配置值下可用的总尝试次数变多（最多 4 × N）。
- **已知限制（未在本 ADR 解决）**：各阶段都按本次运行 `init` 返回的 `publish_record_id` 领取，没有任何入口会自动续跑或
  终结一份停在中间阶段、且 lease 已清、阶段预算未耗尽的**更早日期**的记录。归属规则下这样的记录会一直持有其文章，
  使它们进不了之后的报告，直到运维对该日期重跑 `publish --date <那天>`（续跑或失败后释放）或人工把记录置为 `failed`。
  此前同样的记录也不会被续跑，但文章仍可能被重复选入；现在改为"不重复、但需要人工收尾"。
- **已知限制：`--force` 记录无法定向续跑（R1-P-S5，2026-11-22 记录，暂不新增 CLI 入口）**。force 记录的 render version
  是一次性的 `pending` trace 行。若它在 freeze 之后、预算未耗尽时停住（例如远端短暂失败），普通 `publish --date <那天>`
  取 active render 版本、再次 `--force` 又新建 trace 行，两者的幂等键都不是原记录，原记录不会被续跑，而它持有的文章被
  归属规则排除在之后的报告之外（同日即可发生）。上文"按日期重跑"的办法对 force 记录无效。**人工处理**（2026-11-22 改为原子守卫，R3F-B4；
  守卫改为比对核对时读到的确切行版本，R4-5）：
  1. 找出候选并**记下每条的 `state`、`render_version`、`updated_at` 原值**：`SELECT id, state, render_version, updated_at,
     last_error_kind, remote_target, local_path, unverified_write_path, unverified_write_blob_shas, lease_owner,
     lease_expires_at FROM publish_records
     WHERE state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local') AND render_version IN (SELECT id FROM rule_versions
     WHERE kind = 'render' AND version_tag LIKE 'force-%')`。
  2. **先核实远端回执**：`stored_local` 记录（尤其 `last_error_kind = remote_write_unverified` / `remote_timeout`）的远端写入
     可能已落地而回执未落库。在目标分支 HEAD 上比对报告路径的 blob 与本地文件（`git hash-object <local_path>`，GitHub
     `GET contents/<path>?ref=<branch>` 的 `sha`）。行上有 `unverified_write_path` / `unverified_write_blob_shas`（R5-2 / R6）时，
     以它们为准：那是这些写入的确切路径与全部候选 blob，该路径处的 blob 属于该集合即已落地。**已存在则不要置 `failed`**：其文章已在远端发布，置 `failed` 会释放归属、
     让它们重新入选；保留记录，等待定向续跑入口（见后续行动）。
  3. 只对确认未发布、且没有进程正在处理（无有效 lease）的记录，在事务中执行下面的守卫式 UPDATE。守卫在同一条语句里
     复核"仍是 force 记录、无有效 lease"，并且行的 `state`、`render_version`、`updated_at` **仍等于第 1 步读到的值**：
     核对之后 cron 对该行的任何领取、释放或推进都会改写 `updated_at`（例如把 `rendered` 推进到 `stored_local`、远端写入后
     释放 lease；或领取后以 deferred retry 退回同一个 `stored_local`——state 与 render_version 都不变，只有 `updated_at` 不同），
     这些情况下第 2 步的远端核对已经过时，语句更新 0 行。`RETURNING id` 必须**恰好返回一行**才 `COMMIT`；
     **0 行 → `ROLLBACK`，从第 1 步重新读取，并重新做第 2 步的远端核对**（行已被处理过，远端可能已写入）。
     - SQLite（3.35+，lease 按时刻比较，与 reclaim 相同的 `julianday` 谓词；无法解析的 lease 文本使谓词为 NULL、不更新；
       `updated_at` 是 TEXT，按第 1 步输出的原文逐字比较）：
       `BEGIN IMMEDIATE; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
       last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL,
       updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = <id>
       AND state = '<第 1 步的 state>' AND render_version = <第 1 步的 render_version>
       AND updated_at = '<第 1 步的 updated_at 原文>' AND render_version IN (SELECT id FROM
       rule_versions WHERE kind = 'render' AND version_tag LIKE 'force-%') AND (lease_expires_at IS NULL OR
       julianday(lease_expires_at) < julianday('now')) RETURNING id;` → 恰好一行 `COMMIT;`，否则 `ROLLBACK;`
     - PostgreSQL（`updated_at` 为 `timestamptz`，psql 输出带时区偏移与微秒，原样抄回即精确相等）：
       `BEGIN; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
       last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL, updated_at = now()
       WHERE id = <id> AND state = '<第 1 步的 state>'
       AND render_version = <第 1 步的 render_version> AND updated_at = '<第 1 步的 updated_at>'::timestamptz
       AND render_version IN (SELECT id FROM rule_versions WHERE kind = 'render' AND version_tag
       LIKE 'force-%') AND (lease_expires_at IS NULL OR lease_expires_at < now()) RETURNING id;` → 恰好一行 `COMMIT;`，
       否则 `ROLLBACK;`
     第 3 步的 state 必须是第 1 步读到的那一个（四个非终态之一），不要改回 `state IN (…)`：那样会接受核对之后才到达的状态。
     同时清空 `unverified_write_path` / `unverified_write_blob_shas`：`operator_failed` 的行不再占用目的地，也不应留下候选（R6 的
     不变量）。
  4. 再按需重新 `publish --date <那天> --force`。
  按记录 ID（或原 render version）定向续跑的入口（如 `publish --record <id>`，沿用原目标与快照）列为后续行动。
- **已知限制：旧版 `stored_local` 记录的本地字节（R1-P-S10，B8）**。`f420d95` 及更早版本渲染时用调用方时间生成本地文件，
  另一次采样写入 `rendered_at`；升级后远端阶段与 rebuild-report 从 `rendered_at` 重渲染，因此模板含 `{generated_at}` 时，
  升级前已 `stored_local` 的记录推到 GitHub 的字节可能与本地文件不同（相差的只是该时间戳），0008 也没有原时间可供恢复。
  字节一致保证只适用于新版首次渲染的记录；不做自动比对。
- **已知限制：存量 Contents 回执只比对 blob sha（R1-P-S3，后续）**。幂等 / 歧义核对按 Contents API 的 `sha` 比对，
  不检查目标树条目的 `mode`（`100644` vs `100755`）与类型（Contents API 会解引用指向仓库内普通文件的 symlink）。
  在固定 commit 上经 Trees API 核对条目类型、mode 与 sha 列为后续行动；目前一个 200 但无 `sha` 的响应已按协议错误处理（R1-P-S1）。
- 新依赖：`jiff`（IANA 时区；内置 tzdb）、`sha1`（git blob id，lockfile 中已有同版本）。

### 后续行动
- 评估为"更早日期的中间态记录"增加有界的自动收尾（例如 maintenance 中按 report_date 过期终结），需另行设计与审批。
- 按记录 ID 定向续跑 force 记录的 CLI 入口（R1-P-S5，见上文已知限制）。
- 旧版遗留的 active force trace 修复（R1-P-S6 前半，后续）：B10 之前的版本在空库首次 `--force` 时会把 `force-…` render 行
  建成 `active`，0008 之后普通发布仍会选中它。识别并恢复明确的 `default` 规则需要迁移或启动期修复，另行设计。人工修复
  （同一事务内）：`UPDATE rule_versions SET status = 'superseded' WHERE kind = 'render' AND status = 'active' AND version_tag
  LIKE 'force-%';` 然后 `UPDATE rule_versions SET status = 'active' WHERE kind = 'render' AND version_tag = 'default';`
  （若无 `default` 行，下一次发布会自行登记）。引导现已拒绝盖上非 active 的版本（R1-P-S6 后半）。
- 在固定 commit 上经 Trees API 核对条目类型与 mode（R1-P-S3）。
- 本地写入改为基于目录句柄（`openat` / `renameat`）以消除输出根内并发写者的 TOCTOU（R1-P-B4，见 plan/04 §4.1）。
- ~~单报告批次走 Contents API，不在本 ADR 的幂等范围内。~~ 已补（2026-11-22，R1-P-S2）：单报告路径在 `GET contents?ref=<branch>`
  取到的 blob sha 与本地 git blob sha 相同时，先按固定 HEAD commit 复核（`find_published`），一致即以该 HEAD commit 记回执、
  不发 PUT（也就不需要写权限）；HEAD 已移动且不含该 blob 时照常 PUT，`sha` 取自固定 HEAD 复核（现有 blob 或缺失，R3F-S2）。这覆盖了"批量回执部分落库后中断、重跑只剩一条报告"
  的恢复。

## Links

- 代码：`migrations/{sqlite,postgres}/0008_publish_stage_budget_and_item_article_index.*.sql`、
  `0010_publish_unverified_write_blob.*.sql`（R5-2）、`0011_publish_unverified_write_candidates.*.sql`（R6）；
  `crates/publish/src/target.rs`（`remote_blob`、`find_remote_blobs`、`find_report_path`、`batch_is_atomic`、`local_path`）；
  `crates/storage/src/repo/publish_record_sql.rs`、`publish_record_impl.rs`（`authorize_remote_write`、settle）、`publish_item.rs`；
  `crates/runtime/src/flows/publish/remote.rs`（`LeaseGuard`、`release_decision`）、`settle.rs`、`store_local.rs`（B2）、`freeze.rs`、
  `report_date.rs`；`crates/publish/src/github.rs`（`head_contains_blobs`、`git_blob_sha`、`read_response_body`）
- 计划：[plan/04 §2、§4.2](../plan/04-publish.md)、[plan/08 §6.1](../plan/08-state-machines.md)、
  [plan/11 §4.1](../plan/11-error-and-recovery.md)、[plan/15](../plan/15-retry-exhaustion-and-reclaim.md)、
  [plan/05 迁移表](../plan/05-storage.md)
- 验收：[acceptance-cases/pipelines/04-publish-local-and-github.md](../acceptance-cases/pipelines/04-publish-local-and-github.md)
- 相关 ADR：[0002](./0002-stage-driven-lease-claim.md)、[0003](./0003-publish-snapshot-immutable.md)、[0005](./0005-storage-pool-dual-dialect.md)
