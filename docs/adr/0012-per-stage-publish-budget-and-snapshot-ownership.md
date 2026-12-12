# ADR 0012: 发布按阶段计重试预算 + 文章的快照归属

- 日期：2026-11-21
- 状态：`accepted`（2026-11-21）
- 决策者：Develata（2026-11-21 按宪法 §7.1 批准本组设计：按阶段预算经 migration 0008、跨快照文章排他、
  多报告重试幂等、默认报告日期按目标时区；2026-11-24 按宪法 §7.1 批准 §3 的 R6 设计：候选集合、migration 0011、确认缺失即释放
  文章、无记录路径的旧行按报告路径是否存在判定，以及新的 kind `local_path_conflict` / `remote_candidates_full` /
  `remote_write_absent`；2026-11-25 决定 v0.10.4 遗留行改为"隔离 + 运维确认"（R7）：取代上述"按报告路径是否存在判定"与旧行的
  自动"缺失即释放"；2026-11-25 按宪法 §7.1 批准 R8：缺失只由运维判定（absent via operator only，取代 R7 的静默期与新代码行的
  自动"缺失即释放"）、本地先提交后改名（local commit-then-rename，取代 R7 N3 的写前预约）、P1（未决写入对同一分类也占用其目的地）、
  P5 的 `--target <owner/repo:branch>` / `--commit <SHA>`、P4 只读处理（lease 已过期的 `stored_local` 由 settle / `publish-audit`
  找到即推进，否则不动，从不发送）、NULL 分数规则（O3，在另一分支完成）；2026-11-25 R9：E1（回滚中旧版首次重新抓取的文章
  列为残留）、E2（有候选的记录可 `publish-audit --found <ID> --commit <H>`，不带 `--target`，只在记录的目标与 P 上核对）、E3（D1 的
  措辞：HEAD 或前 10 个历史提交中的正匹配即找到）；2026-11-26 R10：F1（未发布构建迁移过的数据库不受支持，见 §3 末）、F2（回滚的
  文件处置并入二进制：`publish-maintenance`）、F3（第 6 轮为收尾审查）、F4（三项高影响的部分修复：两项写入 runbook，`candidate seen`
  一项在代码中，R10-4）；2026-11-26 R11：H1（R11 的范围：R10 引入的三项 BLOCKER、两项 R10 的部分修复、原子的
  `rebuild-report --output` 与两处文字修正，其余第 6 轮发现列入残留）、H2（第 7 轮为收尾审查）；2026-11-26 R12：I1（Linux 上替换
  时复制被替换文件的访问 ACL，失败即关闭）、I2（运维从不改指向链接，当前目标为准；R11-1 拒绝的目录不一致走 G2 的手工出口）、I3（R12
  的范围）、I4（第 8 轮为收尾审查）；2026-11-27 R13：J1（Linux 上替换时只在 P 按 `lstat` 是普通文件、属主与属组都与写入者相同
  时复制访问 ACL，否则拒绝、P 保持原样；P 没有 ACL 时移除临时文件继承的访问 ACL；所有可能失败的 ACL 操作都在临时文件仍为 0600 时
  进行）、J2（回滚在 R11-1 的目录不一致与暂存目录解析不出时停止：不改指链接、不重建、不清标记；G2 收回到 `report_missing`，撤回
  I2 对目录情形的扩大）；2026-11-27 R15：L1（R15 修第 10 轮的 (1)(2)(3)(5)：发布一律拒绝替换 P 处的末级符号链接；P 的 ACL
  读两次、不一致即拒绝；`st_nlink != 1` 的临时文件在任何权限写入之前拒绝；同一临时文件的提交以 `flock` 串行，取得锁后复核路径
  仍指向该 inode；(4) umask 列为残留）、L2（第 11 轮为收尾审查，ADR 写明支持的威胁模型，见 §3"支持的威胁模型"）；2026-11-28 R16：
  M1（L2 第一条的含义：发布期间只有服务帐号的进程写输出树，其并发在模型之内，运维只在停掉写入者之后做手工修改）、M2（R16 只修 NFS
  上的锁并加强锁的测试，其余列为残留）、M3（支持带服务端锁的 NFS；`flock` 不起作用的挂载不受支持）、M4（第 12 轮为收尾审查）；
  2026-11-29 R17：P1（输出树必须在本地文件系统上，**取代 M3**：撤回 R16-1 的读写打开，NFS 与其它网络或 FUSE 文件系统一律不受支持，
  带服务端锁（默认）的 NFS 上以 `EBADF` 失败关闭，`local_lock=flock|all` 上锁可能成功、同样不受支持）、P2（第 12 轮 X4 列为残留；M1 的手工修改限于 runbook 指示的那些，运维造成的其它 T 状态在模型之外）、
  P3（R17 一并修第 12 轮的非阻断发现，step-3 的遗留 `.exit` 与并发编号列为残留）；2026-11-30 R18：S1（从 NFS 移到本地是要求加交接，
  不给命令）、S2（二进制在改名之前核对 T 的 blob id，**只对 X4 撤回 P2**）、S3（第 14 轮的条件文字加一句：留下不受支持状态的
  runbook 步骤，按它对受支持的本地树做了什么来审；它对不受支持的源的影响仍在模型之外）；2026-12-01 R20：T1（决定能否删除、替换或
  强制的安全查询不用运维手打的值：取值来自数据库、以运维输入的整数记录 id 为键，做不到即停下交接；PostgreSQL URL 是服务自己的
  `DATABASE_URL`，原样使用）、T2（配置校验拒绝报告路径模板里的控制字符）；2026-12-02 R21：W1（只按 id 的 CLI 入口：分类键、日期与
  路径从不从显示复制进命令，`publish --from-record <ID>` 与 `rebuild-report --publish-id <ID> --to-registered-path`，runbook 只用
  这两个入口与整数 id））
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
429 仍是限流。**响应体挂起**（R7 S-a）：错误状态与响应头到达后，限流信息先从响应头取出，响应体只为诊断而读，读取时限为
min(5 s, 调用方 deadline − 250 ms)（runtime 以 `with_request_deadline` 把阶段 deadline 交给目标）；超时即按状态分类，诊断写
`response body unreadable (timeout)`，因此状态在阶段 deadline 丢弃调用之前就回到 runtime：409 是明确拒绝，429 保留其等待。
读不到响应体的 422 从不当作 non-fast-forward（不重建）。runtime 层的远端 deadline（lease 的 80%）切断调用时，**只有本次写入已获发送授权（下文 `sent`）才核对**（R2）：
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
缺失；没有 P 的恢复中行 → 按当前渲染 `find_published`，只针对这一份报告（R7 之后不再出现：旧行已由 0011 转为 failed-unknown，
每个远端写入都记录 blob）。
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

**R5-5 他人占用的目的地（2026-11-22；2026-11-24 R6、2026-11-25 R7 / R8 修订）**：若另一条记录占用本次写入的最终路径——它在该路径上的
写入未决（`stored_local` 或 failed-unknown、带恢复标记、P 相同、目标身份相同），**不论分类**（R8 P1，审查 #1：同分类的 `--force`
记录 B 若能覆盖 A 仍未核对的写入，settle 在 HEAD 只会看到 B，A 的文章就可能再次发布）；或它是**另一个分类**的记录、已
`published_remote` 于该路径（回执 `remote_target` 相同）——则不写，按路径占用释放：保态、退还、不计预算；C 按下文的释放决定处理
（新记录清空，恢复中的记录保留），没有恢复标记的记录持久化 `remote_path_conflict`；事件 `error_kind = remote_path_conflict`，带
`path` 与 `holder_record_id`。每次运行重复同一检查，直到持有者被 settle 找到、被运维判定，或运维改开路径模板 / 前缀。同一分类
已发布的报告不占用（重跑、`--force` 本就替换自己已发布的文件；不含日期的路径模板已被 validate-config 拒绝，不是正常场景）。权威检查在发送授权里（下文 R6）；任何读取之前另有一次只读检查
（`find_remote_destination_holder`），只为让被占用的记录跳过 GitHub 读取。批量中同一路径上的多个成员：已在该路径持有候选的
成员（恢复中、P 即该路径）留在本批，否则 id 最小者（R7 S-c：否则较小的 id 每次都会被那个持有者挡住，持有者自己也轮不到），
其余按被它占用释放，因此一次批量授权不会让一个成员挡住另一个。`PublishTarget::receipt_target(path)` 给出该路径的回执形式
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
  不变量：C 非空 ⇔ 带恢复标记且 P 非空。R7 N5：远端写入必须记录 blob——目标对一份报告给不出 `remote_blob` 时，该报告在任何发送
  之前以 `invalid_path` 永久失败（批量中只该成员失败），否则落地之后崩溃的写入无从找回、其文章归属会被 sweep 释放；不再有只查
  租约的发送路径（`owns_publish_records` 已删除）。**旧行**（legacy）= 带恢复标记而 P 为空：只由 migration 0011 产生（见下文）。
  C0 = claim 时的 C；**新记录** = C0 为空；**恢复中** = claim 时带恢复标记。**failed-unknown** = `state = 'failed'` 且带恢复标记：
  报告是否已在远端未知，它在选稿中继续持有快照的文章，直到下文的 settle 找到其报告、或运维以 `publish-audit` 判定。
  **未决写入**（R8 P4）= failed-unknown，或带恢复标记、lease 已过期（或无 lease）的 `stored_local`（尝试已死、或是再也不会被
  claim 的 `--force` 记录）：settle 与 `publish-audit` 处理的都是未决写入。
- **发送授权**：`LeaseGuard::confirm` 在每个改动分支的请求（单报告的 `PUT contents`、批量的 `PATCH ref`，422 重建后再问一次）之前、
  在该请求所依赖的读取之后被调用；幂等命中（单报告不发 PUT、批量不建 commit）时也在报告回执之前调用一次，回执未落库时这个 blob
  同样被核对。
  `authorize_remote_write` 在**一个**存储事务中：
  1. 本 worker 以 `stored_local` 持有全部成员（一条语句，按 lease owner、不看过期时间），否则 `LeaseLost`；
  2. 逐个成员：没有另一条记录占用其目的地（R5-5 的谓词，R8 P1），否则 `HeldBy`；然后把本次的 blob B 加入其 C（去重；超过 8 个 →
     `CandidatesFull`；B 必须是 40 位小写十六进制的 git blob id，R7），写恢复标记、P、`unverified_write_authorized_at`（R8 D1：只在 C
     由空变非空时写入，即当前集合的**首次**授权时刻，随 C 一同清空；settle 读 P 的提交历史以它为下界）与"写入意图已登记，是否发出与
     结果未知"的 `last_error`，保留 lease 与计数；后检查的成员看得到前面成员刚写入的记录；
  3. 除 `Authorized` 之外整个事务回滚。SQLite 先执行带守卫的 UPDATE 取得写锁（§2 freeze 的写先行约定）；PostgreSQL 先显式
     `READ COMMITTED`、`SET LOCAL synchronous_commit = on`（R8 P7，见下文"授权的持久性"），再按折叠后的目的地排序、逐个取事务级
     advisory lock：并发的两个授权串行，后者必然看到前者，同一条空路径只放行一个。
  **授权的持久性**（R8 P7，审查 #8）：授权提交之后才发送不可撤回的 GitHub 写入，因此提交返回时必须已持久。SQLite 写池的每条连接
  使用 WAL + `synchronous = FULL`：WAL 下的 `NORMAL` 在断电或系统崩溃后可以回退已经返回的提交（SQLite 文档 *PRAGMA synchronous*，
  <https://www.sqlite.org/pragma.html#pragma_synchronous>），回退后 GitHub 已有 X 而库内仍是没有 P / C 的 `stored_local`。代价是每次
  提交多一次 WAL fsync；本程序每次运行只有数百个小事务，可以忽略。PostgreSQL 在授权事务与本地提交事务（下文 B2）里
  `SET LOCAL synchronous_commit = on`，服务器、角色或会话把默认值设为 `off` 也不能削弱这两处。
  只有 `Authorized` 才计一次授权（R7 S-d：守卫记授权次数，`sent` = 至少一次）并发送；其余结果一律 `WriteNotConfirmed`、不发送，
  runtime 按授权结果释放：
  `LeaseLost` → 未发出的 deferred 释放（已被接手的记录 0 行）；`HeldBy` → R5-5 的路径占用释放；`CandidatesFull` → **计预算**的
  可重试释放并保留 C（事件 `error_kind = remote_candidates_full`；持久化的 kind 按最终 kind 规则为恢复标记），预算耗尽即成为
  failed-unknown，由 settle 查找、运维判定，不会不计预算地无限循环（A5）；存储错误 → 提交结果可能未知（PG），按未发出处理（新记录清空：
  B 没有发出，清掉一个可能已提交的 B 是安全的；恢复中的记录保留：多出的、未发出的 B 永远找不到，无害），可重试的 deferred、
  不可重试的计预算（不会不计预算地一直重复）。批量中，授权才发现的占用或满集合使本次整批不发送：被点名的成员按上述释放，
  其余成员按未发出释放（deferred）。
- **释放决定**（A5；`UnverifiedWriteUpdate` = `Keep | Remove(B) | Clear`；`sent` = 本次至少一个请求获授权）：

  | 情形 | C 的更新 |
  |---|---|
  | 未发出（任何错误：占用、授权失败、授权前超时、准备失败……），C0 为空 | `Clear` |
  | 未发出，C0 非空 | `Keep` |
  | 单报告路径：本次**恰好一次**获授权（R7 S-d），该 PUT 被明确拒绝（`is_definite_refusal`：4xx，含 409 / 422 / 429），且 B ∉ C0 | `Remove(B)` |
  | 其它已发出的情形（5xx、传输失败、超时、核对失败 / 未完成、B ∈ C0、批量的任何结果） | `Keep` |
  | `EarlierWriteUnverified`（恢复比对未出结论、R5-4 暂停）；R5-1 回执未落库 | `Keep` |

  批量从不 `Remove`：一次批量调用可能发出不止一个 `PATCH`（422 重建）。B ∈ C0 时不删：先前一次带同一 blob 的请求仍可能落地。
  **最终 kind 规则**：每一条释放 SQL（deferred、计预算、永久、耗尽 sweep）在更新之后 C 仍非空时持久化恢复标记，而不是真实 kind；
  事件里的 `error_kind` 仍是真实错误，另带 `recovery_mark_kept`。因此 C 非空的永久失败与预算耗尽都成为 **failed-unknown**，而不是
  普通 `failed`——这关闭了"写入之后、核对之前崩溃，预算已耗尽时 sweep 转 `failed`、释放归属"的旧残留。计预算与 deferred 的分类不变。
  C 被清空（`Clear`、删掉最后一个、阶段推进、settle）时授权时刻随之清空。
- **failed-unknown 的归属**（R7 L4，取代 A3）：failed-unknown 在新的发送或新的冻结可能复用其文章的每一处都是持有者——三条选稿
  SQL、freeze 事务内（取得文章锁之后）的冲突复查 `SELECT_ACTIVE_SNAPSHOT_OWNER_SQL`、以及每次发送之前的阶段归属检查
  `SELECT_SNAPSHOT_OWNERSHIP_CONFLICT_SQL`，都把持有条件写成 `state <> 'failed' OR last_error_kind = 'remote_write_unverified'`。
  freeze 内的复查关闭了"选稿之后、冻结之前另一条记录成为 failed-unknown"的竞态（审查 #1：两个新快照持有同一文章）。阶段归属检查的
  排序为：已发布者、failed-unknown、其余（同级按 id）——升级前已冻结、与被隔离记录共享文章的快照，在发送之前以不计预算的归属冲突
  释放（事件点名持有者），直到运维判定该持有者：缺失 → 快照照常发送；找到 → 已发布的持有者胜出，与任何已发布持有者相同。
  原 A3"只改选稿、不挡升级前已冻结的记录"的放行被撤销：那正是 DR2 #4 的重复入报。
- **settle（B1；R7 / R8 修订）**：分类的 freeze（`freeze_record`，claim 与选稿之前）在配置了带目标身份的远端目标时，先处理该分类
  在范围内的**未决写入**（failed-unknown，以及 lease 已过期的带标记 `stored_local`，R8 P4）。**范围**（R7 N4）：快照里至少有一篇文章
  的条目时间 `COALESCE(published_at, discovered_at)` 落在本次选稿的时间窗 `[now − candidate_window_hours, now]` 内（与选稿同一计算；
  窗口为 0 即不限），与 `report_date` 无关——`publish --date` 可以把今天的文章冻结进很早的日期。**settle 只判定"找到"**（R8 D1）：
  1. **有记录的写入**（P 与 C）、初始化为当前目标身份、不在限流等待中（`next_attempt_at` 已到），按 `updated_at`、`id` 升序，至多
     10 条，在远端 deadline（与远端阶段同一预算）内只读查找（R9 E3 的措辞）：先读一次 HEAD，P 在 HEAD 是普通文件、blob ∈ C → 找到
     （回执为 HEAD）；否则读自 HEAD 可达、触及 P、提交时间不早于"首次授权 − 1 天"（时钟余量；List commits 的 `since` 比较哪个日期，
     文档未说明）的提交，至多 10 个（多请求一个以判断是否截断），其中**任一**提交在 P 处显示候选 → 找到（回执为该提交：报告落地之后
     又被编辑或删除，审查 DR3 #2）；历史是否截断只在没有匹配时才有意义——前 10 个里的正匹配不因截断转人工。回执所指的提交一律经
     **同一个核对**（R9 Q3，审查 B3，`settle.rs` 的 `candidate_at`，`publish-audit --found` 也用它）：沿 Git Trees 走到 P，条目的 mode
     必须是 `100644` / `100755`（普通文件），blob 必须属于 C。Contents API 只用来缩小查找（每个提交一次读取；它把 symlink 解引用成目标
     文件的 blob），只有它显示候选的提交才走 Trees 核对，判定以 Trees 为准：历史里 P 是指向候选内容的 symlink 不算找到。
     - 找到 → 同一事务内转 `published_remote`、写回执（`remote_target`、`commit_sha`、`remote_published_at`），清恢复标记、P、C、
       授权时刻与 lease，晋升仍为 `ready_for_publish` 的文章（已 `published` 的跳过，不算冲突）；
     - 没有找到 → **不判定缺失**：failed-unknown 保持原样、继续持有文章，报告 `operator_required`（带 HEAD、是否截断与
       `publish-audit` 命令；截断时提示以 `--found <ID> --commit <SHA>` 指定更早的提交，R9 E2）；`stored_local` 记录留给其远端阶段或运维
       （报告 `unsettled`）。两者都只刷新 `updated_at`，下次让别的记录先试；
     - 核对出错或超时 → 记录不变，只刷新 `updated_at`；遇到**限流**（R7 S-b）→ 其重置时刻（钳制 1 h）写入该行的 `next_attempt_at`；
       本次**顶层运行**（同一个 `PublishFlow`：`publish-all` / `run` 的所有分类）不再向该目标发出 settle 请求（R8 P9），之后的记录与之后
       分类的记录都报告为 `skipped`；deadline 已到时剩余的记录不再尝试（`skipped`）。`next_attempt_at` 单调（R8 P9）：刷新取原值与新值
       中较晚者，不带重置时刻的刷新不缩短另一进程写下的等待。同一次顶层运行的**远端发送阶段**同样遵守这个冷却（R9 Q11）：等待未过时
       单条与批量发送都不 claim、不发送，记录原样留给之后的运行，结果为 `github_rate_limit`，每条记录一个 `publish_failed` 事件
       （`claimed = false`）。
     找到以 id、分类、未决写入谓词（`stored_local` 要求无有效 lease）为守卫，0 行即已被他人判定（`skipped`）。
  2. **旧行**（带恢复标记、P 为空，R7 L2）从不自动判定：每次 freeze 对范围内的**每一条**报告一次 `operator_required`（带按当前配置渲染
     的路径与 `publish-audit` 命令；R8 P10：按 id 分页，每次 freeze 至多 500 条，其余以一个带 `not_reported` 计数的事件报告），不读远端、
     不改记录，文章继续被持有，直到运维以 `publish-audit` 确认（见下文）。
  3. 初始化为其它目标身份（或没有远端目标）的记录报告为 `skipped`，不改动。
  4. 每条记录一个 `publish_settle` 事件：`outcome` 为 `found` / `unsettled` / `skipped` / `operator_required`，带 `state`、`reason`、
     `report_date`、`recorded_path` / `current_path`，找到时带回执。settle 的任何失败都不使该分类的发布失败。
  **缺失只由运维判定**（R8 D1，Develata 批准，取代 R7 N2 的静默期）：固定 HEAD 上看不到候选，既不能证明那次请求不会晚到（审查 #6：
  静默期内取得的阴性证据可以在期后才返回；配置变短的 lease 会追溯缩短旧写入的保护），也不能证明报告从未落地（DR3 #2：落地之后被
  编辑或删除的报告在 HEAD 同样看不到候选）。因此自动判定只接受正面证据（HEAD 或历史里出现候选）；其余一律交给 `publish-audit --absent`，
  由运维据提交历史与文件内容判断。可证明的部分：本客户端在远端 deadline（lease 的 80%）时丢弃请求的 future（`tokio::time::timeout_at`，
  停止等待；连接是否随之关闭未证明），GitHub 文档所述服务端对 REST 请求的处理时限为 10 秒（*Troubleshooting the REST API* — *Timeouts*，
  <https://docs.github.com/en/rest/using-the-rest-api/troubleshooting-the-rest-api#timeouts>，2026-11-25 核对；GitHub 保留调整的权利）；
  二者都不给出"从授权到 GitHub 收到请求"的上界，所以不再据此自动释放。
  **同一天的空档（2026-11-24，接受）**：settle 只在 freeze 时运行。一份在当天远端阶段才成为 failed-unknown 的记录，当天不会再有
  它那个分类的 freeze（同一幂等键的重跑返回同一记录），其文章在下一个日期的 freeze 选稿之前被查找——与普通 `failed` 记录的文章
  要到下一次 freeze 才被选中相同。
  **settle 够不到的行**：目标身份已变、只本地发布的分类或运行（没有远端目标）、所有旧行，以及所有没有找到的有记录写入，继续持有其
  文章，直到运维以 `publish-audit` 判定；快照没有落在时间窗内的行无害（时间窗本就选不到其文章）。
- **运维确认：`publish-audit`**（R7 L3，取代 A2；R8 P4 / P5 / P6、R9 修订）。`rss-ai-news [--category K] publish-audit`（无参数的列出
  只读打开存储：不迁移、不轮换配置，R9 Q10；`--found` / `--absent` 走正常的写入打开与迁移）：
  - 无参数：只读列出未决写入（旧行、有记录的行、lease 已过期的 `stored_local`），每条显示 id、分类、状态、报告日期、`last_error`、
    记录的 P / C 与首次授权时刻（或 "none (legacy)"）、按当前配置渲染的最终路径。证据（R8 P6）：每次调用只读一次配置目标的 HEAD，
    所有读取固定在该提交上，每一项都标出目的地、路径与提交：当前渲染路径与记录的 P 各自的树条目（经 Git Trees API 按 mode 区分普通
    文件 `100644` / `100755`、symlink `120000`、submodule `160000`、目录；截断的列表里找不到条目是错误，不是"缺失"）、有候选的行该文件
    是否属于 C、两条路径各自的提交历史（至多 10 个，当前渲染路径的历史也列出，L3 的要求），以及候选在何处被看到（HEAD 或历史中的
    提交）。证据错误按记录显示，不致命；读取失败的条目显示为 `unknown`（could not check），不显示为 `absent`，候选查找失败显示为
    `candidate seen: unknown`（JSON `candidate_unknown = true`），与"没有看到候选"区分（R9 Q10）。R10-4（F4 c）：有候选的记录，候选
    状态一开始就是 unknown，只有查找完成后才成为"看到"或"没有看到"；HEAD 或目标读不到、查找从未运行时，pretty（`candidate seen:
    unknown (could not check)`）、JSON（`candidate_unknown = true`、`candidate_status = "unknown"`）与随判定保存的证据摘要（"candidate
    unknown (not checked)"）都说 unknown，不再说"没有看到"（`a_candidate_not_looked_for_is_unknown`）。R11-3：在读取任何东西之前就被
    拒绝的确认（不规范的 `--path`、有候选的记录给了另一个 `--path`、错误的 `--commit`、有记录写入时的 `--target`）显示的记录同样是
    unknown，不再是 `no` / `not_seen`（`a_refusal_before_any_read_shows_the_candidates_as_unknown`）。
  - `--found <ID> [--path <P>] [--target <owner/repo:branch>] [--commit <SHA>]`：确认报告已落地。所有参数在读取任何东西之前检查
    （R9 Q2，审查 B2 = dry run #6）：手写的 `--path` 必须是规范的仓库路径（无空段、`.`、`..`，无首尾 `/`；`out//day.md` 与
    `out/day.md` 读同一个树条目，却会以另一个键加锁、写回执），`--commit` 必须是 40 位小写十六进制。系统自己构造的路径本就规范：
    发送记录的 P、settle 读取的 P、回执里的路径都出自 `join_path`，它拒绝不规范的结果，所以它们与手写路径同一拼写。
    - **有候选的记录**（R9 E2 / Q2 / Q3，审查 B4 = dry run #5）：绑定于记录的目标与 P——`--path` 只能省略或等于 P，`--target` 拒绝
      （仅限旧行）。回执所指的提交：不带 `--commit` 时，固定的 HEAD 上 P 通过核对即为 HEAD，否则取 P 的历史（与 settle 同一读取：
      首次授权 − 1 天以来、至多 10 个）中第一个通过核对的提交——P 在 HEAD 已被删除时同样适用；带 `--commit <H>` 时只核对 H（不读
      历史；用于更早的落地，即历史被截断时）。核对即 settle 的 `candidate_at`：H 处 P 的 Trees 条目是普通文件（`100644` /
      `100755`）、blob ∈ C；不通过即拒绝（P 处是别的普通文件 → `NotACandidate`；不是普通文件或不存在 → `NoFile`）。配置的目标必须
      是该记录初始化时的目标。
    - **旧行**：路径默认取当前渲染路径（或 `--path`）；该路径在固定的 HEAD（或 `--commit`）上必须是**普通文件**的树条目，否则拒绝
      （不接受 symlink 与 submodule：Contents API 会把指向普通文件的 symlink 解引用成目标文件）；不比内容。不带 `--target` 时配置的
      目标必须是该记录初始化时的目标。**`--target`**（R8 P5，审查 #4，仅限旧行）：v0.10.4 的报告实际落在另一仓库 / 分支（同幂等键
      重跑时远端阶段用的是当次配置的目标）时，用配置的 token、同一前缀设置，对该目的地只读核对（`--commit` 指定核对的提交，否则取其
      HEAD；`--target` 等于配置的目标时沿用本次调用固定的那个 HEAD，不再读第二次，R9 Q10；不核对该提交是否在该分支上）；占用复查在
      **该**目的地的锁下进行，回执为该目的地的回执，`last_error` 另记原初始化身份，事件另带 `initialised_for` / `destination` / `path`
      / `commit_sha`。
    随后在一个事务里（PostgreSQL 取与发送授权同一把目的地 advisory lock；SQLite 先写取得写锁）复查占用：另一条记录在该（折叠后的）
    目的地未决、或另一分类已发布于此 → 拒绝并点名（审查 #5、R8 P1）；否则记为 `published_remote`，只晋升仍为 `ready_for_publish` 的
    快照文章。之后它本身就是该目的地的持有者。
  - `--absent <ID>`：释放其文章：`failed`、`remote_write_absent`、清 P、C、授权时刻与 lease；`stored_local` 记录随之成为终态 `failed`，
    不会再被发送（R8 P4，给 P1 下自己挡住同分类的旧 `--force` 记录一个出口）。明确的 id 即确认，无需另加确认旗标。
  - **证据的版本**（R9 Q1，审查 B1 = dry run #2）：检查与取证时记下记录的行版本（`updated_at` 与 `attempt_count` /
    `stage_attempt_count`；claim、发送授权、释放都会改 `updated_at`，claim 还改计数）。最终的 UPDATE（found 与 absent，两方言）比较它：
    SQLite 比较存储的文本，PostgreSQL 比较固定的 UTC 渲染（`to_char(updated_at AT TIME ZONE 'UTC', …US)`，与会话时区无关）。取证之后
    记录被 claim、以同一 blob 再次授权、回执丢失再释放 → 版本不同，写不进，拒绝为 `Stale`（"changed after its evidence was
    gathered … re-run"）：基于旧证据的判定不能落在新的发送之上。
  - **判定带着证据**（R9 Q10）：found 与 absent 都在改变状态的同一条 UPDATE 里把最小的证据摘要写入 `last_error`：固定的 HEAD（或回执
    提交与 blob）、各路径在 HEAD 的条目（读取失败为 "could not check"）、记录的 P、C、候选是否被看到（或查找失败）、判定与行版本。
    确认事件另带 `row_version`。
  - **先看证据，后写入**（R8 P6）：确认分两步——检查与取证（不写），然后记录。pretty 输出在记录之前打印并 flush 该记录的证据与
    "about to record: …"，写 stdout 失败即中止、什么都不写；JSON 输出保持单个最终文档，证据在其中（`summary.records[]`），记录之前
    不输出任何内容。runbook 按"先无参数列出、审阅，再逐条确认"两次调用。
  - **分类绑定**（R8 P6，审查 #7）：带 `--category` 时，`--found` / `--absent` 对其它分类的记录拒绝；最终的 SQL 守卫同样比较分类
    （`$n IS NULL OR category_key = $n`），检查与写入之间记录换了分类也写不进。
  - 拒绝时什么都不写，退出码 1（`publish_audit_refused`）；确认写一个 `publish_settle` 事件（`confirmed_by = publish-audit`）。
    `--found` 与 `--absent` 互斥，`--path` 只与 `--found` 同用，`--target` 需 `--found` 与 `--path`，`--commit` 需 `--found`（R9 E2；
    此前需 `--target`）。旧行的报告是否就是那份文件只有运维能据证据判断；命令不比内容。
- **批量的原子性**：`PublishTarget::batch_is_atomic()`（默认 `false`；GitHub 为 `true`：一个 commit、一次快进 ref 更新，全有或全无）。
  批量的释放规则（从不 `Remove`、所有成员同一结论）只对原子目标成立；非原子目标的批量由 runtime 逐个成员走单报告路径发布：
  每个成员各自的结果与释放、单报告的 `Remove` 规则，没有批次 commit。这也替代了"默认 `publish_many` 丢逐项回执"的旧残留。
- **migration 0011**（未发布，2026-11-25 R7 原地修订；up 钉内容哈希，两方言只在新列的类型上不同）：列改名（存量的单个 blob 成为
  一元集合）；新列 `unverified_write_authorized_at`（SQLite `TEXT` / PG `TIMESTAMPTZ`；R8 D1：当前集合的首次授权时刻），已有记录写入的
  行以 `COALESCE(local_stored_at, updated_at)` 回填（它是 settle 读历史的下界，所以取早于所有远端尝试的本地落盘时刻）；新列
  `local_pending_rename`（`TEXT`，R8 D2，见下文 B2）。
  **旧行隔离**（R7 L1，审查 #2 / DR2 #1 #3）：旧代码不记录写入的路径与 blob，且每次释放都覆盖上一个错误，因此它留下的行不能证明
  其远端尝试都没有落地（例如第 4 次 PUT 超时、第 5 次 401 覆盖了那个 kind）。凡可能进入过远端阶段、没有回执的远端模式记录一律隔离为
  failed-unknown、P 为空（即旧行）：
  (a) `stored_local`、带恢复标记、P 为空 → `failed`、清 lease、保留标记；
  (b) `failed`、`local_stored_at` 非空、有 `remote_target`、`remote_published_at` 为空，不论最后的 kind（只排除新代码已判定的
  `remote_write_absent` 与已带标记的行）→ 恢复标记，`last_error` 前缀 `outcome unknown after upgrade (was <旧 kind>): `；
  (c) `stored_local`、有 `remote_target`、P 为空，不论 kind 与 lease（包括旧 sweep 从未处理的过期 lease）→ `failed`、恢复标记、清
  lease，`last_error` 前缀 `quarantined at upgrade (was stored_local/<kind>): `。
  占用谓词不含 P 为空的分支，旧行不占用任何目的地。down 删除两个新列、把列名改回、只保留集合的**末项**（按首次授权的顺序：依次
  授权 A、B、A 存为 `A,B`，保留 B）；数据部分不还原，待改名的本地文件被遗忘（有损，已在 down 文件中注明）。

**B2 本地路径跨日期冲突（2026-11-24；Develata 批准；R8 D2 修订，取代 R7 N3 的写前预约）**：validate-config 与 publish-all 的碰撞
检查只按一个日期渲染（plan/04 §4.1.1），`{MM}/{DD}` 与 `{DD}/{MM}` 这样的模板会在不同日期把两个分类映射到同一文件。store_local 的
顺序（R8 D2，Develata 批准）：**临时文件 → 一个数据库事务 → 改名**。
1. 报告写入目标目录内的新临时文件（`LocalFsTarget::stage_local`：与目标同一目录、0600 创建、写入并 fsync，再 fsync 该目录与为它
   新建的每一级目录，使提交之后的崩溃不会丢掉这个临时文件；任何一步失败即返回错误，不提交，R9 Q5，审查 B5 = dry run #8），目标路径
   不动。临时文件在提交之前一直是 0600（R9 Q9：最终权限在改名之前才设）；文件名带报告内容的 git blob id
   （`.rss-ai-news.<blob>.<pid>.<ns>.<n>.tmp`，R9 Q5），用来在临时文件不见时判断目标路径上是否就是提交的内容；
2. 一个事务（`commit_local_store`）：查询另一个分类、`local_path` 相同的记录（任何状态，取 id 最小者；按存储的拼写比较，即
   `local_output_dir` 与相对路径的拼接，不规范化），有则回滚；否则以 owner 与 `rendered` 为守卫推进记录（本地发布 → `published_local`
   并晋升文章；远端模式 → `stored_local`），写入 `local_path` 与 `local_pending_rename`（临时文件的路径）。SQLite 先执行推进 UPDATE 取得
   写锁；PostgreSQL 先 `READ COMMITTED`、`SET LOCAL synchronous_commit = on`、取该路径的事务级 advisory lock，两个分类并发提交同一路径
   因此串行。`local_stored_at` 在这个事务里、上述写锁 / advisory lock 取得之后取时赋值（R9 Q7，审查 B7；R10-1：提交时刻在锁之后才取，
   不取调用方 claim 之前的时钟；R11-6 的准确说法：取样在取得该路径的锁之后、晋升文章之前，lease 从这次取样起算）：PostgreSQL 为 max(提交时刻, 同一路径其它记录最晚的 `local_stored_at` + 1 ms)（`timestamptz` 保留
   微秒）。SQLite 按它自己比较时的量化取值（R10-1，第 5 轮审查 BLOCKER 1）：`julianday` 只保留整毫秒——小数部分四舍五入到毫秒、
   且上限为 .999，所以 R9 的 max(提交时刻, 最晚 + 1 ms) 在秒末会与上一次存储同值（例如 .998800 + 1 ms = .999800，二者都读作 .999），
   列表随之按 id 判定、把最后提交者标为 `superseded`，maintenance 删掉它的临时文件。现在在同一事务里以 `julianday` 读出同一路径其它
   记录最晚的时刻（整数儒略日毫秒），存 max(提交时刻截到整毫秒, 最晚 + 1 ms)，且只存整毫秒的值（`julianday` 原样读回），因此新提交
   在 SQLite 的量化下严格晚于该路径之前的任何存储，不论旧值带几位小数（覆盖秒、分、时、日、年末、.xxx5–.xxx9、≥ .9995、R9 之前的
   微秒值与时钟早于旧值的情形：`the_last_local_commit_wins_whatever_the_stored_digits`，PostgreSQL 同名 `pg_…`）。所以同一路径上
   `local_stored_at` 的顺序就是提交的顺序，`superseded` 与 maintenance 的"超过一个 lease"都从提交时刻起算；
3. 提交之后把临时文件改为最终权限（已有文件的权限，否则按目录的默认创建权限）、改名到目标路径、fsync 目录，再清空
   `local_pending_rename`；改名或目录 fsync 失败 → 保留 `local_pending_rename`（R9 Q5）。
提交之前崩溃：目标路径上没有本次的报告、文章未发布，不会重复（审查 #2 / #3、DR3 #3 的反例因此不再可能）；路径也没有被持有（没有写下
任何东西），同一记录改用别的路径重试同样无害，所以写前预约是多余的，已删除（`reserve_local_path`），也不需要 `local_path_changed`。
提交之后、改名之前崩溃，或改名失败：记录已推进、文章已晋升，目标路径上可能还是旧文件或没有文件；`publish_local_rename_pending` 事件
报告改名失败。之后每次运行的 maintenance（`run_publish_maintenance`）处理提交已超过一个发布 lease 的待改名记录：临时文件仍在 → 改名
就位（就是那次提交的内容，不需重渲染）；已有更晚提交的记录登记了同一路径（`superseded`，按提交顺序，R9 Q7）→ 丢弃临时文件、不覆盖
更新的报告；临时文件已不在 → 目标文件的 git blob id 等于临时文件名里的 id（先前的改名已完成）才 fsync 目录、清标记；否则保留标记、
报告 `publish_local_file_missing`（R9 Q5）；配置未变时，`rebuild-report --publish-id <id> --to-registered-path`（R21-2；此前为
`--output <P>`）写回的就是提交的字节，下一次
maintenance 随之清标记（`a_missing_report_rebuilt_in_place_clears_its_pending_rename`）。每次至多取 500
条，单条失败不中断其余（R9 Q8：此前每次 20 条，20 条永久失败会饿死第 21 条）；超过时以一个 `publish_local_rename_pending` 事件报告
未处理的条数（`not_processed`）。maintenance 在每个阶段入口运行，`publish` / `publish-all` 还在 init 与终态短路之前先运行一次（R9 Q6，
审查 B6 = dry run #7：当天重跑一条已终态的记录不进入任何阶段，此前因此永远不改名）。
R10-2（第 5 轮审查 BLOCKER 4）：只有"不存在"（`NotFound`）才算临时文件已不在；查看临时文件的其它任何错误都是错误——保留标记、报告
`publish_local_rename_pending`、继续处理下一条（此前一律当作"已不在"，而 e32581d 上 P 处的内容若恰好相同就清掉标记）。核对 P 时
以 `O_NONBLOCK` 只读打开（从不创建），再按打开的描述符 `fstat`，只接受普通文件：FIFO（无写入者时打开就会一直等、有空闲写入者时读取
会一直等）、设备、socket（根本打不开）都按 `Missing` 处理——保留标记、报告 `publish_local_file_missing`；此前 `fs::read` 遇到 FIFO
会永远阻塞，每个分类的每个发布入口都卡住（`special_files_at_the_report_path_do_not_hang_the_maintenance`）。内容相同
（`AlreadyInPlace`）时先 `sync_all` P 的数据（只在 Unix 上，R11-2），再 fsync 目录、清标记：R11-5 之前 `rebuild-report --output` 用
`std::fs::write` 写入，从不 sync。
R10-3（F2）：`rss-ai-news publish-maintenance` 只运行这一套 maintenance（回收过期 lease、终结耗尽的记录、完成待改名的本地报告，与阶段
入口同一套改名、最终权限、fsync 与内容核对），只接受全局 flag，以写入方式打开存储、只处理本地文件；之后列出**所有**仍有
`local_pending_rename` 的记录（不论多久之前提交），有任何一条即 exit 1，每条带原因：`within_lease`（提交不到一个发布 lease，未处理）、
`not_taken`（超出一次 500 条）、`report_missing`（附 `rebuild-report --publish-id <id> --to-registered-path`，R21-3 起只有记录
id、没有路径；R20-3 时为 `--output '<P>'`）、`failed`（附错误）。回滚
（runbook 由实现者 B 维护）先停掉所有写入者、等满一个 lease，再运行它，exit 0 之后才导出；导出在仍有待改名记录时失败关闭，由导出
自己计算 `superseded` 与生成 `rollback-files.sh` 的做法撤销（F2）。
R11-1（第 6 轮两份报告的 BLOCKER 1）：改名的目标是临时文件所在目录里 `local_path` 的文件名——暂存时该目录已规范化，而 `local_path`
保留配置里的写法。暂存之后、改名之前若路径上的链接被改指向（暂存时 `output/AI → v1`，回滚时 `→ v2`），改名会落到 `v1`、返回
`Renamed` 并清标记，P（经 `v2`）仍是旧报告；临时文件已不在时，在 `v1` 里看到提交的字节同样会清标记，回滚导出随之放行。现在两条分支
（改名、临时文件已不在的内容核对）之前都先把 `local_path` 的父目录按当前状态规范化（相对路径按工作目录，与暂存时相同），与临时文件
目录的规范形式比较：不同、或任一方解析不出，都是错误（`invalid path: the report path <P> now resolves to the directory <当前>, not
<暂存> where its report was staged (a link on the way was changed, or the working directory <cwd> is not the one it was staged from);
nothing was renamed`），不改名、保留标记，`publish-maintenance` 以 `failed` 列出并 exit 1；链接改回之后照常完成
（`publish_maintenance_refuses_a_report_path_whose_link_was_repointed`、`publish_maintenance_refuses_a_repointed_link_with_the_temp_gone`）。
核查结论：暂存时的临时文件目录相对链接与 `.` 段是规范的（`resolve_dir_under_root` 从规范化的输出根逐段拼接、只对链接取规范路径），
但普通目录保留配置里的拼写；大小写不敏感的卷上 `fs::canonicalize` 给出磁盘上的拼写，所以比较的是两边的规范形式
（`a_report_directory_spelled_in_another_case_is_the_same_directory`）。
（J2 注记，2026-11-27：上文"链接改回之后照常完成"只描述代码的行为。回滚 runbook 不再为这两类情形改指链接，也不重建报告——
"now resolves to the directory …"与暂存目录"cannot be resolved"都停在第 3 步，等人工处理，见下文 J2。）
R11-2（第 6 轮，Windows 上的 BLOCKER）：`AlreadyInPlace` 分支对 P 的 `sync_all` 只在 Unix 上做；Windows 的 `FlushFileBuffers` 要求可写
句柄，而这里是只读句柄，同步失败会让已经就位的报告永远清不掉标记。Windows 上回到 e32581d 的行为（不 sync P 的数据，见残留）。
R11-4（R10-3 的部分修复）：`publish-maintenance` 的最终清单不再借用 `LIST_PENDING_RENAMES`（它过滤 `local_path` 为空的行、读不出
`local_stored_at` 的行，并以 `9999-12-31T00:00` 为界），改用每种方言一条只按 `local_pending_rename IS NOT NULL` 筛选的查询：没有
`local_path`、`local_stored_at` 为空或读不出的行列为 `failed` 并写明缺什么；之后提交的仍是 `within_lease`；处理本身仍是每次 500 条
（`publish_maintenance_lists_every_pending_rename`）。
R11-5（第 6 轮 dry run BLOCKER 2，PRE_EXISTING_R9；兼补 G2 的持久性）：`rebuild-report --output P` 原子写入：P 已存在而不是普通
文件（symlink、FIFO、socket、设备、目录）时，按 `symlink_metadata` 拒绝，exit 1，什么都不写，也从不打开 P；否则调用发布写本地报告的
同一套步骤（`rss_ai_news_publish::replace_file_atomically`：同目录 `create_new` 0600 临时文件、fsync、按被替换文件或目录默认的权限设为
最终权限、改名覆盖、fsync 目录）。此前 `std::fs::write` 会穿过 P 处的链接写到目标文件、在无读者的 FIFO 上永远阻塞、原地截断且从不
sync（`rebuild_report_refuses_an_output_that_is_a_symlink`、`rebuild_report_refuses_an_output_that_is_a_fifo`、
`rebuild_report_replaces_a_regular_output_atomically_keeping_its_mode`）。
R12-1（I1，第 7 轮代码审查 BLOCKER）：替换（发布写本地报告与 `rebuild-report --output` 共用的 `commit_temp`）会丢掉 P 的扩展 ACL——
新 inode 只得到权限位，例如 `u:alice:r--` 消失、`g::---` 被 `m::r--` 换成组可读，读权限可能变宽（v0.10.4 原地写入，ACL 随 inode 保留；
发布自 B6 起即改名替换）。现在 Linux 上，P 作为普通文件存在时（`existing_permissions` 返回 `Some` 的分支），设好权限之后、改名之前，
以 `getxattr`（跟随链接，不打开 P）读出 P 的 `system.posix_acl_access`，以 `setxattr` 写到临时文件上（权限之后设，掩码与组位一致）。
没有 ACL（`ENODATA`）或文件系统不支持（`ENOTSUP`）= 无需复制；其它任何错误（读或写）都报错、不改名，临时文件由调用方删除，消息写明
P 与 errno（`local IO failure: cannot read the access ACL of <P>: …` / `cannot copy the access ACL of <P>: …`）；大小在探测与读取之间
变化（`ERANGE`）时有限次重试（`a_report_replaced_by_a_publish_keeps_its_access_acl`、`a_report_replaced_atomically_keeps_its_access_acl`、
`a_report_without_an_acl_gets_none`，只在 Linux 上编译运行）。R13-1 取代了这里的复制条件与顺序（复制在 chmod 之后、不核对属主
与属组），见下；"临时文件由调用方删除"只对 `rebuild-report --output` 与不分步的本地写入（`LocalFsTarget::publish`）成立，分步发布（store_local
与 maintenance 的 `commit_staged_local`）在改名失败时保留临时文件与标记。
R12-2（I3，第 7 轮两份报告的部分修复）：待改名的处理列表与计数（两种方言）排除 `local_stored_at` 为空的行：它与同一路径其它存储的先后
未知，从不会被判 `superseded`，此前处理会把它的临时文件改名盖过 P 上更新的报告、清掉标记，最终清单也就看不到它。唯一写标记的
`COMMIT_LOCAL_STORE_SQL` 在同一条 UPDATE 里写提交时刻，空值只可能来自手工修改；最终清单不变，照旧列为 `failed`
（`publish_maintenance_does_not_rename_a_store_without_a_commit_time`，storage：`a_pending_rename_without_a_commit_time_is_not_due`，
PG 同名 `pg_…`）。
R13-1（J1，第 8 轮代码审查的两项 BLOCKER 与 dry run 的 BLOCKER）：R12-1 无条件复制会改变谁能读：P 属组 G1、写入者属组 G2
时，复制来的 `group::r--` 在新文件上指 G2，G2 的成员得到读权，而 ACL 字节与 `0640` 都与旧 P 相同；属主不同时 `user::` 同理；P 是
指向 Q 的链接时，Q 的 ACL 被装到 P 处新的普通文件上（可能在更开放的目录里）；且复制在 chmod 之后，ACL 失败时分步发布保留的临时
文件已是最终权限（例如 `0640`，或放开了继承的掩码）。现在 Linux 上替换（`existing_permissions` 返回 `Some`）时，在 chmod 之前、
临时文件仍为 0600 时处理访问 ACL（`settle_access_acl`）：
- 读 P 的 `system.posix_acl_access`（`getxattr`，跟随链接，不打开 P）。大小在探测与读取之间变化（`ERANGE`）时最多试 4 次，用尽时
  报最后一次的 `ERANGE`（不再是没有 errno 的自造消息）。
- P 有 ACL：只在 P 按 `lstat` 是普通文件、且 P（跟随链接）的 uid 与 gid 都等于临时文件的 uid 与 gid（写入者；setgid 目录里的
  临时文件取目录的属组）时，以 `setxattr` 装到临时文件上（同时设好权限位）。否则拒绝、不改名，P 保持原样并保留它的 ACL：
  `local IO failure: cannot keep the access ACL of <P>: <不符之处>; <P> keeps its ACL and is left as it is`。不符之处按顺序列出、
  以 `, ` 连接：`it is a symbolic link`（P 处既不是链接也不是普通文件时为 `it is not a regular file`）、`owner <P 的 uid> ≠ <写入者
  uid>`、`group <P 的 gid> ≠ <写入者 gid>`；P 是链接时属主与属组取链接目标的。
- P 没有 ACL（`ENODATA`）：以 `removexattr` 移除临时文件从目录默认 ACL 继承的访问 ACL（`ENODATA`、`ENOTSUP` 视为无事），P 的
  权限位就是全部权限。这关闭了既有的放宽：P 只有权限位、目录之后才加了带具名项的默认 ACL 时，chmod 曾放开继承来的掩码。
  `ENODATA` 也可能表示该属性对调用者不可见（getxattr(2)），此时同样按没有 ACL 处理（见残留）。
- 文件系统不支持 ACL（`ENOTSUP`）：不处理 ACL，chmod 照常。
- 之后 chmod 到 P 的权限（ACL 已装上时与之一致），改名，fsync 目录。

其它失败都报错、不改名，消息写明 P（或临时文件）与 errno：`cannot read the access ACL of <P>: …`、`cannot copy the access ACL of
<P>: …`、`cannot read the owner of <路径>: …`、`cannot remove the access ACL the temp file <T> inherited (it replaces <P>, which has
none): …`。拒绝与失败都发生在 chmod 之前：分步发布保留的临时文件仍为 0600（继承的掩码不给具名项任何权限），标记保留，下一次运行
再遇到同样的拒绝，直到运维处理 P（runbook 由实现者 B 维护）；`rebuild-report --output`（exit 1）与不分步的本地写入删除临时文件。新报告（没有 P）不变：
目录默认的创建权限，并继承默认 ACL。测试只在 Linux 上编译运行；改属主、属组的用例需要 root，否则跳过：
`a_report_whose_group_differs_is_not_replaced`、`a_report_whose_owner_differs_is_not_replaced`、
`a_link_to_a_report_with_an_acl_is_not_replaced`、`a_link_to_a_report_without_an_acl_is_not_replaced`（R15-4 起两者都是末级链接的
拒绝）、
`a_report_without_an_acl_does_not_inherit_one`、`a_refused_commit_keeps_the_staged_temp_private`、
`a_size_that_keeps_changing_keeps_the_last_errno`；经 runtime 的真实暂存路径：`a_refused_acl_copy_keeps_the_mark_and_the_temp_private`。
R14-1 取代了上面按路径的调用与顺序（第 9 轮的五项 BLOCKER 都出自这两点），J1 的判定不变，见下。
R14-1（第 9 轮代码审查的五项 BLOCKER K-a … K-e，dry run 的 BLOCKER 同 K-c；在 J1 之内修正实现，没有新决定）：R13-1 按路径操作临时
文件 T、顺序也不对。K-a：P 是指向无 ACL 的 Q 的链接、P 的目录有 `group::---` 的默认 ACL 时，移除 T 继承的 ACL 让组权限位放进了原本
不能搜索 Q 所在目录的读者（489cf90 保留继承的 ACL）。K-b：T 的路径被换成指向 Q 的链接时，`removexattr(T)` 跟随链接删掉了 Q 的
ACL（chmod 也跟随它）。K-c：上一次尝试留下的 T 可能已有最终权限与 ACL，拒绝在收紧之前返回，T 保持可读；先移除 ACL 再 chmod 之间，
旧掩码短暂成为组读权。K-d：权限位在 ACL 之前读取，两次读取之间一次合法的 ACL 修改之后，最后的 chmod 用旧权限位重新放开了掩码。
K-e：ACL 装上之后 chmod 失败（例如系统调用过滤返回 `EPERM`），T 带着放开的 ACL 留下。现在 Linux 上 `commit_temp` 经 T 的一个描述符、
按固定顺序处理（`prepare_temp_blocking`）：
1. T 必须是普通文件：打开之前先 `lstat`（此时在那里的设备节点不会被打开；`lstat` 与打开之间才换上的仍会被打开），再以 `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` 打开、对描述符
   `fstat` 再核对一次；否则拒绝，写明 T，T 保持原样，标记保留：`local IO failure: the temp file <T> is <a symbolic link | a FIFO |
   a socket | a device | a directory | a special file>, not a regular file; it is left as it is and nothing was renamed`（K-b）。
2. 先 `fchmod(0600)`（K-c）；失败：`cannot make the temp file <T> private (mode 600): <errno>; its permissions are not confirmed and
   nothing was renamed`。
3. 新报告：`fchmod` 到目录默认的创建权限。
4. 替换 P：`lstat(P)`、P 的访问 ACL（`getxattr`，跟随链接）、`stat(P)`：
   - P 有 ACL：J1 的条件，与描述符的 `fstat` 比较属主与属组（拒绝消息不变）；之后 `fsetxattr` 装到 T 上，这是对 T 的**最后一次**
     权限修改，之后不再 chmod（K-d、K-e）。P 的 setuid / setgid / sticky 位在这一分支不带过来（见残留）。
   - P 没有 ACL（`ENODATA`）且 P 是链接：不移除，T 保留继承的默认 ACL，`fchmod` 到链接目标的权限，与 489cf90 相同（K-a）。
   - P 没有 ACL 且是普通文件：`fremovexattr`（`ENODATA`、`ENOTSUP` 视为无事；T 此时为 0600，没有窗口），再 `fchmod` 到 P 的权限。
   - `ENOTSUP`：不处理 ACL，`fchmod` 到 P 的权限。
5. 关闭描述符，改名，fsync 目录。

最后一步 `fchmod` 失败：`cannot set the mode <八进制> on the temp file <T>: <errno>`；打开、`fstat` 失败：`cannot open the temp file <T>:
…`、`cannot read the owner of the temp file <T>: …`；其余消息同 R13-1。所以收紧成功之后的任何拒绝或 ACL 失败，T 都是 0600；T 不是普通文件、打开或 `fstat`
失败、收紧本身失败时，T 保持原样（权限未确认）；只有 ACL 已装上（或权限已设好）之后改名本身失败，T 才带着 P 的权限留下。
重用的 T（P 是没有 ACL 的链接时）保留它已有的访问 ACL：可能是继承的默认 ACL，也可能是上一次尝试装上的 ACL。其它 Unix 仍按路径 chmod（不变）。测试（Linux，改属主、属组与切换用户
读取的需 root）：`a_link_to_a_report_without_an_acl_keeps_the_inherited_acl`（K-a，以文件属组里的另一个 uid 实际读取；R15-4 之后
链接 P 一律被拒，该用例与它保留继承 ACL 的分支一并删除）、
`a_temp_that_is_not_a_regular_file_is_refused`（K-b：链接与 FIFO）、`a_reused_temp_is_made_private_before_a_refusal`（K-c，同一 T 两次
提交：第一次 P 处是目录、改名失败，T 留在默认创建权限 `0640`、继承的具名项有效；第二次被拒）、`an_installed_acl_is_the_last_permission_change`（K-d / K-e：同一 inode 上的过时权限位无法确定性地构造；
以 P 的 setgid 位观察"装 ACL 之后没有 chmod"——只有 chmod 会带上它），runtime 经 maintenance：
`a_temp_replaced_by_a_link_keeps_its_mark_and_the_link_target`。
R15（L1，第 10 轮代码审查的四项与 dry run 的五项 BLOCKER，去重后五项，其中 (4) 按 L1 列为残留）：
- R15-4，(1)：P 是指向无 ACL 的 Q 的链接时，R14-1 保留临时文件 T 继承（或上一次尝试装上）的具名项，再按 Q 的权限位打开掩码，
  具名读者因此多出来。现在发布在**所有平台**上一律拒绝替换末级符号链接：暂存时（`stage`，任何东西写入或提交之前）
  `invalid path: the report path <P> is a symbolic link; replace or remove it by hand`，记录以 `invalid_path` 失败、不提交；暂存之后
  P 才变成链接时，提交（`commit_temp`）以同一条消息拒绝、保留标记。R14-1 里"链接 P、没有 ACL、不移除"的分支与 J1 拒绝里
  `it is a symbolic link` 一项随之删除。路径途中的目录链接照旧（`resolve_dir_under_root`；I2 / J2 不变）。
- R15-3，(2)：P 的 ACL 读两次（A1、`lstat(P)`、A2），两次的有无或字节不同即拒绝：`local IO failure: the access ACL of <P> changed
  while it was read; nothing was renamed`，标记保留、下次重试。（"无 ACL"与随后读到的权限位来自两个时刻时，组权限位可能其实是另一
  份 ACL 的掩码。）
- R15-1，(3)：T 在描述符 `fstat` 之后、任何权限写入与加锁之前，`st_nlink` 必须是 1；否则 `local IO failure: the temp file <T> has
  <n> links, not 1 (another name of the same file exists); nothing was renamed`。此前对另一份报告 Q 的硬链接 T 会先被 `fchmod(0600)`，
  拒绝时 Q 已失去读者。
- R15-2，(5)：两个 maintenance 选中同一标记时，后者的描述符可能在前者改名之后收紧已经就位的 P（`0600`、标记已清）。现在 T 的描述符
  取 `flock(LOCK_EX)`（阻塞），一直持有到改名之后；取得锁后 `lstat(T)` 的设备号与 inode 必须等于描述符的 `fstat`，否则（T 已不在或
  是另一个 inode）什么权限都不动，按临时文件已不在处理（`in_place_or_missing`：P 是提交的内容 → `AlreadyInPlace`，否则 `Missing`）。
  不分步的写入与 `rebuild-report` 的 T 只有自己用，锁无竞争；自己的 T 不见时报 `the temp file <T> disappeared before its rename;
  nothing was renamed`。加锁失败：`cannot lock the temp file <T>: <errno>; nothing was renamed`。
- R15-5（第 10 轮的 PARTIAL）：Linux 上 `commit_temp` 先打开、核对、加锁并收紧 T，**之后**才看 P（`lstat`）与做默认权限探测，所以
  这些步骤失败时 T 已是 0600（各步之后 T 的状态见下文 R16 的表）。`fsetxattr` 报错之后尽力再 `fchmod(0600)`（ext4 可能在报错前已改了 T 的模式），消息写明是否做到：
  `cannot copy the access ACL of <P>: <errno>; the temp file was made private again (mode 600)` 或 `…; the temp file could not be made
  private again (<errno>): its permissions are not confirmed`。T 不是普通文件的拒绝只说 `nothing was renamed`（T 的去向由调用方
  决定：分步发布保留它，`rebuild-report` 尽力删除）：`the temp file <T> is <a symbolic link | …>, not a regular file; nothing was
  renamed`。改名待完成的警告改为 `…; later maintenance runs retry it; while the cause of a refusal remains the mark stays, unless a
  newer commit of the same path supersedes it`。

测试（Linux 容器内以 root 运行，均在 b94d676 失败；两项竞态与 ACL 变化用 `cfg(test)` 的暂停点得到确定的交错）：
`a_report_path_that_is_a_link_is_refused_at_the_stage`、`a_report_path_that_became_a_link_is_refused_at_the_commit`（所有 Unix）、
`a_link_to_a_report_without_an_acl_is_not_replaced`、`a_temp_with_another_link_is_refused`、
`a_commit_that_loses_the_race_leaves_the_report_alone`、`a_commit_waits_for_another_commit_of_the_same_temp`、
`an_acl_that_changes_while_it_is_read_is_refused`、`a_failed_acl_copy_makes_the_temp_private_again`；runtime：
`a_report_path_that_is_a_link_is_refused_before_the_commit`、`a_temp_replaced_by_a_link_keeps_its_mark_and_the_link_target`（新消息）。
R16（第 11 轮，M1–M4；M2：代码只有 R16-1、R16-2，其余列为残留）：
- R16-1（N1，M3）：flock(2) 的 "NFS details" 写明，在 NFS 上取排他锁要求描述符以写方式打开；R15 以 `O_RDONLY` 打开 T，按 flock(2)，Linux NFS
  上每次提交都会以 `cannot lock the temp file <T>: Bad file descriptor (os error 9); nothing was renamed` 失败、标记保留（b94d676 不取锁；
  这是读文档得出的，实测见下）。
  现在以 `O_RDWR | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` 打开（不带 `O_TRUNC`、`O_APPEND`、`O_CREAT`；描述符不读写内容）；**只在**
  `EACCES` 时（属主没有写权限的旧 T，例如改名失败后留下 P 的 `0444`）改以 `O_RDONLY` 打开，本地文件系统上照常加锁与提交。加锁之前
  从不修改 T 的权限（否则重新打开第 10 轮的 (5)）。分步提交、不分步的发布与 `rebuild-report --output` 都经同一函数；其余步骤不变。
  NFS 上的实测（DR-R16-4，实施者 B）：内核 nfsd 在 privileged 容器里导出一个 ext4 卷，只开 NFSv4；客户端是 Docker 的 nfs 卷
  （`vers=4.2`、`local_lock=none`，锁由服务器管），scheduler 镜像以 uid 10001 运行，SQLite 在本地盘。8666289 的镜像上，单进程的分步
  提交与两个并发的 maintenance 都停在 `cannot lock the temp file <T>: Bad file descriptor (os error 9); nothing was renamed`，标记
  保留（strace：`O_RDONLY` 打开之后 `flock(LOCK_EX) = -1 EBADF`）。R16 的镜像上两者都通过：两个进程都以 `O_RDWR` 打开 T，后到者的
  `LOCK_EX` 阻塞约 1 秒、在前者改名之后才返回，只改名一次；P 是提交的字节、`0644`，标记只清了一次（触发器计数 1），两者 exit 0。
  `0444` 的旧 T 回退只读打开，得 `EBADF`、标记保留；按运维手册在写者停下时 `chmod u+w` 之后再跑 maintenance，改名完成。
- R16-2：`a_commit_waits_for_another_commit_of_the_same_temp` 在 A 停在改名之前时另开一个描述符，`flock(LOCK_EX | LOCK_NB)` 必须得
  `EWOULDBLOCK`，然后才放行 A；"去掉锁"的变异由此确定地失败（不再依赖等待时长）。

测试（Linux 容器）：`a_temp_is_opened_for_reading_and_writing`（0600 的 T，描述符 `fcntl(F_GETFL) & O_ACCMODE == O_RDWR`，在
8666289 失败）、`a_read_only_temp_is_opened_read_only_and_still_commits`（`0444` 的 T，以非 root 的 uid 10001 运行：经回退照常提交，
描述符为 `O_RDONLY`，锁之后收紧为 0600；root 不会得 `EACCES`，跳过并说明）。（R17-1 撤回读写打开：前者换成断言 `O_RDONLY` 的
`a_temp_is_opened_read_only`，后者改名为守卫 `a_temp_its_owner_cannot_write_still_commits`，见下。）

临时文件 T 的状态按最后完成的一步（Linux；取代上文 R14-1、R15-5 中"收紧之后的任何失败 T 都是 0600"的说法；R17 修订）：

| 最后完成的一步 | T 的样子 |
|---|---|
| 收紧（第一次 `fchmod(0600)`）本身失败（`cannot make the temp file <T> private (mode 600): …`） | 权限未确认（ext4 可能已更新了模式、再在 ACL 上失败），不能当作"原样" |
| 已收紧，最终权限尚未设置（此后的拒绝：P 是链接、J1、ACL 读取期间变化，以及读取 P 失败、默认权限探测失败） | 0600 |
| 最终的 chmod 失败（`cannot set the mode …`） | 权限未确认 |
| `fsetxattr` 失败 | 已再次收紧，消息写明是否做到（`made private again` / `could not be made private again`） |
| 最终权限已装上，改名失败 | 带最终权限：P 的（权限位与 ACL），或（新报告）默认创建权限连同 T 已有的具名项——继承的，或重用的 T 在上一次尝试中已带上的 |
| 已改名，目录 fsync 失败 | T 的名字已不在，P 已就位 |

收紧之前的拒绝或失败（R11-1 的目录不一致、T 不是普通文件、链接数不是 1、打开、`fstat`、加锁，以及 R18-1 的内容核对：T 不是名字
记录的报告、名字里没有 blob id、读 T 失败）T 保持原样。
R17（第 12 轮，P1–P3；P1 取代 M3）：
- R17-1（P1）：撤回 R16-1。T 回到以 `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` 打开（同 8666289，第 11、12 轮都审过），没有
  读写打开、没有回退；锁、各项检查与顺序不变。原因是第 12 轮的 X1–X7（实施者 B 的实验 E1–E4，`<scratchpad>/r16/round12/`）：
  - X1：OverlayFS `index=off` 时，写方式打开会把下层与 Q 硬链接的 T 复制上来，在 `nlink` 检查之前拆开链接，Q 的字节被提交（DR-R17-4 实测：b6b554b 上
    `openat(O_RDWR)` 把 T 复制上层、Q 的字节被提交、标记清掉；R17 上 `O_RDONLY` 不复制，以 `has 2 links` 拒绝、标记保留）。
  - X2：不可变且与 Q 硬链接的 T，写方式打开得 `EPERM`，53a0132 的运维文字要求清除不可变位，会连 Q 一起改。E4(b)：8666289 以
    `has 2 links` 拒绝，R16 报 `cannot open … Operation not permitted`。
  - X3：fs-verity 的 T 写方式打开得 `EPERM`、没有回退，标记永久保留（8666289 照常提交；读 `fs/verity/open.c` 推断，E4(c) 因虚拟机
    内核没有 `CONFIG_FS_VERITY` 未能测）。
  - X4：从备份恢复、字节与名字不符的 T 被改名为 P、清掉标记——内容只在 T 不在时核对。E3：8666289 与 R16 在本地 ext4 上结果相同，
    PRE_EXISTING；R16 的 NFS `chmod u+w` 路径把它带到了 NFS。按 P2 列为残留。
  - X5：NFSv4 上读 `system.posix_acl_access` 得 `EOPNOTSUPP`、按"不支持"只复制权限位；E1：替换之后属组成员能读 P，具名读者反而不能。
  - X6：两个 NFS 客户端，后到者锁后的 `statx(T)` 来自自己的缓存，在前者改名之后仍匹配，于是对已是 P 的 inode `fchmod(0600)`，P 最终
    为 `0600`（E2，两个独立客户端，2 次中 2 次）。
  - X7：同一主机上对同一导出的两个 `nosharecache` 挂载，一处的 `flock` 不排斥另一处，两者都提交（E2，同主机两挂载，2 次中 2 次）。

  X1–X3 随只读打开消失（只读打开不复制上来，也不得 `EPERM`）；X5–X7 都在 NFS 上，按 P1 在模型之外；N1 的行为——NFS 上
  `cannot lock the temp file <T>: Bad file descriptor (os error 9); nothing was renamed`，标记保留、什么都没改名——成为写明的失败关闭。
- R17-2（P3）：链接数为 0 的消息改为 `the temp file <T> was removed after it was opened (it has no other name); nothing was renamed`
  （此前误称存在另一个名字）；大于 1 时不变；行为不变（仍是错误、标记保留；重跑 maintenance 并以新结果为准：多半按临时文件已不在
  处理，同一路径的更新提交也可能已把标记清掉）。

测试（Linux 容器）：`a_temp_is_opened_read_only`（描述符 `O_RDONLY`，在 b6b554b 失败）、
`a_temp_removed_after_its_open_is_refused_as_removed`（经 `cfg(test)` 的 `after_open` 暂停点在打开与 `fstat` 之间删除 T，得新消息；
在 b6b554b 加上同一暂停点后失败）、守卫 `a_temp_its_owner_cannot_write_still_commits`（`0444` 的 T 在本地文件系统上照常提交，以
uid 10001 运行）；R16-2 的锁探测保留。
DR-R17-4（实施者 B，R17 镜像）：NFSv4.2（`local_lock=none`）上单进程与两进程都以 `O_RDONLY` 打开、`flock` 得 `EBADF`，标记保留、
P 未建、没有 `fchmod`，E1 的 ACL 原样保留；E4 (a) `cannot make the temp file … private`（`EPERM`）、(b) `has 2 links`，与 8666289
一致；X4 照旧存在（残留）。fs-verity（X3）、多主机、`local_lock=flock|all` 未测。
R18（第 13 轮，S1–S3；代码审查 PASS，dry run 的 BLOCKER 只在 runbook 文字上）：
- R18-1（S2，关闭第 12 轮 X4）：`prepare_temp_blocking` 在加锁与 (dev, ino) 复核之后、第一次改权限之前，经同一个描述符读出 T，
  以 `git_blob_sha` 算它的 blob id，与名字里的 id（`content_sha_of`）比较（`check_temp_blob`）。不一致即拒绝：`the temp file <T> does not hold the report its name records (blob <名字里的 id>, found <内容的 id>); nothing was renamed`。
  什么都没改名；结果按调用方：分步提交（`commit_staged_local`）标记保留，T 与 P 都不变（字节、权限位、ACL 与名字；读取可能改了
  atime）；不分步的发布与 `rebuild-report --output` P 不变，它们自己的 T 被（尽力）删除，没有标记。名字里没有 blob id 时失败关闭：`the temp file <T> has no blob id in its name, so what it holds cannot be checked; nothing was renamed`——这一版暂存、
  不分步发布与 `rebuild-report --output` 的临时文件都由 `write_temp` 以 `next_content_temp_name` 命名，总带 blob id；没有 id 的名字
  只来自未发布构建的数据库（F1，不受支持）或人为制造。读 T 失败是单独的错误：`cannot read the temp file <T> to check what it holds: <errno>; nothing was renamed`。三处调用都经
  `commit_temp`：分步提交（`commit_staged_local`）、不分步的发布（`LocalFsTarget::publish` → `commit_own_temp`）与
  `rebuild-report --output`（`replace_file_atomically` → `commit_own_temp`）；Linux 以外没有描述符步骤，同一核对在 `commit_temp`
  的路径分支里、任何权限修改之前按路径读 T。runbook 里的 sh 内容核对随之删除（实现者 B 的 DR-R18-2）。
- R18-2：`O_RDONLY` 打开处的注释写明 `EBADF` 是带服务端锁（默认；在 NFSv4.2 `local_lock=none` 上测过）时的结果，
  `local_lock=flock|all` 可能加锁成功，同样不受支持；R17-2 测试里"没有 another name"的断言只看 T 路径之后的部分（第 13 轮 C6）。

测试：`a_temp_that_does_not_hold_its_report_is_not_renamed`（E3 的形状：暂存后把 T 的字节换成"从备份恢复"的内容 → 拒绝，P 与 T
的字节不变；换回正确字节后同一 T 照常提交，即守卫）、`a_temp_whose_name_records_no_blob_is_not_renamed`、runtime
`a_temp_that_does_not_hold_its_report_keeps_its_mark`（经 maintenance，标记保留，一条 `publish_local_rename_pending` 写明两个
blob id）；三者在 f821e64 都失败（被改名、标记清掉）。名字没有 blob id 的两个旧 runtime 用例改用真实的 blob 名字。实施者 B 的
证明（DR-R18-4，R18 镜像，df2fbd8）：E3 在 SQLite 与 PostgreSQL 上端到端——f821e64 把装着另一份报告字节的 T 改名为 P、清掉
标记；R18 以 `does not hold the report its name records (blob <want>, found <got>)` 拒绝，标记保留，P 的字节、inode、权限位与 ACL
不变；字节正确的 T 照常提交。本地 ext4 上 E3 的 T 只有 `openat(O_RDONLY…)` 与 `flock`，没有 `fchmod`。NFS 失败关闭与 X1（以
`has 2 links` 拒绝）在 R18 镜像上重跑通过。消息 2（名字没有 blob id）只由单元测试覆盖（runbook 指示的恢复保留名字）；消息 3（读取
失败）没有测试。
R19（第 14 轮；B1、B2 在 runbook，由实现者 B 处理）：
- R19-1（B3）：R18 的核对把整个 T 读进内存（Linux 上 `read_to_end`，其它平台 `fs::read`），内存上限小于 T 时，字节正确的大 T 永远
  提交不了。现在以流的方式核对：长度取自 T 的元数据（Linux 上是加锁的那个描述符的 `fstat`；其它平台打开一次，取那个句柄的元数据），
  先对 `blob <长度>\0` 求散列，再按 64 KiB 的块读入（`stream_blob_sha`），最多读长度 + 1 个字节；读到的字节数与长度不符时单独拒绝：
  `the temp file <T> changed size while it was checked (<len> bytes by its metadata, <read> read); nothing was renamed`。位置与锁的范围不变（(dev, ino) 复核之后、第一次 `fchmod` 之前）。`git_blob_sha` 与流式核对共用同一个
  `GitBlobHasher`，两者不会分叉；没有新的大小上限。
- R19-2（N3）：消息 3 有了测试（读取返回 `EIO` 的 reader，不加生产代码里的钩子）；权限不足在打开时就失败（`cannot open the temp
  file …`），消息 3 的例子是打开之后的读取 I/O 错误。顺序测试：一个 0640（属主可读）、字节与名字不符的保留 T 被拒绝之后仍是 0640，
  钉住"在第一次 `fchmod` 之前"。

测试：`the_streamed_blob_id_is_git_blob_sha`（空、短、CRLF、含 NUL 与跨多个块的内容，整读与每次只给几个字节的 reader，结果都等于
`git_blob_sha`，四个短内容另与 `git hash-object` 的结果对照）、`a_temp_that_cannot_be_read_or_changes_size_is_refused`（`EIO` →
消息 3；比元数据短或长 → 大小变化的拒绝）、`a_temp_refused_for_its_content_keeps_its_mode`（Linux）。实施者 B 的证明
（DR-R19-4，R19 镜像，9daa36e）：E3 在 SQLite 与 PostgreSQL 上，R19 与 562bb09 都以消息 1 拒绝、标记保留，P 的字节、inode、权限位与
ACL 不变，字节正确的 T 照常提交。64 MiB 的正确 T 在 `--memory=32m`（无 swap）下：R19 提交（exit 0，P 即 T 的字节，标记清掉）；
562bb09 被 OOM 终止（exit 137，`OOMKilled=true`，没有 JSON 输出），T 与标记保留，P 未建。大小变化的拒绝（`changed size while
it was checked`）只由单元测试覆盖（受支持的条件下不可达）。runbook：它与消息 1–3 并列，停下交接；G2 只还原 `\\` 与 `\"`，其它 JSON
转义停下（实测：含真实 tab、换行的路径停下；含字面反斜杠的路径 `UPDATE 1` / `changes() = 1`）。以往全部证明（含 NFS 失败关闭、
X1、SQL 变异 32/32）在 R19 镜像上重跑通过。
R20（第 15 轮；U1、U2 与 V2–V6 在 runbook，由实现者 B 按 T1 处理）：
- R20-1（T2）：`validate-config`（以及每个命令启动时的结构校验）拒绝登记的报告路径里可能出现的控制字符（Unicode Cc，含 tab、
  换行、回车）：`must not contain control characters (tab, newline, carriage return, ...): found <字符>`（`<字符>` 以 Rust 的转义形式显示，例如 `'\t'`），退出码 78。登记的 `local_path` 由三部分组成，三处都检查：
  报告路径模板（`publish.template.path_template` 与分类的 `publish_override.path_template`，经 `validate_path_template`，与 `\`、
  `..` 的检查同一个函数）、分类 key（代入 `{category_key}`；`validate_category_key_path_safety` 原先只拒 `/`、`\` 与
  `.`/`..`/绝对路径，现在也拒控制字符：`category key "<key>" must not contain control characters …`）、输出根
  `publish.local_output_dir`（只来自 app.toml，没有环境变量或命令行覆盖；登记的路径以它开头）。日期占位符只渲染数字与 ASCII 连字符（`{date}` 为 `YYYY-MM-DD`，其余只有数字）。可打印的
  非 ASCII（例如 `L'équipe`）照常允许。于是新登记的路径不会再含控制字符；T2 之前登记的含控制字符的路径见残留。
- R20-2：cli-reference 写明四种内容拒绝都在第一次 `fchmod` 之前（V1），消息 3 涵盖 Linux 以外核对句柄打不开、读不到长度与读取
  出错（V2）。
- R20-3（关闭 R12 的残留"`report_missing` 提示不对 P 做 shell 转义"）：运维会复制的命令里，值写成一个 POSIX shell 单词
  （`shell_word`：单引号括起，`'` 写成 `'\''`；空格、`$`、反引号、`\`、`'` 与非 ASCII 都原样到达）：`publish-maintenance` 的
  `report_missing` hint 与事件 `publish_local_file_missing` 里的 `rss-ai-news rebuild-report --publish-id <id> --output '<P>'`，以及
  settle 事件里的 `rss-ai-news --category '<key>' publish-audit`。P 含控制字符（T2 之前登记的）时不给命令、不原样打印控制字符：
  hint 为 `no command: the report path of publish record <id> contains a control character (registered before such paths were rejected); stop and hand off`，事件里的路径以转义形式出现。测试：`a_shell_word_is_read_back_as_itself`（`/bin/sh` 把每个单词原样
  打印回来）、`the_rebuild_hint_quotes_the_path`、`the_rebuild_hint_gives_no_command_for_a_path_with_a_control_character`（后两者在
  65aeb0c 失败），`publish_cmd_tests` 的 hint 断言随之更新。R21-3 取代了这里的 hint 形式与 `no command` 分支，后两个测试合为
  `the_rebuild_hint_names_only_the_record`。

测试（`crates/config`）：`path_templates_with_control_characters_are_rejected`（app 模板中的 tab、换行、回车各自被拒，诊断原文
相同；分类覆盖模板中的同样被拒）、`category_keys_and_the_output_root_with_control_characters_are_rejected`、
`printable_non_ascii_in_report_paths_is_accepted`；前两者在 1dcae76 失败（没有诊断），第三个是守卫。随仓库发布的两套示例配置
（`app.toml.example` + `categories/ai.toml.example`，`app.daily-math.toml.example` + `categories/daily-math.toml.example`）用 R20 的
二进制跑 `validate-config` 都是 exit 0（前者需要 `OPENAI_*` 与 `RSSHUB_BASE_URL` 设了值，否则只在 env 阶段报缺少）。实施者 B 的
证明（DR-R20-3/4，R20 镜像，33107ab；其后到 f2c512e 只改文档）：T2——路径模板、分类键、输出根各含一个真实 Tab 时，`validate-config`
（pretty 与 JSON）与升级第 6 步的 `migrate check` 都 exit 78、给出诊断原文；1dcae76 对同样的配置 exit 0、无诊断（R20-4 之后分类键诊断的来源
`categories/<键>.toml` 里的控制字符也按转义写法显示）。R20-3——路径模板含 `$5` 与 `'` 时，两条真实 `report_missing` 记录的 hint 形如
`--output 'output/CAT/q$5'\''x/20261111.md'`；一条原样粘进镜像里的 `/bin/sh`，一条在真实终端（pty）里逐键输入，各自在登记路径上
重建出名字所记的字节，下一次 maintenance 清掉标记；用 SQL 造的 T2 之前的旧记录（路径含 Tab）：hint 与 `publish_local_file_missing`
事件都是 `no command: … stop and hand off`，不含原始 Tab。T1——占用、同日守卫（含 `ci-and-release.md` 第 6a 步）、目录清单与 G2
在真实终端里逐键输入 sqlite3 与 psql，对含 `$5`、反引号、`\`、`'`、空格与 `é` 的路径都查到正确的行，未知 id 没有锚行；服务的
`DATABASE_URL` 原样复制连到 `rss blue`、碰不到 `rss%20blue`；含百分号编码口令与 `?sslmode=disable` 的恢复库 URL 推导逐字节正确；
非 UTF-8 终端会静默删掉 `é`，由闸门拦下。以往全部证明（E3 两方言、64 MiB 正确 T、NFS 失败关闭、X1、两方言回滚 e2e、`--force`、
SQL 变异 32/32）在 R20 镜像上重跑通过；Linux 容器中整个工作区测试 1709 通过、0 失败。
R21（第 16 轮；W1，Develata 2026-12-02 的决定：分类键、日期与路径从不从显示复制进命令。Y2、Y4、Z1–Z4 在 runbook，由实现者 B 处理）：
- R21-1（Y1：sqlite3 交互模式把数字样的文本 `123` 显示为 `'123'`，而 `'123'` 正是另一个合法的键；PostgreSQL 的对齐输出补尾随空格）：
  `publish --from-record <ID>` 从发布记录 `<ID>` 取分类与报告日期，等同 `--category <其键> publish --date <其日期>`，`--force`、
  `--local-only` 照常。记录只提供这两个值，用哪条记录由等价命令决定：不带 `--force` 是当前 active render 版本的那一条（可能不是
  `<ID>`），带 `--force` 新建一条；它不是 R1-P-S5 所说的定向续跑入口。键与加载的配置逐字节比较，从不退到唯一配置的分类。拒绝都在
  可写打开数据库之后（与任何写命令一样，这一步可能执行迁移、登记当前配置版本；等价的 `--category <已删的分类>` 命令在打开之前就
  退出，这里不同）、maintenance 与 `--force` 的 render trace 之前，不新增发布记录、render 版本或事件，也不写报告（R22-1 更正：此前
  写作"不新增规则版本""与等价命令一样"）；"不跑 maintenance"只对这些拒绝成立，id 有效而其分类与日期遇到已有的 `failed` 记录时，
  先跑 maintenance，再给出原有的 `PublishConflict`。记录不存在 →
  `publish record not found: id:<ID>`；配置里没有该键（含控制字符或 NUL 的旧键在配置里不可能有，T2）→ `config: publish record <ID>
  has category "<转义的键>", which the loaded configuration does not hold; nothing was published (stop and hand off)`；日期不是
  `YYYY-MM-DD` → `config: invalid date "<转义的值>"; expected YYYY-MM-DD`；以上 exit 1。同时给全局 `--category` 或 `--date` →
  exit 2，在 `check_invocation` 里、建日志文件与读配置之前（R22-2：此前在命令里，`--log-file` 已建出目录）：`publish --from-record takes the category and the date from the record; remove --category; nothing was run`
  （或 `remove --date`）。`publish-all` 没有这个 flag（`publish` 的参数 `PublishOneArgs` 展开共享的 `PublishArgs`，再加这一个）。
  summary 带 `from_record`，pretty 输出多一行 `  Record:   from publish record <ID>: category "<键>", date "<日期>"`（Rust 字符串转义）。
- R21-2（Y3：从保存的 JSON 复制 hint 会把 `\"` 留成真的反斜杠，重建写到另一个文件）：`rebuild-report --publish-id <ID>
  --to-registered-path` 写到记录登记的 `local_path`（从数据库读出，不经显示），与 `--output <P>` 同一套原子替换与拒绝（P 处是链接等
  非普通文件时，消息写作 `rebuild-report --to-registered-path <P>: …`：`RebuildOutputNotARegularFile` 带上运维给的 flag，kind 不变）；省略 `--output` 的含义不变（stdout）。在渲染之前拒绝、什么都不写
  （exit 1，kind `rebuild_registered_path_unusable`）：`rebuild-report --to-registered-path: publish record <ID> has no registered
  report path; nothing was written (stop and hand off)`；`rebuild-report --to-registered-path: the registered report path of publish
  record <ID>, "<转义的路径>", contains a control character (registered before such paths were rejected); nothing was written (stop
  and hand off)`。需要 `--publish-id`，与 `--output`、`--date` 冲突，不接受 `--dry-run`。登记的 `local_path` 是配置的
  `local_output_dir` 原样接上相对路径，不转成绝对路径；配置为相对路径时，`rebuild-report` 必须在服务的工作目录（服务容器，`WORKDIR
  /app`）里运行。测试另有 `rebuild_report_to_a_registered_symlink_is_refused_naming_the_flag`（登记路径是链接：消息写
  `--to-registered-path`，什么都不写）。
- R21-3（Y3、Z5、Z8）：`report_missing` 的 hint 与 `publish_local_file_missing` 事件里的命令只有记录 id：`rss-ai-news rebuild-report
  --publish-id <id> --to-registered-path`。R20-3 的 `no command: …` 分支删去，因为 R21-2 的命令自己拒绝含控制字符的路径并让运维停下；
  事件里这样的路径仍以转义形式出现。`publish-audit` 不能按记录 id 限定列表，settle 的列表命令改为 `rss-ai-news --category='<key>'
  publish-audit`（`shell_word`，一个单词；键以 `-` 开头也作为值读入）；含控制字符的键（配置拒绝）给不带 `--category` 的
  `rss-ai-news publish-audit`，不印出值。二进制里其余可复制的命令只带整数 id（`publish-audit --found <id>` / `--absent <id>`、
  `reindex --abort <id>`）或占位符（`--commit <SHA>`）。
- 测试（`crates/cli/tests/publish_cmd_tests.rs`）：`publish_from_record_publishes_the_records_own_category_and_date`（键 `123` 与
  `'123'`、同一日期：`--from-record <123 的记录> --force` 只新建一条 `123` 记录，`'123'` 的记录与目录不变，输出转义地给出所用的
  键与日期；不带 `--force` 的 `--from-record <'123' 的记录>` 就是那条记录）、`publish_from_record_refuses_an_unknown_record_or_an_unconfigured_category`
  （只配置 `ai`；未知 id、`math`、`ai` 后跟 NUL、带换行的日期都被拒，三张表的行数与报告不变）、
  `publish_from_record_refused_runs_no_maintenance`（被拒时崩溃留下的待改名不被 maintenance 改名）、
  `publish_from_record_refuses_a_given_category_or_date`、`rebuild_report_to_the_registered_path_writes_exactly_there`（含 `"`、`'`、
  `$`、`\`、空格与 `é` 的登记路径得到提交的字节，目录里没有别的文件）、`rebuild_report_to_the_registered_path_refuses_what_it_cannot_write`
  （无路径、空路径、含 Tab 的路径、链接）、`publish_maintenance_exits_1_while_a_report_is_not_in_place`（hint 原样解析执行，P 得到提交的字节，
  下一次 maintenance 清标记）；`args_parsing_parses_the_id_only_flags`（clap 层的冲突、`publish-all` 不认 `--from-record`、`--dry-run`、
  `--category=-x'y`）；`the_rebuild_hint_names_only_the_record`、`a_shell_word_is_read_back_as_itself`（每个单词 `$# = 1`，含空串）、
  `the_audit_command_reads_back_as_three_words`（`/bin/sh` 读回整条命令）、`upgraded_legacy_record_holds_its_articles_until_an_operator_confirms`
  （settle 理由全文）、`a_missing_report_with_a_control_character_in_its_path_is_shown_escaped`（P 含 Tab 时事件消息全文：路径转义、
  命令只有 id）。11b706a 上：新 flag 的测试编译不过（flag 不存在）；`the_rebuild_hint_names_only_the_record` 与 settle 理由
  全文的断言失败（Linux 容器，11b706a 的树加上这两处测试）。变异 21/21 被杀（macOS：hint 改回 `--output`、在查记录之前跑 maintenance、空的登记路径照写、退到唯一的分类、忽略引号
  或在 NUL 处截断的键比较、去掉 `--category` / `--date` 冲突（命令内与 clap）、不查日期、不报 `from_record`、Record 行不转义、不拒含
  控制字符的登记路径、忽略 `--to-registered-path`、接受 `--dry-run`、去掉 `requires`、settle 的 `--category <词>` 两个词、控制字符
  回退印出值、无路径也给 hint、事件里路径不转义）。
- 实施者 B 的证明（DR-R21-1..4，R21 镜像由 8718b14 构建；到 7c45af6 只改了两份 runbook 的正文，二进制相同）：
  Y1：二进制的行为由 `publish_from_record_publishes_the_records_own_category_and_date` 证明（键 `123` 与 `'123'`、同一日期：
  `--from-record <123 的记录> --force` 只新建一条 `123` 记录，`'123'` 的记录与目录不变）；运维路径按手册允许的分支重跑（DR-R22-2，y123 51/0）：`123` 的锚点是一条已确认不存在的记录（状态与
  `--absent` 留下的相同，由 SQL 设定），`'123'` 同日有一条已发布记录；真实终端里同日守卫对锚点只有一行、`o.id` 为空（sqlite3 3.54
  显示为 `NULL`）；照印出的 `publish --from-record <ID> --force` 补发后，active 键核对、文章比对和之后的报告核对都按手册通过（之后的
  报告核对当场执行，没有等那一天过去），磁盘上只新写了 `123` 的报告，`'123'` 的报告字节和两条旧记录都不变。Y2：键为 `123\0old` 的旧记录被闸门拦下，`--from-record`
  以"不在配置中"的消息拒绝，不跑 maintenance。Y3：从保存的 JSON 原样复制 hint，在服务容器（`/app`）里运行，按登记的字节（含
  `"`、`'`、`$`、`\`、`é`）写回，不写别的文件；对照：在 `/` 下运行解析到别处。Tab 路径、无路径、空路径按原文拒绝。Y4：含
  `?dbname=` 的恢复 URL 在 `pg_restore` 之前被 `current_database()` 检查拦下。runbook 引用的消息由脚本从文档取出、与二进制的
  真实输出逐条对照（settle 列表提示只对照源码，由 `the_audit_command_reads_back_as_three_words` 覆盖；`remove --date` 由 clap
  先报，`from_record` 的 JSON 键未实际产生）。按 id 生成的 shell 单词（`$5`、反引号、`\`、`'`、`"`、空格、`é`、开头的 `-`）
  经 `/bin/sh` 读回自身。以往全部证明在 R21 镜像上重跑通过（含 NFS 失败关闭、S1、ACL、SQLite 与 PostgreSQL 的 e2e、SQL 变异
  32/32）；第一轮的失败都在证明脚本的定位器（跟不上 R21 改写的文字），修正后重跑通过，失败的日志保留。Linux 容器的工作区测试在
  7c45af6 上 1719 通过、0 失败；`timeout_kills_descendants` 需要容器里有 procps（`ps`、`kill`），缺少时在两个 SHA 上都失败。
R22（第 17 轮；Develata 2026-12-03 的决定 X1–X3）：
- X1（AA1、AA2、AB2）：只读命令 `rss-ai-news database-identity` 报告服务会打开的数据库。配置、`DATABASE_URL`（非空时优先）与
  `--db-path` 与其它命令同样解析（`resolve_storage_url`）；以只读方式打开，不迁移、不登记配置版本、不写，不新建库文件（WAL 库上的
  `-wal` / `-shm` 除外，DB3），也不检查迁移状态，所以任何 schema 版本都能报告；接受 `--dry-run`。pretty 输出恰好一行 ASCII，日志在 stderr。SQLite 为
  `sqlite|<st_dev>|<st_ino>|<encoding>`：文件是所开连接上 `PRAGMA database_list` 的 `main` 行，`st_dev` / `st_ino` 取自它的
  `std::fs::metadata`（十进制，与 GNU `stat -c '%d'` / `'%i'` 相同），`<encoding>` 是 `PRAGMA encoding` 原文；内存库或不是普通
  文件时拒绝（exit 1，kind `database_identity_refused`）。PostgreSQL 为 `POSTGRES_IDENTITY_SQL` 的唯一值，原文执行：
  `SELECT 'postgres|' || encode(convert_to(current_database(), 'UTF8'), 'hex') || '|' || d.oid::text || '|' || extract(epoch FROM pg_postmaster_start_time())::text FROM pg_database d WHERE d.datname = current_database()`；
  库名写成 UTF-8 的 hex，与客户端编码、尾随换行无关；比较的是库名、库的 oid 与服务器启动时刻三个值（R23 删去了"只有同一
  实例才相等"：启动时刻在不同实例之间没有唯一性保证，AD5）。JSON 另带 `driver` 与
  各自的字段（`path` / `dev` / `ino` / `encoding`，或 `database` / `oid` / `postmaster_start_epoch`）。它取代 runbook 从宿主推断
  服务所用的文件或 URL：Perl 扫描 `app.toml` 会读到多行 `report_template` 里的 `[database]` / `sqlite_path`（AA1）；SQLx 0.9.1
  去掉路径开头的所有 `/`（`//news`）、宿主 DNS 也可能到另一个集群（AA2）。runbook 在服务容器里取这个标记，与运维客户端看到的
  比较，不同即停（runbook 由实现者 B 维护）。SQLite 的步骤只支持 UTF-8 库，标记里的编码保证这一点。
- X2（宿主上的报告文件操作在服务容器里做，ACL 的查看与修改停下交接）与 X3（不阻断的发现只做删除或一行的修正，需要新步骤的进
  §3 残留与发布说明）由实现者 B 与协调者执行。
- 测试（`crates/cli/tests/database_identity_cmd_tests.rs`，Unix）：`the_sqlite_token_is_the_configured_files_identity`（标记等于所配
  文件的元数据；pretty 只有这一行；JSON 字段）、`a_database_section_inside_a_template_does_not_move_the_identity`（AA1：多行
  `report_template` 里有 `[database]` 与 `sqlite_path = "<archive>"`，两个文件都在，标记是真正所配的那个）、
  `a_non_empty_database_url_wins_over_sqlite_path`、`an_empty_database_url_falls_back_to_sqlite_path`（子进程里设定
  `DATABASE_URL`；设了但为空等于没设）、`a_missing_database_is_refused_and_not_created`（连 `-wal` / `-shm` 也不建）、
  `a_database_without_a_regular_file_is_refused`（`:memory:`、`/dev/null`，消息原文）、`an_older_schema_is_reported_and_left_unchanged`
  （有待执行迁移的库照常报告，库文件字节与迁移历史不变）、`a_utf16_database_reports_its_encoding`（`UTF-16le`）、
  `database_identity_accepts_dry_run`；`a_postgres_token_is_parsed_or_refused`（单元测试）；PostgreSQL（`crates/storage/tests/
  database_identity_pg_tests.rs`，ignored 通道）：`the_postgres_token_is_the_identity_sql_and_names_the_database`（只读连接上的标记
  等于直接执行同一 SQL 的结果，前缀是库名的 hex 与库的 oid，`rule_versions` 与 `_sqlx_migrations` 行数不变；同一服务器上另一个库
  的标记不同）。新命令的测试在 6e9435c 上编译不过（命令不存在）。变异（cargo-mutants 27.1.0，两个新文件，macOS）：13 个被杀、0 个漏掉、6 个编译不过（`Default::default()` 替换），只在非 Unix 上编译的 `file_id` 的 4 个不计；cargo-mutants 不改 SQL 常量，手工把 `POSTGRES_IDENTITY_SQL` 里的 hex 编码去掉，PostgreSQL 测试失败。
- 实施者 B 的证明（DR-R22-1..7，R22 镜像由 1dc43e6 构建；到 99294d2 只改了 runbook 的正文，二进制相同）：
  - AA1（12/0）：配置能过 `validate-config`，`report_template` 里含 `[database]` 与 `sqlite_path = "data/archive.db"` 两行，两个库
    文件都在；ebd5f9e 的 Perl 探针选中 archive.db（对照），标记指向 `data/rss-ai-news.db`；手册的核对行在 `<库>` 写 archive.db 时
    STOP、写 rss-ai-news.db 时通过；两个库的字节不变；v0.10.4 的库（版本 1–7）照常报告、迁移历史不变；`DATABASE_URL` 指向不存在的
    文件时命令失败、不建文件、核对行 STOP；非空 `DATABASE_URL` 优先，设成空值时回落到 `sqlite_path`；UTF-16le 库的标记设备号与
    inode 都对，核对行照样 STOP。
  - AA2（8/0，PostgreSQL 16）：`//news`（SQLx 打开 `news`，libpq 打开 `/news`）与宿主上指向另一集群的 `db`（库名与 oid 相同、启动
    时刻不同）都 STOP，`set -e` 停在 `pg_dump` 之前，没有 dump；两边一致时 `pg_dump` 写出 `news` 库；两边都连不上时 STOP（对照：
    裸的 `test "$(…)" = "$(…)"` 放行两个空输出，所以手册要求两边都执行成功、PostgreSQL 的标记非空）。核对行里的 SQL 与
    `POSTGRES_IDENTITY_SQL` 逐字节相同。
  - AA3（10/0）：挂载 `./daily:/app/output`、宿主上另有陈旧的 `./output/AI/p.md`：服务容器里的 `ls`、`stat`、`mkdir` 作用于服务的
    文件，陈旧文件的字节、属主、权限不变，`./output` 下没有新建任何东西；旧的 `P_HOST` 词指向陈旧文件（对照）；手册里没有
    `--user 0` 与 `/usr/bin/chown`。
  - DR-R22-7（协调者判为阻断：看 ACL 改成停下之后，R13-1 一支仍让运维决定 chown，而 chown 会改变谁能读 P）：这一支与 T 的不可改
    标志都改为看一眼写进 handoff、停下交接；acl_disposition 7/0（以停下结尾、不印出 chown / `setfacl` / `getfacl` / `--user 0`，
    停下后 maintenance 照旧拒绝，P 的 ACL、属主与字节不变）、rollback_evidence 9/0。
  - z4e22（7/0）以核对行重跑 Z4 的五个场景（`DATABASE_URL` 优先、空值回落、`?mode=rwc` 被当成文件名而 STOP 且不建文件、服务读
    `/app/.env`、重升级块）。
  - 以往证明在 99294d2 上重跑通过（y123 51/0、NUL 闸门 21/0、PostgreSQL 词会话的编码 8/0、重升级副本 6/0、SQLite 与 PostgreSQL
    的回滚 e2e 106/0 与 103/0、SQL 变异 32/32 等）；第一轮的失败都在证明脚本的定位器（核对行里的 `psql '<URL>' -X -At` 先被匹配），
    只改定位器后重跑通过，失败的日志保留。
  - 未覆盖：宿主一侧的 `stat`、`psql`、`pg_dump` 在 Linux 容器里模拟，不是真实宿主；核对行没有在 e2e 回滚证明里执行。Linux 容器的
    工作区测试在 1dc43e6 上 1730 通过、0 失败。
R23（第 18 轮；Develata 2026-12-03 的决定 DB1–DB3）：
- DB1：§3"支持的威胁模型"增加条件 6（数据库的部署）。
- DB2（AC1、AC2、AC6）：`database-identity` 拒绝有不止一个名字的 SQLite 库文件（`st_nlink` ≠ 1）：
  `database-identity: the SQLite database "<路径>" has <n> names (hard links); SQLite's -wal and -shm follow the name it is opened by, so it cannot be identified by its inode`
  （路径按 Rust 字符串转义，exit 1，kind `database_identity_refused`）。硬链接时两个名字的 inode 相同、标记相等，而 `-wal` 跟着
  打开它的名字走：服务打开 `live.db` 时，`live.db-wal` 里已提交的行在另一个名字下看不到（AC1）。R22 删掉的两条守卫回到 runbook：
  服务 `DATABASE_URL` 的查询串含 `+` 即停（AC2），回滚只适用于服务打开的是 `/app/data/rss-ai-news.db`、由 JSON 的 `path` 核对
  （AC6），由实现者 B 维护。
- DB3（AC3）：WAL 库上 `database-identity` 可能建出或留下 `-wal` / `-shm`，与服务本身相同；帮助、runbook 与本 ADR
  写"不建库文件"，代码在这一点上不变。
- AD5：PostgreSQL 标记比较的是库名、库的 oid 与服务器启动时刻三个值，删去"只有同一实例才相等"。AD3：force 记录第 2 步删去比对
  本地文件的指令。
- 测试：`a_hard_linked_database_is_refused_until_it_has_one_name`（`crates/cli/tests/database_identity_cmd_tests.rs`：回滚日志模式的
  库有第二个名字 → 拒绝、消息原文、目录里不多任何文件；删去第二个名字后同一个文件照常报告标记）；去掉这项检查时它失败。
- 实施者 B 的证明（DR-R23-1..3，R23 镜像由 383a7c4 构建）：
  - DB2（10/0）：硬链接时 `database-identity` 拒绝（exit 1，上面的消息原文），核对行 STOP；对照：R22 镜像上同一 inode 的核对行
    放行；删去第二个名字后照常通过。AC6 的布局（`data` 是指向 `newsdb` 的链接，`./newsdb` 另挂到 `/app/live`，服务打开
    `/app/live/rss-ai-news.db`）：身份核对行通过（inode 相同），回滚路径一行 STOP；标准布局两行都通过。`+` 规则（去掉空白后与
    dddfd1f 的措辞相同）、cron 一条与条件 6 一句只做了文字核对，没有搭两个角色的集群。拒绝之后 `live.db-wal` / `-shm` 留在原处
    （拒绝在打开之后，DB3 接受）。
  - AD1（7/0）：三处恢复库名核对，以 shell 函数代替 psql：输出 `t` 且 exit 0 放行；输出 `t` 但 exit 2、输出 `f`、没有输出且非零
    退出都 STOP；对照：1dc43e6 的旧写法在输出 `t`、exit 2 时放行。协调者把同样的写法用到恢复与副本的四条 `max(version)` 核对
    （514eb17），按印出的原文以 shell 函数代替 psql / sqlite3，逐行在粘贴与 `set -e` 两种方式下核对：只有输出期望值且 exit 0 才
    放行（38/0；对照：旧写法在客户端 exit 2 时放行）。
  - 以往证明在 R23 镜像上重跑，0 失败（y123 51/0、AA1 12/0、AA2 8/0、AA3 10/0、z4e22 7/0、SQLite 与 PostgreSQL 的回滚 e2e 106/0
    与 103/0、SQL 变异 32/32，`sh -n` 22 块无错）；Y4 首跑 19/2（定位器认 `test` 开头）与 pty 首跑 44/2（读取时序）改定位器或
    原样重跑后为 21/0 与 46/0，失败的日志保留。
  - 未覆盖：以 shell 函数模拟失败的客户端，没有让真实的 psql 失败；AC6 用 Docker Desktop 的绑定挂载，宿主一侧的 `stat` 在 Linux
    容器里。
J2（2026-11-27，仅文档；回滚 runbook 由实现者 B 维护）：撤回 I2 对目录情形的扩大，G2 的手工出口收回到 `report_missing`。R11-1 的
"now resolves to the directory …"与"the directory <暂存目录> the report of <P> was staged in cannot be resolved"在回滚第 3 步都是
停止：不改指链接、不重建、不清标记，回滚等人工处理。"the directory <P 所在目录> of the report path <P> cannot be resolved"按消息里的
OS 错误处理：`No such file or directory` → 重建该目录后重跑；其它错误 → 排除原因后重跑；重跑出现 R11-1 的不一致时停止。
I2（G2 的范围扩大，仅文档；目录情形已由 J2 撤回）：运维从不改指向链接，链接当前的目标为准。R11-1 拒绝的记录（"now resolves to the directory …"）与
`report_missing` 一样走 G2 的手工出口：经当前链接 `rebuild-report --output <P>`（R21 起 `rebuild-report --publish-id <id>
--to-registered-path`）→ 核对快照 → 守卫式 UPDATE 恰好影响 1 行 → 重跑
maintenance；把链接改回暂存目录会隐藏只存在于当前目标里的其它报告（第 7 轮 dry run BLOCKER；回滚步骤由实现者 B 维护）。
**与决定的差异（Develata 2026-11-25 批准，D6）**：D2 写的是"下一次运行从快照重新生成缺失或过期的文件"。实现改为把提交时已持久的临时文件
改名就位：它就是该记录提交时的那次渲染（重渲染需要分类显示名与标题，maintenance 拿不到；配置若已改，重渲染的字节也不同），提交
之后的崩溃或改名失败都由它覆盖；只有临时文件与报告都被外部删除时才退回报告 `publish_local_file_missing` 与 `rebuild-report`，不自动
重新生成。存在持有者则不改名：丢弃临时文件，记录以 `local_path_conflict` 终态 `failed`，`last_error` 写明路径、两个分类与持有记录的 id，并建议
在路径模板中加入 `{category_key}`；`publish_failed` 事件带 `local_path` / `holder_publish_record_id` / `holder_category_key`。
租约已失 → `Conflicted`，文章已不 ready → `ArticleConflict`，两者都丢弃临时文件；提交本身的存储错误（PostgreSQL 上结果可能未知）保留
临时文件，留给 maintenance。同一分类不在此列（它覆盖自己的文件）。不能分步写入的目标（只有测试替身）仍按旧顺序先写后提交。

**R5-4 运维处理（普通记录）**：§Consequences 中的守卫式 UPDATE 写给 `--force` 记录（其第 1 步按 `force-%` 筛选，选不中普通
记录）。因目的地改变而暂停的普通记录（`stored_local`、带恢复标记，事件带 `recorded_path` / `current_path`）**首选恢复原前缀 /
路径模板，再定向续跑**：
1. 读出 `SELECT id, category_key, report_date, render_version, state, last_error_kind, unverified_write_path FROM publish_records
   WHERE id = <id>`。
2. 恢复原配置后运行 `rss-ai-news publish --from-record <id>`（R21-1，W1：分类与日期取自该记录，不从第 1 步的输出复制；等同
   `--category <category_key> publish --date <report_date>`）。定时运行只处理当天的日期，更早日期的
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
3. 守卫式 UPDATE（同时清空 P、C 与授权时刻，终态行不再占用目的地），恰好一行才提交，0 行即回滚并从第 1 步重来：
   - SQLite：`BEGIN IMMEDIATE; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
     last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL,
     unverified_write_authorized_at = NULL,
     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = <id> AND state = 'stored_local'
     AND last_error_kind = 'remote_write_unverified' AND render_version = <读到的值> AND updated_at = '<读到的原文>'
     AND unverified_write_path IS '<读到的路径>' AND unverified_write_blob_shas IS '<读到的集合>'
     AND (lease_expires_at IS NULL OR julianday(lease_expires_at) < julianday('now')) RETURNING id;` → 恰好一行 `COMMIT;`，
     否则 `ROLLBACK;`
   - PostgreSQL：`BEGIN; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
     last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL,
     unverified_write_authorized_at = NULL, updated_at = now()
     WHERE id = <id> AND state = 'stored_local' AND last_error_kind = 'remote_write_unverified' AND render_version = <读到的值>
     AND updated_at = '<读到的值>'::timestamptz AND unverified_write_path IS NOT DISTINCT FROM '<读到的路径>'
     AND unverified_write_blob_shas IS NOT DISTINCT FROM '<读到的集合>' AND (lease_expires_at IS NULL OR lease_expires_at < now())
     RETURNING id;` → 恰好一行 `COMMIT;`，否则 `ROLLBACK;`

**释放未决写入（settle 没有找到时）**：以 `publish-audit` 处理（上文；R7 取代此前的手写守卫 SQL）：先无参数运行查看证据，
核实之后对每条记录 `--found <ID>`（报告确在远端；在另一仓库 / 分支时加 `--target` / `--path` / `--commit`）或 `--absent <ID>`
（确不在）。带恢复标记、lease 已过期的 `stored_local`（例如回执写入失败的 `--force` 记录，审查 #5）同样在列表中：settle 只读找到即
推进，否则由运维确认。

**代价（未解决）**：每次尝试都以"写入歧义 + 核对未完成"结束、此后比对也一直不出结论的记录（例如 GitHub 长期对读写都不可达）
不会耗尽预算、一直持有文章归属；它每次运行最多再发一次只读比对。因此 `publish_max_attempts = 1` 或默认预算的最后一次尝试里
"PATCH 已落地、响应丢失"也会记为 `published_remote`，而不是 `failed` 并释放文章归属。限流（`GitHubRateLimit`）不核对，
避免在限流窗口内追加请求。比对**本身**的任何错误都不出结论，包括永久类的（401 / 认证 403 / 分支 404 等）：与 R3F-B2 的
核对一样，它们也走 deferred，因此 token 失效或分支被删时，待恢复的记录会一直保持 `stored_local`、持有归属而不转 `failed`；
唯一的信号是 `publish_failed` 事件里该比对请求的 `operation` / `http_status`（以及每次运行重复出现的 `remote_write_unverified`），
需运维处理（恢复凭据 / 分支，或按 §Consequences 的人工核对步骤）。比对之前的永久错误不在此列：目标漂移（`remote_target_mismatch`）
与永久的渲染错误仍直接 `failed`（C 非空时为 failed-unknown：永久渲染错误的行由 settle 查找、运维判定，目标漂移的行属于上文
"settle 够不到的行"）。
#### 支持的威胁模型（L2，2026-11-27；M1，2026-11-28；P1、P2，2026-11-29；DB1，2026-12-03）

本地报告写入（发布的本地存储、maintenance 的改名、`rebuild-report --output`）按下面的模型保证；需要模型之外条件的发现记为残留
（OUT_OF_MODEL），不算 BLOCKER（第 11 轮只有 R15 引入、第 12 轮只有 R16 引入、第 13 轮只有 R17 引入且在模型之内的 BLOCKER 才
阻断）：
- **发布进行期间，只有服务帐号的进程写输出树**（M1）。该帐号运行 scheduler、maintenance、publish、publish-all、run 与
  rebuild-report；它的多个进程可以同时运行，这种并发在模型之内。运维只在停掉所有写入者之后做手工修改，**且只做 runbook 指示的
  修改**（P2；例如删除或替换链接、chmod）。运维造成的其它临时文件状态都在模型之外，例如 T 的硬链接、`chattr +i`、fs-verity、
  在 T 上的 bind mount（字节与名字不符的恢复例外：R18-1 起由二进制拒绝，S2）。需要服务账号之外的写入者与发布同时动作的发现都在
  模型之外，即使那个写入者是善意的（例如有人在检查与改名之间在 P 处建了链接）。
- 没有管理员在发布进行的同时修改 P 的 ACL 或权限位（R15-3 只能发现两次 ACL 读取之间的变化）。
- 进程的 umask 保留属主的读、写位。
- **输出树位于本地文件系统上**（P1，取代 M3）。所有 NFS 配置都不受支持——包括锁可能真的生效的 `local_lock=flock|all`（锁只在
  客户端本地）——其它网络或 FUSE 文件系统也不受支持。在带服务端锁的 NFS（默认：NFSv4，以及 `local_lock=none` 的 NFSv2/v3；在
  NFSv4.2 `local_lock=none` 上测过）上，以只读描述符取 `flock(LOCK_EX)` 得 `EBADF`，发布停在 `cannot lock the temp file <T>: Bad file descriptor (os error 9); nothing was renamed`：标记保留、什么都没
  改名，这是有意的失败关闭；`flock` 报 `ENOLCK`、`EOPNOTSUPP` 的挂载同样停下。
- **数据库的部署**（条件 6，DB1，Develata 2026-12-03）：
  - SQLite：标准的 compose 布局——compose 目录下的 `./data` 是本地文件系统上的目录，bind mount 到 `/app/data`，或者
    `/app/data` 是本地的命名卷；库文件恰好有一个名字（没有硬链接）；每个写入者都与服务同样选库——scheduler 的任务、
    `RSS_CRON_COMMAND` 与外部 crontab 都不另加 `--db-path` 或 `DATABASE_URL`。回滚另外要求 compose 目录的 `./data`
    以目录（不是链接）绑定挂载到 `/app/data`；命名卷在回滚处停下交接（R24，见下面残留"身份核对的范围"）。
  - PostgreSQL：URL 的主机在服务容器里与运维的宿主上都恰好到达一台服务器（多地址的名字、负载均衡、多主机 URL 在外）；运维的
    `psql`、`pg_dump` 以与服务相同的角色、相同的 `search_path` 连接（宿主上的 `PGUSER`、`PGOPTIONS` 之类的覆盖，以及 URL 查询串
    里的 `+`，都在外）。
  - runbook 能便宜地发现此外的布局时停下交接；需要此外布局的其它发现记为 OUT_OF_MODEL。

在此之内，同一临时文件的并发提交由 `flock` 串行——**只在 Linux 上**（其它 Unix 与 Windows 不取锁），且只约束同样取锁的本服务
进程；途中目录被换成越界链接等检查—使用竞态按 plan/04 §4.1 的"已接受风险"处理。

**残留（2026-11-25，R9 之后仍未处理；2026-11-26 R10、R11、R12 与 2026-11-27 R13、R14、R15、2026-11-28 R16、2026-11-29 R17、2026-11-30 R18、2026-12-01 R20 增补、2026-12-02 R21 更新、2026-12-03 R22、R23 与 2026-12-04 R24 增补；Develata 已于 2026-12-04 全部签认（D3）；D3：本版本引入的问题与承诺修复而未修复的问题
之外，v0.10.4 既有的问题一并列于此）**：
- **"P 不存在"与改名之间的窗口**（R16，OUT_OF_MODEL（M1），b94d676 起即如此，Develata 2026-12-04 D3 签认）：判断 P 不存在之后、改名之前
  在 P 处建的链接会被改名替换。
- **临时文件已不在时的内容核对跟随 P 处的末级链接**（R16，PRE_EXISTING，Develata 2026-12-04 D3 签认）：链接目标 Q 的字节与提交的内容相同
  时，记为 `AlreadyInPlace`、清标记，链接留在原处。
- **T 的路径指向了另一个 inode**（R16，Develata 2026-12-04 D3 签认）：不分步的发布与 `rebuild-report` 失败时仍按名字删除 T；临时文件名
  唯一，需要路径碰撞才会发生。
- **阻塞线程池上的等待环**（R16，库层面，Develata 2026-12-04 D3 签认）：同一进程内，持锁者完成提交还需要一个阻塞任务；随 CLI 发行的
  入口到不了这种情形。
- **同一 P 的两次首次创建、umask 不同**（R16，PRE_EXISTING，Develata 2026-12-04 D3 签认）：后一次可能装上更宽的权限。
- **权限位没有属主读位的旧 T**（R16，PRE_EXISTING，Develata 2026-12-04 D3 签认）：改名失败后 T 带着 P 的最终权限；若其中没有属主读位，
  下一次提交打开 T 在收紧之前就得 `EACCES`。
- **NFS 与其它网络文件系统不受支持**（R17 / P1，取代 M3 的两条 NFS 残留；R18 / S1 更新，Develata 2026-12-04 D3 签认）：输出树必须在本地
  文件系统上，所有 NFS 配置都不受支持。带服务端锁的 NFS（默认）上测得的结果是发布以 `cannot lock the temp file <T>: Bad file
  descriptor (os error 9); nothing was renamed` 失败关闭、标记保留；`local_lock=flock|all` 上锁可能成功，同样不受支持（`ENOLCK`、
  `EOPNOTSUPP` 的挂载停下，但这两个 errno 本地文件系统上也可能出现，先核对挂载类型）。从 NFS 移到本地是要求加交接、不给命令（S1：
  写入者全部停下、从 NFS 服务器的底层文件系统复制、接收端以 root 运行、目标是新的空目录、切换前逐个文件比较路径、字节、数字属主
  属组、权限与访问 / 默认 ACL；runbook 由实现者 B 维护）。
- **T2 之前登记的含控制字符的路径**（R20 / T2，PRE_EXISTING，Develata 2026-12-04 D3 签认）：R20-1 只阻止新登记；升级之前登记的
  `local_path` 或 `local_pending_rename` 里若有控制字符（例如 tab），这些记录一律停下交接——runbook 以只读、只按记录 id 的查询列出
  它们（`char(9)` / `chr(9)` 等，不手打路径），在任何会输入或触碰该路径的步骤之前（runbook 由实现者 B 维护）。R21 起二进制也拒绝：
  `rebuild-report --to-registered-path` 对这样的路径停下交接（R21-2），hint 不再印出路径（R21-3），`publish --from-record` 不接受配置里
  没有的键（R21-1）。
- **ACL 不能保留与 T 的不可改标志只由交接处理**（R22 / X2，DR-R22-7，Develata 2026-12-04 D3 签认）：这两种拒绝，runbook 只在服务容器里
  看 T 的权限与 P 的数字属主、属组，写进 handoff，然后停下交接，不给 `chown`、`setfacl` 或清标志的命令：看 ACL 要 `getfacl`（服务镜像
  里没有），清标志要宿主路径与 `CAP_LINUX_IMMUTABLE`，不看 ACL 就改 P 的属主可能让别人读到原来读不到的报告。处置由接手的人在宿主上
  做。
- **身份核对的范围**（R22 / X1，Develata 2026-12-04 D3 签认）：
  - 只在 v0.11 镜像下用：回滚第 5 步换回 v0.10.4（没有 `database-identity`）之后不再核对，恢复出的库由第 4 步的库名核对与第 6 步
    固定的 `data/` 切换保证。
  - SQLite 比较宿主上的 `stat` 与服务容器里的 `st_dev` / `st_ino`，要求宿主看到的就是服务挂载的那个文件（Linux 宿主上的绑定挂载或
    本地具名卷）；其它挂载上两边可能不同，结果是停下。宿主一侧只在 Linux 容器里模拟过。
  - PostgreSQL 两边相等只在 16 上测过；标记里的启动时刻是 `extract(epoch …)::text`，其它版本或会话设置下两边的文本若不同，结果是
    停下。只能经 compose 网络访问的库，宿主上的 psql 到不了，核对行停下；把回滚说明里 `docker run -it` 的临时容器当作 psql 放进
    `$(…)`，没有 TTY 也会失败而停下。
  - PostgreSQL 的核对与 `pg_dump` 是两次连接（R23 / AC5）：条件 6 之内两次到达同一台服务器；多地址或负载均衡的主机名在条件 6
    之外，固定端点需要新机制，不在本版本。
  - 服务的 `DATABASE_URL` 是带 `mode=rw` / `mode=rwc` 的 SQLite `file:` URI 时，只读打开被拒绝，核对停下（R23 / AD6）：这种写法
    不受支持。
  - `database-identity` 转述的驱动错误（例如 SQLite 的打开错误）不对控制字符转义（R23 / AD4）；任何非零退出都是停下。
  - SQLite 的回滚只支持 `./data` 以目录绑定挂载到 `/app/data`：具名卷或 `data` 是链接时停下交接（R24 / 第 19 轮）；具名卷的原地
    切换需要新步骤，不在本版本。
- **第 20 轮的运维手册未改项**（R24 之后，PRE_EXISTING，都是失败关闭或不丢数据；Develata 2026-12-04 决定按已评审的手册发布，
  发布后单独修，D3 签认。v0.11.0 随附的手册带着这些项；发布后的补丁（合入 main 之后）修订：`data-upgraded` 先核对、宿主 `data` 是
  挂载点时停下、核对只看标准输出并说明 `COMPOSE_STATUS_STDOUT` 在三条身份命令里只会让整值比较误停、`migrate check` 不再用来判断能否写入）：
  - 上一次回滚留下的 `data-upgraded/` 还在时，第 6 步的 `mv data data-upgraded` 把当前库目录移成 `data-upgraded/data/`，手册说
    升级后的库留在 `data-upgraded`，会让人看错那一代；已有的库文件没有被覆盖；`data-upgraded/data` 已存在且非空时 `mv` 报错、`&&` 停下，为空目录时它被当前的 `data` 替换。
  - 宿主上的 `data` 本身是挂载点时，第 6 步第一条 `mv` 报 `EBUSY`，`&&` 跳过第二条，什么都没移动；这种布局的回滚要人工处理。
  - `COMPOSE_STATUS_STDOUT=1` 把 Compose 的进度写进 stdout，身份核对打印 `STOP`（误停，不会误放行）；显示服务 URL 那一行说"显示一行"，
    没说只数 stdout。
  - 回滚第 4 步关于 sidecar 与旧版 `migrate check` 退出码的说明不准：恢复目录不可写时 `migrate check` 也可能成功；写入能力由
    第 5 步的写事务把关。
  - 测试 `a_hard_linked_database_is_refused_until_it_has_one_name` 读环境里的 `DATABASE_URL`；这是在进程内调用命令、执行到选库且没有
    隔离环境的 CLI 测试的共同前提（去掉首尾空白后非空时它优先于配置与 `--db-path`），CI 跑 CLI 测试的 job 不设这个变量；不改。
- **`COMPOSE_STATUS_STDOUT=0` 前缀会改变 Compose 的插值环境**（发布后补丁的复审发现，本地候选已修）：回滚第 3 步保存
  `publish-maintenance` 结果的命令与 S1 的哈希命令以 `COMPOSE_STATUS_STDOUT=0 docker compose …` 运行；`.env` 若在 `DATABASE_URL`
  里引用这个变量，这两条命令解析出的库可能不是身份核对看到的那个。现行手册两处均使用 `docker compose --progress quiet`。Docker 验收从手册读取两段命令，在独立服务验证数据库身份、两次 maintenance JSON、哈希内容和失败退出码。[脚本](../../docker/runbook-compose-test.py)
- **SQLite 上 freeze 按文本比较来源时间与窗口边界**（PRE_EXISTING，R3E 已接受，见 [plan/03](../plan/03-ai.md) 的 fresh 窗口一段；
  第 20 轮复现，Develata 2026-12-04 D3 签认）：SQLx 把时间写成去掉小数尾零的 RFC 3339 文本，同一秒内 `….12Z` 按文本排在 `….121Z`
  之后，所以与窗口上界或下界同一秒的来源时间可能被本次 freeze 排除。空快照把记录退回 `pending`、退还尝试次数；文章仍在窗口内时
  参加下一次 freeze，在下界被排除的可能已经出窗。PostgreSQL 按 `TIMESTAMPTZ` 精确比较，不受影响。
- **step 3 的遗留 `.exit` 与并发编号**（R17 / P3，PRE_EXISTING，低，Develata 2026-12-04 D3 签认）：step-3 的编号只看 `.json`，遗留的
  `.exit` 会被覆盖；两个同时运行的 shell 可能取到同一编号。
- **去掉属主读位的 umask**（R15 / L1 第 10 轮 (4)，L2 支持模型之外，Develata 2026-12-04 D3 签认）：umask 去掉属主的读位（例如 `0477`）时，
  T 以 `0200` 创建；写入用创建时的描述符完成，但 Linux 上提交以 `O_RDONLY` 重新打开 T，非 root 进程得 `EACCES`，提交（与之后每次
  maintenance）一直失败，标记保留。
- **管理员与发布并发修改 P 的 ACL 或权限**（R15，L2 支持模型之外，Develata 2026-12-04 D3 签认）：R15-3 只比较 P 的两次 ACL 读取；两次
  读取之外（之后到安装之前，或只改权限位）的修改不会被发现，替换可能用上过时的结果。
- **发布会替换 P 处稳定存在的 FIFO 或其它特殊文件**（PRE_EXISTING，Develata 2026-12-04 D3 签认）：P 处（按 `lstat`）既不是普通文件也不是
  链接时，发布按新报告处理（默认创建权限），改名覆盖 P 处的 FIFO、socket 或设备节点（`rebuild-report --output` 拒绝它们，R11-5）。
- **ACL 分支不带特殊权限位**（R14，Develata 2026-12-04 D3 签认）：P 有 ACL 而被复制时，ACL 的安装是对临时文件的最后一次权限修改，不再
  chmod，P 的 setuid / setgid / sticky 位不带到新文件上（K-d / K-e 的代价）。
- **只有权限位的 P 换了属主或属组**（R13，取代 R11 的"`0640` 的读者"，Develata 2026-12-04 D3 签认）：P 没有扩展 ACL 时，替换复制权限位，
  属主与属组却是写入者的（自 B6 起改名替换即如此）。替换之后组权限位作用于写入者的属组，而不是 P 原来的属组；P 原来的属主不再是
  属主，按组或其他人的权限位访问。不在 setgid 目录里时，依赖旧属组或旧属主的读者会失去访问，写入者属组的成员可能得到访问。
- **R11-1 的不一致与解析不出的暂存目录没有脚本化的出口**（R13 / J2，Develata 2026-12-04 D3 签认）：回滚第 3 步遇到"now resolves to the
  directory …"或暂存目录"cannot be resolved"时停止，回滚等人工处理；`publish-maintenance` 持续 exit 1，导出保持失败关闭。
- **删除共享的年份目录会丢失只存在其中的报告**（R13，PRE_EXISTING_R11，Develata 2026-12-04 D3 签认）：P 所在的共享目录（例如链接当前
  目标下的 `2026/`）被删除后，按 OS 错误重建该目录、重跑只恢复仍有标记的记录；已清标、唯一副本在该目录里的其它记录的报告随之
  消失，盘点与导出只看标记，不会发现。
- **`ENODATA` 可能表示"对调用者不可见"**（R13，Develata 2026-12-04 D3 签认）：getxattr(2) 允许以 `ENODATA` 表示属性对调用者不可见
  （例如安全策略或跨文件系统）；R13-1 把它当作 P 没有 ACL，移除临时文件继承的访问 ACL、只设权限位。
- **Linux 宿主的 bind mount 未验证**（R13，Develata 2026-12-04 D3 签认）：R13-1 的测试在 Docker 管理的 ext4 卷上以 root 运行（另在
  macOS 宿主的 bind mount 上确认不支持 ACL 时跳过）；scheduler 实际使用的 `./output:/app/output` 在 Linux 宿主上的 ACL 行为（文件
  系统、挂载选项、UID 10001）没有实测。
- **macOS 等非 Linux Unix 上不复制 ACL**（R12，Develata 2026-12-04 D3 签认）：R12-1 只在 Linux 上复制访问 ACL；macOS 与其它 Unix 的替换
  仍只带权限位（Windows 见 plan/04 §4.1）。缓解：在报告目录上设默认 ACL，新文件按它继承。
- **挂载别名的误拒**（R12，fail-safe，Develata 2026-12-04 D3 签认）：R11-1 比较的是规范路径字符串，经两个挂载别名（macOS firmlink、Linux
  bind mount）到达同一目录时会被判为不一致而拒绝；标记保留，不会误改名。
- **FIFO 测试的析构可能留下阻塞的读线程**（R12，Develata 2026-12-04 D3 签认）：`rebuild_report_refuses_an_output_that_is_a_fifo` 的析构在
  测试失败时另起线程以读方式打开 FIFO，没有写入者时该线程一直阻塞（只影响测试进程，进程退出时结束）。
- **Windows 上 `rebuild-report` 不 fsync 目录**（R12，Develata 2026-12-04 D3 签认）：目录 fsync 只在 Unix 上；原生 Windows 上持久性只及于
  文件数据。
- **临时文件路径上是特殊文件**（R11，PRE_EXISTING_R9 或更早，Develata 2026-12-04 D3 签认；R14-1、R15 更新）：Linux 上 `commit_temp` 现在
  要求临时文件是只有一个名字的普通文件（`lstat` 与描述符上的 `fstat`、`st_nlink == 1`），否则拒绝、保留标记；其它 Unix 仍只凭
  `symlink_metadata` 就设权限并改名（chmod 跟随链接、不看链接数），也不加锁。临时文件已不在时，P 处若是设备节点，以 `O_NONBLOCK` 打开它在核对描述符类型之前就可能有副作用（不变）。
- **lease 的起点**（R11，PRE_EXISTING_R9 或更早，Develata 2026-12-04 D3 签认）：两种方言的提交时刻都在晋升文章之前取样；行锁等待超过一个
  lease 时，一次新鲜的提交可能已经越过 maintenance 的截止时刻。回滚在停写之后等满一个 lease，仍然成立。
- **未发送的本地副本**（R11，PRE_EXISTING_R9 或更早，Develata 2026-12-04 D3 签认）：没有发送候选的 `stored_local` 记录不在导出之列；回滚
  之后 v0.10.4 可能为该日期选中有重叠的文章。
- **Windows 上 `AlreadyInPlace` 不 fsync P**（R11-2，Develata 2026-12-04 D3 签认）：只读句柄不能 `FlushFileBuffers`，该分支在 Windows 上
  不同步 P 的数据。
- **B1 的行版本可能重复**（R10，Develata 2026-12-04 D3 签认）：行版本是 `updated_at` 与两个计数。释放退还 claim 的计数，而另一台机器的
  墙钟回拨、恰好写回旧的 `updated_at` 时，版本与取证时相同，基于旧证据的确认能写进去。settle 的"未判定"刷新（只动 `updated_at`）
  也会让一份仍然有效的确认一直以 `Stale` 被拒，需重新取证。
- **500 条持续失败的改名**（Q8，Develata 2026-12-04 D3 签认；R11-6 更正措辞）：每次 maintenance 按提交时刻取最早的 500 条；恰好 500 条
  一直失败就足以让第 501 条起永远轮不到（事件只计数；`publish-maintenance` 把它们列为 `not_taken`）。
- **owner / repo 只差大小写的 `--target`**（Q10 d，Develata 2026-12-04 D3 签认）：沿用固定 HEAD 只在 `--target` 与配置的身份逐字节相同时；
  只差大小写时按另一目的地处理，HEAD 读两次（R11-6 更正措辞：读的是同一仓库，但第二次读取可能落在另一个提交上——取证时展示的
  HEAD 与确认所核对的提交可以不同）。
- **`--commit` 不必在配置的分支上**（E2，Develata 2026-12-04 D3 签认）：运维给的 H 不核对是否可从分支到达。具体情形：批量写入已建出
  commit、但 ref 更新失败——该 commit 里 P 是候选，`--found --commit` 会记下一份分支上并不存在的回执。
- **手写路径的拒绝时机**（Q2，Develata 2026-12-04 D3 签认）：不规范的 `--path` 在读取任何远端之前被拒，但在写入方式打开存储（迁移、登记
  配置版本）之后。
- **父目录 fsync 失败后的重试**（Q5，Develata 2026-12-04 D3 签认）：为报告新建目录后 fsync 父目录失败，本次暂存失败；下一次重试时目录已
  存在，不再新建，也就不再 fsync 父目录。并发的 `AlreadyExists` 分支（另一进程刚建好该目录）同样跳过。
- **Trees 列表 `truncated` 而条目在其中**（Develata 2026-12-04 D3 签认）：不改。GitHub 截断只会漏掉条目，列表中出现的条目是准确的；找不到条目且列表被截断时
  才是错误（"无法检查"），不是缺失。
- **未发布构建迁移过的数据库不受支持**（F1，Develata 2026-11-26 的决定；作为说明列于此）：已发布的 v0.10.4 止于迁移 0007，`unverified_write_path` 到 0010 才出现，所以已发布的
  数据库里不可能有记录写入了不规范的 P，也不可能有 R9 之前格式的临时文件名（不带内容 blob id，临时文件不见时一律按 `Missing`
  处理）。被未发布构建迁移过 0007 的数据库不在支持范围内；本版本不为它们做代码处理。
- **回滚中旧版首次重新抓取的文章**（E1 / 审查 B10；Develata 2026-11-25 的 E1 决定将其列为残留）：回滚到 v0.10.4 时，标记脚本只能
  标记恢复后数据库里已有的文章（导出中仍缺的输出 "article not in this database"）；第二次标记之后才由旧版首次重新抓取（ingest）的
  同一篇文章（例如抓取时源暂不可用，之后又出现）在旧库里没有任何抑制记录，可以再次被选中发布。runbook 要求在旧版重新启用发布之前
  逐条处理每一行 "article not in this database"：等待抓取后重跑标记，或在交接中明确接受该风险（runbook 由实现者 B 维护）。分类：
  回滚流程的残留（旧版代码不改，旧版一侧无法关闭）。
- **同分类两个进程写同一本地路径**（历史 PRE_EXISTING，本地候选已通过[最终安装守卫](#精确续跑与持久报告产物)修复）：同一分类的两个进程在同一路径上先后提交时，较早的 claim 者可能在较晚者之后
  才改名，旧报告覆盖新报告（直到下一次该路径的写入）。`superseded` 按提交顺序判定，maintenance 不丢弃最后提交的报告——这一点
  到 R10-1 才成立：e32581d 上 SQLite 的毫秒量化仍会在秒末让两次提交同值、按 id 判定，可能丢弃最后提交者的临时文件；
  两个进程各自的即时改名之间仍没有围栏。v0.10.4 有同样的竞争（直接写文件）；正常调度不会并发同一分类的同一日期。分类：既有问题。
- **宿主停机期间滚出 feed 的文章无法回填**（**PRE_EXISTING**）：RSS / Atom 只提供当前窗口内的条目，宿主停机期间被推出 feed 的
  文章之后抓不到。v0.10.4 相同。分类：既有问题，与本 ADR 的发布机制无关，列于此，Develata 2026-12-04 D3 一并签认。
- **授权之后的窗口**：授权通过之后、请求到达 GitHub 之前被接手的，lease 本身无法排除。GitHub 只检查请求自身的条件——单文件 PUT 的
  `sha`（必须是被替换文件当前的 blob；创建时不带 `sha`，文件已存在即被拒）与 ref 更新是否快进——因此只有接手者**已经**改动了该文件
  或分支时这次请求才会被拒；接手者尚未写入时，这次请求会被接受，随后接手者的恢复比对按 C 处理（本次的 blob 在授权时已加入 C）。
  接手需要接手者看到 lease 已过期；本 worker 在远端 deadline（lease 的 80%）时丢弃请求的 future，但请求到达 GitHub 的时刻没有上界，
  两机时钟也可能不一致，所以这个窗口不能靠时间余量排除。彻底关闭需要目的地一侧的围栏令牌（fencing token），GitHub 不提供，不在本 ADR 范围。
- **缺失全靠运维**（R8 D1）：每条没有找到的有记录写入与每条旧行都持有其文章，直到运维以 `publish-audit` 确认；与其共享文章的快照
  （包括升级前已冻结的）随之等待。运维负担随未决写入的数量增长；settle 每次至多查找 10 条、报告至多 500 条旧行。
- **旧行要人工辨认文件**：`--found` 要求普通文件的树条目，不比内容（v0.10.4 渲染的字节可能不同）：文件是否就是那份报告由运维据证据
  判断。确认之前，另一分类的发送可以覆盖旧行的文件（旧行不占用目的地；确认时的占用复查会拒绝已被他人持有的目的地）。`--commit` 不核对
  该提交是否在（配置的或 `--target` 的）分支上；有候选的记录以 `--commit` 指定的提交同样不核对（R9 E2：候选 blob 已把范围限制在本记录
  授权过的内容）。
- **历史读取的范围**：settle 与 `publish-audit` 读"首次授权 − 1 天"以来至多 10 个触及 P 的提交；更早的落地（时钟偏差超过一天）或被
  改写的历史（force push）不在其中，结果是不出结论（交给运维，运维可用 `--found <ID> --commit <SHA>` 指定该提交，R9 E2），不会误判
  找到。
- **D2 的临时文件**：提交之前崩溃留下的临时文件（含报告内容、0600 隐藏文件）不自动清理；提交之后的临时文件由 maintenance 改名或丢弃。
- **D2 的外部删除**：临时文件被外部删除、目标路径上不是提交的内容时，保留待改名标记并在每个阶段入口的 maintenance 报告
  `publish_local_file_missing`，需运维 `rebuild-report --publish-id <id> --to-registered-path`（R9 Q5；R21-2 之前为
  `--output <P>`）；maintenance 不自动重新生成。渲染相关的
  配置（显示名、模板）若在提交之后改过，重建的字节与临时文件名里的 blob id 不同，标记与事件会一直保留，直到同一路径上更晚的存储
  使其 `superseded`（丢弃、清标记）；运维接受时可以手工清空该行的 `local_pending_rename`。
- **规范的远端路径只在发送时检查**（R9 Q2）：`join_path` 拒绝含空段或 `.` 段的最终路径（`render_relative_path` 不做规范化，空段与
  `.` 段原样到达 `join_path`；`a_path_that_is_not_canonical_is_refused_before_any_read` 覆盖 `//` 与 `/./`），而 validate-config 只拒绝
  `..`、`\`、绝对路径与盘符（据 `validate_path_template` 的代码，未另加测试）；因此 `{CATEGORY_KEY}//{date}.md`、`./{date}.md` 这类模板
  （或前缀中间的 `//`）通过校验，到远端阶段才以 `invalid_path` 失败（发送之前、授权之前，不写任何东西）。只本地发布不受影响。
- **持久提交的范围**（R8 P7）：PostgreSQL 只在发送授权与本地提交两处强制 `synchronous_commit = on`；其余事务在 `off` 下仍可能在服务器
  崩溃时丢失已确认的提交——丢失的 settle 找到 / 终态推进只会让下一次运行再核对一次，不会重复发布。
- **限流冷却的范围**（R8 P9）：同一次顶层运行内的各分类共享；不同进程之间只靠单调的 `next_attempt_at`（逐行），远端阶段自身的限流
  处理不变（R1-P-S12）。
- 目标漂移守卫逐字节比较身份：只改 owner / repo 的大小写会让现存 `stored_local` 记录按漂移失败（R5-8 只用于占用比较）。
- 公开的 `GitHubTarget::with_client` 接受调用方的 Octocrab：文档要求它不重试（默认 `Simple(3)` 会重发 5xx / 429 与传输失败的请求），
  但 Octocrab 不暴露其重试配置，构造器无法检查；仓库自身只用关闭重试的构造器。
- 回执串无法区分分支与路径的边界（`release` + `2026/x.md` 与 `release/2026` + `x.md` 同串），R5-5 可能误判占用。
- 远端路径已规范（R9 Q2）：`join_path` 拒绝含空段、`.`、`..` 的最终路径，手写的 `--path` 同样检查，因此本版本**新写入**的 P 与
  回执不再有 `news/./day.md` 这类别名；更早版本存下的回执保留其拼写，与规范拼写在占用比较中仍是不同的键。本地路径仍按存储的拼写
  比较（见下文 B2 一条）。
- 0010 与 0011 的 down 只做存在性与配对检查，未像 up 一样钉内容哈希。
- 非 GitHub 目标的默认 `find_published` 返回 `Ok(None)`，被当作缺失（默认的 `find_remote_blobs` / `head_commit` / `remote_blob_at` /
  `inspect_remote_path` / `path_history` 返回可重试错误，不出结论）。
- 私库权限丢失时 Contents 的 404 被当作文件缺失（settle 不据此释放，只是找不到）；`publish-audit` 的 Trees 读取在权限丢失时报错，
  条目显示为 `unknown`（R9 Q10），不再显示为 `absent`。
- PostgreSQL 终态推进的提交结果未知时（回执已落库、客户端收到错误），本次运行报告失败；下一次运行的状态是 `published_remote`。
- B2 比较的是存储的拼写：大小写不敏感卷上的别名与符号链接别名不在此列（同一日期的碰撞由 §4.1.1 的 preflight 覆盖）；提交过路径的
  记录（任何状态，包括之后远端阶段失败的）继续持有该路径，另一分类需改开路径模板。
- 同一路径上连续 8 次授权都未出结论的记录以 `remote_candidates_full` 计预算，最终成为 failed-unknown，等待 settle 或运维。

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
  使它们进不了之后的报告，直到运维对该日期重跑 `publish --date <那天>`（R21-1 起 `publish --from-record <该记录的 id>`；续跑或失败后释放）或人工把记录置为 `failed`。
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
     可能已落地而回执未落库。行上有 `unverified_write_path` / `unverified_write_blob_shas`（R5-2 / R6）时，以它们为准：在目标
     分支 HEAD 上取该路径处的 blob（GitHub `GET contents/<path>?ref=<branch>` 的 `sha`），属于该集合即已落地。**没有这两列时停下
     交接**（R22-5，W1；R23 删去了比对本地文件的指令，AD3；runbook 由实现者 B 维护）。**已存在则不要置 `failed`**：其文章已在远端发布，置 `failed` 会释放归属、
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
       unverified_write_authorized_at = NULL, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = <id>
       AND state = '<第 1 步的 state>' AND render_version = <第 1 步的 render_version>
       AND updated_at = '<第 1 步的 updated_at 原文>' AND render_version IN (SELECT id FROM
       rule_versions WHERE kind = 'render' AND version_tag LIKE 'force-%') AND (lease_expires_at IS NULL OR
       julianday(lease_expires_at) < julianday('now')) RETURNING id;` → 恰好一行 `COMMIT;`，否则 `ROLLBACK;`
     - PostgreSQL（`updated_at` 为 `timestamptz`，psql 输出带时区偏移与微秒，原样抄回即精确相等）：
       `BEGIN; UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
       last_error_kind = 'operator_failed', unverified_write_path = NULL, unverified_write_blob_shas = NULL,
       unverified_write_authorized_at = NULL, updated_at = now()
       WHERE id = <id> AND state = '<第 1 步的 state>'
       AND render_version = <第 1 步的 render_version> AND updated_at = '<第 1 步的 updated_at>'::timestamptz
       AND render_version IN (SELECT id FROM rule_versions WHERE kind = 'render' AND version_tag
       LIKE 'force-%') AND (lease_expires_at IS NULL OR lease_expires_at < now()) RETURNING id;` → 恰好一行 `COMMIT;`，
       否则 `ROLLBACK;`
     第 3 步的 state 必须是第 1 步读到的那一个（四个非终态之一），不要改回 `state IN (…)`：那样会接受核对之后才到达的状态。
     同时清空 `unverified_write_path` / `unverified_write_blob_shas` / `unverified_write_authorized_at`：`operator_failed` 的行不再
     占用目的地，也不应留下候选或授权时刻（R6 的不变量）。
  4. 再按需重新 `publish --from-record <id> --force`（R21-1：分类与日期取自该记录；此前写作 `publish --date <那天> --force`）。
  按记录 ID（或原 render version）定向续跑的入口（如 `publish --record <id>`，沿用原目标与快照）列为后续行动；R21-1 的
  `--from-record` 只取记录的分类与日期，不是这个入口。R8 P4（Develata
  批准为只读）：带恢复标记、lease 已过期的 `stored_local` force 记录（例如远端成功、回执写入失败，审查 #5）不必走上面的手写步骤——settle
  只读找到即推进为 `published_remote`，否则 `publish-audit --found` / `--absent` 确认；它从不被重新发送（恢复判定为缺失之后接着发送可能
  覆盖别人的文件）。上面的步骤只用于不带恢复标记的中间态 force 记录；其中第 2 步没有候选列的（`stored_local`、行上没有
  `unverified_write_path` / `unverified_write_blob_shas`）停下交接，不复制 `local_path`（R22-5）。
- **已知限制：旧版 `stored_local` 记录的本地字节（R1-P-S10，B8）**。`f420d95` 及更早版本渲染时用调用方时间生成本地文件，
  另一次采样写入 `rendered_at`；升级后远端阶段与 rebuild-report 从 `rendered_at` 重渲染，因此模板含 `{generated_at}` 时，
  升级前已 `stored_local` 的记录推到 GitHub 的字节可能与本地文件不同（相差的只是该时间戳），0008 也没有原时间可供恢复。
  字节一致保证只适用于新版首次渲染的记录；不做自动比对。
- **已知限制：存量 Contents 回执只比对 blob sha（R1-P-S3，部分处理）**。远端阶段的幂等 / 歧义核对按 Contents API 的 `sha` 比对，
  不检查目标树条目的 `mode` 与类型（Contents API 会解引用指向仓库内普通文件的 symlink）。settle 与 `publish-audit --found` 已在回执
  所指的提交上经 Trees API 核对条目类型与 mode（R8 P6；R9 Q3：settle 的找到也走同一个 `candidate_at`，Contents 只用于缩小查找）；
  远端阶段只接受候选 blob，误判的代价是把恰好内容相同的 symlink 当作已落地。一个 200 但无 `sha` 的响应已按协议错误处理（R1-P-S1）。
- 新依赖：`jiff`（IANA 时区；内置 tzdb）、`sha1`（git blob id，lockfile 中已有同版本）。

### 后续行动
- 交付前旧快照的自动收尾已另立 [ADR 0014](./0014-stale-snapshots.md)，默认关闭。存储至本地后的记录仍需核对送达证据。
- 按记录 ID 续跑 force 记录已由独立的 `publish --resume-record` 实现。旧记录缺少证据时拒绝重发。[契约与验收](../plan/04-publish.md#按原记录精确续跑)
- 旧版遗留的 active force trace 修复（R1-P-S6 前半，后续）：B10 之前的版本在空库首次 `--force` 时会把 `force-…` render 行
  建成 `active`，0008 之后普通发布仍会选中它。识别并恢复明确的 `default` 规则需要迁移或启动期修复，另行设计。人工修复
  （同一事务内）：`UPDATE rule_versions SET status = 'superseded' WHERE kind = 'render' AND status = 'active' AND version_tag
  LIKE 'force-%';` 然后 `UPDATE rule_versions SET status = 'active' WHERE kind = 'render' AND version_tag = 'default';`
  （若无 `default` 行，下一次发布会自行登记）。引导现已拒绝盖上非 active 的版本（R1-P-S6 后半）。
- 远端阶段的幂等 / 歧义核对也在固定 commit 上经 Trees API 核对条目类型与 mode（R1-P-S3；`publish-audit` 与 settle 已做到，R9 Q3）。
- 本地写入改为基于目录句柄（`openat` / `renameat`）以消除输出根内并发写者的 TOCTOU（R1-P-B4，见 plan/04 §4.1）。
- ~~单报告批次走 Contents API，不在本 ADR 的幂等范围内。~~ 已补（2026-11-22，R1-P-S2）：单报告路径在 `GET contents?ref=<branch>`
  取到的 blob sha 与本地 git blob sha 相同时，先按固定 HEAD commit 复核（`find_published`），一致即以该 HEAD commit 记回执、
  不发 PUT（也就不需要写权限）；HEAD 已移动且不含该 blob 时照常 PUT，`sha` 取自固定 HEAD 复核（现有 blob 或缺失，R3F-S2）。这覆盖了"批量回执部分落库后中断、重跑只剩一条报告"
  的恢复。

## Links

- 代码：`migrations/{sqlite,postgres}/0008_publish_stage_budget_and_item_article_index.*.sql`、
  `0010_publish_unverified_write_blob.*.sql`（R5-2）、`0011_publish_unverified_write_candidates.*.sql`（R6）；
  `crates/publish/src/target.rs`（`remote_blob`、`find_remote_blobs`、`batch_is_atomic`、`local_path`、`remote_path`、
  `head_commit`、`remote_blob_at`、`inspect_remote_path`、`path_history`、`for_destination`、`stage_local` /
  `commit_staged_local`）、`crates/publish/src/local.rs`（R8 D2）、`crates/publish/src/deadline.rs`（`with_request_deadline`）；
  `crates/storage/src/pool.rs`（`synchronous = FULL`，R8 P7）；
  `crates/storage/src/repo/publish_record_sql.rs`、`publish_record_impl.rs`（`authorize_remote_write`、settle）、`publish_item.rs`；
  `crates/runtime/src/flows/publish/remote.rs`（`LeaseGuard`、`release_decision`、R9 Q11 `rate_limited_send`）、`settle.rs`（R9 Q3
  `candidate_at`、`locate_candidate`）、`audit.rs`（`publish-audit`）、`store_local.rs`（B2 / R8 D2：`commit_local_store`、
  `complete_pending_renames`）、`freeze.rs`、
  `crates/cli/src/commands/publish_audit.rs`、
  `report_date.rs`；`crates/publish/src/github.rs`（`head_contains_blobs`、`git_blob_sha`、`read_response_body`）
- 计划：[plan/04 §2、§4.2](../plan/04-publish.md)、[plan/08 §6.1](../plan/08-state-machines.md)、
  [plan/11 §4.1](../plan/11-error-and-recovery.md)、[plan/15](../plan/15-retry-exhaustion-and-reclaim.md)、
  [plan/05 迁移表](../plan/05-storage.md)
- 验收：[acceptance-cases/pipelines/04-publish-local-and-github.md](../acceptance-cases/pipelines/04-publish-local-and-github.md)
- 相关 ADR：[0002](./0002-stage-driven-lease-claim.md)、[0003](./0003-publish-snapshot-immutable.md)、[0005](./0005-storage-pool-dual-dialect.md)

### 精确续跑与持久报告产物

2026-12-12 维护者确认，按 ID 恢复须保留原报告字节，旧记录证据不足时明确拒绝重发。独立的 `publish --resume-record` 使用指定 ID、原冻结快照、原发布目标和既有阶段预算；`--from-record` 保持按分类和日期重新调用的兼容语义。

SQLite 与 PostgreSQL 共用同一记录级产物模型。运行时在创建记录时固定渲染输入和目标，文章集合在 freeze 成功时确定，首次成功 render 把产物和阶段推进作为一次事务提交。这样每份日报多存一份正文，后续落盘、推送、恢复可以按 ID 读取并验摘要。只存摘要无法在文件缺失时交付字节；事后按当前配置重建会把标题和模板变化写进旧报告。读回远端不确定结果继续复用现有的按固定提交取证和带行版本的确认事务。[当前契约与限制](../plan/04-publish.md#按原记录精确续跑)

同一登记路径的最终改名和提交顺序核验共用数据库锁，普通发布、精确续跑与维护均经过该边界。渲染与临时文件写入在锁外，安装、目录同步及改名标记确认在锁内。取消调用方时，在途安装任务持锁直到得到文件结果。SQLite 的其他写者可能受慢盘影响，PostgreSQL 按路径串行。已有大小写或符号链接别名按登记拼写判定。
