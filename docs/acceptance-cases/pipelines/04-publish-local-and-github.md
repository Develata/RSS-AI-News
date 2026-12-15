# AC-P-04: Publish 本地 + GitHub 发布流水线

## 功能描述

按 `(category, report_date)` 维度组装一份发布报告：init → snapshot freeze → render → store-local → publish-remote 五阶段。
每阶段独立 lease 推进 `PublishState` 状态机，snapshot 冻结后保证 `rebuild-report` 可字节相等重建。

面向场景：每日定时触发 `publish` 子命令，或 `run` 的最终段；可 `publish-all` 一次跑全部分类。

## 验收标准

### 筛稿与新日报

[J-75 和 J-76](../../operations/user-journeys.md) 的 `daily_freeze_waits_for_overlapping_prefetch` 及 PG 对应用例在真实 Jev 环回请求和后续 LLM 请求处分别等待。检查同分类已就绪的另一篇未提前入报，受影响的发布退出 1 并提示 `ScreeningPending`，原记录仍可用且未扣重试，其他分类正常交付。完成后同日重跑，核对记录 ID、文件内容和条目集合。过窗和直送来源不阻塞，已发布记录不重开。

### 命中条件（success path）

- **init**：基于 `(category_key, report_date)` 幂等键创建/复用 `publish_records.Pending` 行
- **默认报告日期**：未给 `--date` 时取运行时刻在有效目标时区（`--timezone` / `[publish].target_timezone`）下的日期，非 UTC；未知时区 → 配置错误（exit 78），不写库
- **freeze**：将命中 `[publish].min_importance_score` × `include_unscored` × `candidate_window_hours` 的 article 冻结为 `publish_items`；
  - AI 路径：选 `ArticleState=ReadyForPublish`
  - AI-off 直通：`Persisted` article 在同 tx 内提升为候选（无需 ai_result）
  - AI 开关两条路径与 settle 均以同一闭区间筛选来源时刻。无发布时间时取发现时间，SQLite 旧数据的时区偏移和亚毫秒精度参与比较。
  - 候选为空 → 返回 `SnapshotEmpty`（不算失败）；记录回到 `pending`、退还 attempt，同日后续运行有新候选时照常发布
- **render**：snapshot_frozen → rendered；空 items 失败
- **store-local**：写本地文件 + 推进 article 到 `Published`（无远端目标时）/ 保持文章不动（有远端目标待 push）；
  - 分类 `path_template` override 生效
- **publish-remote**：批量提交一个 commit 覆盖多 publish_records；422 lost-update 自动重试一次；429 见失败条件（写入等待时保持状态、不计预算）；
  每个 GitHub 请求只发一次，客户端不透明重发（R3F-B1）
- **本地原子写**：临时文件 fsync 后 rename 覆盖；越出输出根的符号链接（父目录或目标）被拒绝
- **跨分类路径碰撞（运行时）**：`publish-all` 在首次写入前按本次报告日期渲染全部分类真实路径并查重；碰撞 → 报错退出，不打开存储（不建库、不迁移、不轮换 config）、不建 record、不登记规则版本、不落盘。
  比较忽略大小写与 Unicode 规范化差异（`ſ`/`s`、组合/分解 `é`，R3F-B3；`ß`/`ẞ`/`SS`，R4-6），且一个路径是另一路径的整段父目录也算碰撞（validate 同规则）
- **--force**：每次调用新建唯一的 `pending` render trace 行与新记录；force 行永不成为 active
- **path 防穿越**：含 `..` / 反斜杠 / 无日期 token 的模板在 validate 阶段就报错（详见 [./06-config-loading.md](./06-config-loading.md)）
- 远端 publish 成功后 article → `Published`；批次成功后 record → `PublishedRemote`
- **lease 按时刻判定**：SQLite 上 publish_records 的 claim / reclaim / sweep 用 `julianday()` 比较（lease 写入向上、now 向下取整到毫秒），lease 绝不提前过期；PG 用 `timestamptz`
- **重试预算按阶段计**：每阶段最多 `publish_max_attempts` 次 claim（`stage_attempt_count`，推进即清零）；`attempt_count` 为累计审计值
- **快照归属**：选稿排除已在其它未失败记录（活动快照）中的文章；freeze 事务内复查，输掉竞争 → 回滚、立即释放 lease、退还 claim，下轮不含该文章；记录 `failed` 释放归属；AI-off 下未被持有的 `ready_for_publish` 遗留文章可直接冻结
- **record 隔离**：`publish` 与 `publish-all` 的每个阶段（freeze / render / store-local / publish-remote）都只 claim init 得到的 `publish_record_id`；
  单分类 `publish` 不得领取或推进其他分类残留的记录。无 ID 的 `PublishFlow::freeze` 只领取 `category_key` 与选稿分类相同的
  pending 记录；按 ID 的 `freeze_record` 在 claim 的 SQL 中限定分类：分类不符的记录不被领取、不被改动（含被他人租用时），只读判定后 → `Failed { category_mismatch }`、不写快照（R1-P-S15 / R3F-S15）。例外：每阶段 claim 前的全局 maintenance
  （lease 过期 reclaim + 预算耗尽 sweep → `failed`）按设计作用于全表，不区分分类

### 失败条件（failure path）

- 任一阶段读库（候选读取、快照读取、冻结写入）遇可重试存储错误（pool timeout、SQLite busy、PG 40001/40P01 等）
  → 保持当前阶段态、释放 lease、计入重试预算（耗尽才转 `failed`），`last_error_kind` 为存储错误类别；
  下一次运行可继续推进。不可重试的存储错误 → `failed`
- store-local 目录不可写 → record → `Failed`，errors 表登记；命令 summary 该阶段 `verdict=failed`、`status=fail`、exit 1
- 远端 401，或无限流信号的 403 → `GithubAuthFailed`（终态，不重试）
- 单报告 Contents API：路径按段百分号编码、`ref` 编码为查询参数（中文 / 空格 / 保留字符路径可发布）；任何 GitHub 失败的消息含操作、状态、message 的固定词表摘要与 `x-github-request-id`（整值符合 GitHub 形状且不含 token 时）；服务端回显的自由文本不落库、不进事件
- 远端 403 且 `x-ratelimit-remaining: 0` / 带 `retry-after` / message 提到 rate limit → `GithubRateLimit`（可重试）
- 远端 429（及带限流信号的 403）→ `GithubRateLimit`，article 不晋升；该次尝试**不计预算**（退还 claim、state 保持 `stored_local`，
  最后一次预算也不转 `failed`，R3F-S12 / R4-4）；GitHub 要求的重试时刻（适用期限中最晚者，钳制 1 h）在未来时写入 `next_attempt_at`，
  到点前的运行 `NothingToClaim`；期限已到 / 已过（`Retry-After: 0`）时不写等待，下一次运行即可再领取
- 远端 422 non-fast-forward：同一次尝试内重试一次；第二次 422 为永久错误 → record `failed`（事件 `github_api_error`），文章不晋升；
  批量不删除候选，持久化 kind 为 `remote_write_unverified`（failed-unknown，文章在 settle 判定前继续被持有，R6）
- 远端 5xx / 传输失败 / 远端超时 / 409 → retryable：保持 `StoredLocal`、计本阶段预算（耗尽 → `failed`）；
  写请求之后的 5xx / 传输失败 / 超时先走下面的歧义写入核对，只有"确认未落地"才按此计预算
- 多报告批次重试：HEAD 已逐字节包含整批内容（上次 ref 更新落地、响应丢失）→ 不新建 commit，回执指向该 HEAD
- 单报告重试：分支上既有 blob 与本地内容一致且在固定 HEAD commit 复核一致 → 不发 PUT，回执指向该 HEAD
- 歧义写入（PATCH ref / PUT contents 后传输失败、5xx，或远端 deadline 切断）：释放前只读核对 HEAD，结果三分（R3F-S16）：
  - **核对成功且 HEAD 已含全部内容** → 记成功回执（`published_remote`）；只有这一种情况下"已落地的写入"在最后一次预算里也会成功；
  - **核对成功但 HEAD 不含** → 按原写入错误释放（计预算，最后一次预算 → `failed`）；
  - **核对未完成**（核对请求失败 / 被限流 / 超时）→ `remote_write_unverified`：保持 `stored_local`、退还 claim、文章归属保留
    （最后一次预算也不 `failed`），核对的限流期限写入 `next_attempt_at`（R3F-B2）
  - **下一次 claim 先恢复**（R4-1）：`last_error_kind = remote_write_unverified` 的记录写前先对自己的报告做固定 HEAD 只读比对
    （批量中逐条）：已含 → 记回执、不写；确认缺失 → 照常写、照常计预算；比对再失败 → 保态、退还、保留该 kind 与归属；
    比对前的可重试失败（如准备超时）同样退还
  - **远端已有、回执未落库**（R5-1）：拿到回执后终态推进返回存储错误（可重试与否）→ 同上 deferred（保态、退还、写该 kind、
    归属保留，不留 lease 等 sweep）；下一次运行由恢复比对记回执、零写请求
  - **恢复按记录的写入核对**（R5-2 / R6）：恢复比对在固定 HEAD 上查记录的最终路径 P 与候选集合 C（migration 0010 / 0011），
    P 处的 blob 属于 C 即记回执（包括晚到的较早候选），歧义写入之后改了 `github_path_prefix` / 路径模板也只查原路径、零写请求；
    比对未出结论时 C 不变，阶段推进清空
  - **写前检查**（R5-4 / R5-5）：确认缺失但目的地已变 → 不写、保留 P 与 C，恢复原配置后写入原路径；另一分类已发布于 / 未决于
    同一确切路径（`stored_local` 或 failed-unknown）→ 不写、`remote_path_conflict`，下一次运行仍不写；批量中同一路径只发 id 最小者；
    批量重复 ID → 不领取、不发送
  - **发送授权**（R6）：每个 PUT / PATCH 之前（以及幂等命中报告回执之前）一个事务内复核租约、复核占用、把本次 blob 加入 C；
    两个分类并发争同一空路径 → 恰好一个获授权（两方言）；授权之后 PUT 落地、进程"死亡"、改前缀 → 下一次运行在原路径记回执；
    授权前被接手 → 不发 PUT；批量成员租约已失、授权时发现占用 → 整批不发；C 满 8 个 → `remote_candidates_full`、计预算、保留 C；
    授权的存储错误 → 按未发出（可重试不计预算、不可重试计预算）；owner / repo 大小写不同仍视为同一目的地、非 ASCII 不折叠
  - **释放决定**（R6）：未发出 → C0 为空清空、否则不变；单报告唯一一次获授权的 PUT 被明确拒绝（含 409，含响应体读取中断的 409）
    且本次 blob 不在 C0 → 删掉它；其余已发出的结果（5xx、超时、批量 422 后重建失败……）一律保留；授权之前的超时不核对（R2）；
    C 非空的永久失败 → failed-unknown，文章不可再选
  - **settle**（B1；R7 / R8）：未决写入（failed-unknown，以及带标记、lease 已过期的 `stored_local`）在该分类下一次 freeze 选稿之前
    只读查找：HEAD 上 P 是普通文件、blob 属于 C，或 P 自首次授权以来的前 10 个提交中**任一**在 P 处显示候选（报告落地后被编辑或
    删除；历史截断不影响正匹配，R9 E3）→ `published_remote`、回执为找到它的提交、文章晋升；回执提交一律经 Trees 核对普通文件与候选
    （历史里指向候选内容的 symlink 不算，R9 Q3）；没有找到 → **不判定缺失**（R8 D1）：failed-unknown 不变、文章持续被持有、
    `operator_required`，`stored_local` 留给其远端阶段（`unsettled`）；历史超过 10 个提交而无匹配 → 同样交给运维（提示 `--commit`）；
    出错 → 不变、刷新 `updated_at`；限流 → 写入等待（单调，不被普通刷新缩短）、本次顶层运行里所有分类都停止对该目标的 settle，
    远端发送阶段也不 claim、不发送（`github_rate_limit`，R9 Q11）；其它目标身份 →
    `skipped`；快照没有文章落在本次选稿时间窗 → 不处理（报告日期不论，旧 `--date` 带新文章照样处理）；只本地运行 → 不处理
  - **旧行隔离与运维确认**（R7 L1–L3，R8 P4–P6、P10）：0011 把 v0.10.4 留下的、可能进入过远端阶段而无回执的记录全部隔离为
    failed-unknown（最后一次 401 也不豁免、未清扫的过期 `stored_local` 也算；共享文章的两条记录都隔离，各自需要确认），它们从不自动
    判定（每一条都报告 `operator_required`，超过 500 条报告未报数），文章持续被持有，直到 `publish-audit`：列出时一次固定的 HEAD、每项
    标路径与提交、当前渲染路径的历史；`--found <ID>`（普通文件、有候选时属于候选或在历史中、目的地无他人持有；报告在另一仓库 / 分支
    时 `--target` / `--path` / `--commit`）或 `--absent <ID>`（`stored_local` 随之终态）；带 `--category` 时拒绝其它分类；pretty 输出
    在写入之前打印并 flush 证据，写不出则什么都不写；`--absent` 之后同日 `publish --date <D> --force` 让释放的文章进入新报告。
    R9：取证之后记录被 claim / 再授权 / 释放 → 确认以 `Stale` 拒绝、不写（Q1）；手写 `--path` 不规范 → 读取之前拒绝，有候选的记录
    只在记录的 P 上确认（Q2）；有候选的记录 `--found <ID>` 在 HEAD 之后查 P 的历史（P 在 HEAD 已删除也可），`--commit <H>` 不带
    `--target` 核对历史之外的提交（Q4 / E2）；读取失败的条目显示 `unknown`、列出只读打开存储（不轮换配置）、判定把证据摘要写入
    `last_error`、`--target` 等于配置目标时沿用固定的 HEAD（Q10）
  - **failed-unknown 的归属**（R7 L4）：选稿、freeze 事务内复查与发送前归属检查都把它当作持有者——选稿后它才成为 failed-unknown
    的竞态被 freeze 拒绝；升级前已冻结、与它共享文章的快照在它被判定之前不发送（不计预算）
  - **批量原子性**（R6）：非原子目标的批量逐个成员走单报告路径（第一个成功推进，第二个 409 → 删掉其 blob）
- 本地路径跨日期冲突（B2；R8 D2）：`{MM}/{DD}`（ai，1 月 2 日）与 `{DD}/{MM}`（math，2 月 1 日）都写 `01/02.md` → 第二个不写文件，
  `failed`（`local_path_conflict`，终态），临时文件丢弃，消息含两个分类与 `{category_key}` 建议；同一分类在不同日期写同一路径照常覆盖
- 本地写入顺序（R8 D2）：临时文件 → 一个事务（持有者检查、推进、晋升文章、记下待改名）→ 改名。提交之前死亡 → 目标路径上没有报告、
  文章未发布、路径不被持有；提交之后改名失败（目标处有旧文件）→ 记录已推进、旧文件暂留，lease 之后下一次运行改名就位，文章不会再入选；
  待改名的路径已被更晚提交的记录登记 → 丢弃临时文件。R9：目录 fsync 失败即不提交、改名后的目录 fsync 失败保留标记；临时文件不见且
  目标不是提交的内容 → 保留标记并报告 `publish_local_file_missing`（Q5）；当天对已终态记录的普通 `publish` 也先完成改名（Q6）；
  `superseded` 按提交顺序而不是 claim 时刻（Q7）；20 条永久失败的改名不饿死第 21 条（Q8）；临时文件提交之前保持 0600（Q9）
- 只按 id 的入口（R21，W1：分类键、日期与路径不经人手）：`publish --from-record <ID>` 对未知 id、配置里没有的键（逐字节比较，
  不退到唯一配置的分类；`ai` 后跟 NUL 也不是 `ai`）、不是 `YYYY-MM-DD` 的日期，在 maintenance 与 `--force` trace 之前拒绝（exit 1，
  不新增发布记录、render 版本或事件；开库可能登记配置版本），同时给 `--category` / `--date` 在读配置之前拒绝（exit 2）；`rebuild-report --publish-id <ID>
  --to-registered-path` 对没有登记路径或路径含控制字符的记录在渲染之前拒绝、什么都不写（exit 1，停下交接）；`report_missing`
  的 hint 只含记录 id，settle 的列表命令写作 `--category='<key>'`
- 远端目标给不出 blob（R7 N5）→ 任何发送之前 `invalid_path`；批量中只该成员失败
- 错误状态已到而响应体挂起（R7 S-a）→ 在阶段 deadline 之前按状态分类：409 删掉本次 blob、429 保留其等待；422 不重建
- 已收到 409 / 429 状态而响应体读取中断（R6）→ 按真实状态分类：409 是明确拒绝、429 是限流；2xx 响应体中断仍是歧义写入、先核对 HEAD
- promote target article 已被其它流转推进 → `ArticleConflict`
- 存量重复归属（0008 前两份未失败快照共享文章）：store_local / remote 写前拦截，已发布者或低 id 者胜出；败方不写外部产物、
  释放 lease、退还 claim、保持阶段态 → `ArticleConflict`（`article_owned_by_active_snapshot`）
- 目标漂移：`stored_local` 记录的 `remote_target`（`owner/repo:branch`）与当前配置的远端目标不同 →
  不发任何请求，`TargetMismatch { stored, current }`，record → `failed`（`last_error_kind=remote_target_mismatch`）；
  批量发布中只跳过该记录，其余照常提交

## 测试覆盖

| 测试名 | 路径 | 覆盖标准 |
|---|---|---|
| `sqlite_publish_window_compares_source_instants_at_stored_precision` | `crates/storage/tests/publish_select_tests.rs` | 两种选稿、闭区间 ±1 ns、带偏移的发现时间 |
| `pg_ai_selection_includes_the_exact_microsecond_boundary` | `crates/storage/tests/publish_record_pg_tests.rs` | PG16 精确命中来源时刻，下一微秒出窗；过滤高分拒稿，从两个同分的合格结果中读取较小 id 的摘要、标签和分数 |
| `settle_uses_the_exact_source_instant_of_the_frozen_article` | `crates/storage/tests/publish_freeze_tests.rs` | 未决记录按同一纳秒边界查找，跨日后出窗 |
| `init_creates_publish_record_returns_created_outcome` | `crates/runtime/tests/publish_freeze_tests.rs` | init happy |
| `init_returns_already_exists_on_idempotency_key_conflict` | 同上 | 幂等键 |
| `freeze_with_ai_path_inserts_publish_items_and_advances_record_to_snapshot_frozen` | 同上 | AI 路径 freeze |
| `freeze_record_claims_requested_pending_record_not_older_one` | 同上 | claim 指定 record |
| `freeze_record_isolates_two_concurrent_pending_records_by_id` | 同上 | 并发隔离 |
| `freeze_without_id_claims_only_its_own_categorys_record` | 同上 | 无 ID freeze 只领本分类记录 |
| `freeze_record_rejects_a_record_of_another_category` | 同上 | 按 ID freeze 拒绝分类不符（`category_mismatch`，计数不变） |
| `freeze_record_of_another_category_is_never_claimed_even_when_leased` | 同上 | 分类不符的记录不被领取 / 改动；被他人租用时仍报 `category_mismatch`；同分类被租用 → `NothingToClaim`（R3F-S15） |
| `sqlite_by_id_freeze_claim_requires_the_category` | `crates/storage/tests/publish_stage_recovery_tests.rs` | 按 ID freeze claim 的 SQL 限定分类（PG 同名 `pg_…`） |
| `pg_pending_claim_in_category_skips_other_categories` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 分类限定 claim |
| `freeze_with_ai_off_passthrough_promotes_persisted_articles_in_same_tx` | 同上 | AI-off 直通 |
| `freeze_returns_snapshot_empty_when_no_candidates_match` | 同上 | SnapshotEmpty |
| `freeze_after_empty_snapshot_publishes_articles_that_arrive_later` | 同上 | 空跑不耗预算、后到文章可发布 |
| `freeze_returns_nothing_to_claim_when_no_pending_records` | 同上 | 空闲 |
| `freeze_skips_articles_without_correct_category_key` | 同上 | category 隔离 |
| `small_budget_completes_all_four_stages_without_failures` | `crates/runtime/tests/publish_stage_budget_tests.rs` | 按阶段预算：max=2 无故障走完四阶段 |
| `one_retryable_failure_per_stage_is_absorbed_by_that_stage_budget` | 同上 | 单阶段 1 次失败可重试 |
| `exhausting_one_stage_budget_fails_the_record` | 同上 | 单阶段 2 次失败 → failed |
| `sqlite_0008_gives_existing_rows_a_fresh_stage_budget_and_rolls_back` | `crates/storage/tests/publish_stage_budget_migration_tests.rs` | 存量行迁移 + down（PG 同名 `pg_…`） |
| `pg_publish_budget_is_per_stage` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 按阶段预算 |
| `selection_excludes_articles_owned_by_an_active_snapshot_until_it_fails` | `crates/storage/tests/publish_freeze_tests.rs` | 选稿排除活动快照文章，failed 释放 |
| `freeze_snapshot_rejects_article_owned_by_another_active_snapshot` | 同上 | freeze 事务内复查归属 |
| `freeze_snapshot_keeps_unowned_ready_article_and_promotes_persisted_one` | 同上 | AI-off 遗留 ready 文章不整批回滚（S9） |
| `freeze_losing_an_article_releases_lease_without_charging_budget_and_retries_without_it` | `crates/runtime/tests/publish_freeze_tests.rs` | 冲突立即释放 lease、不耗预算、下轮排除 |
| `pg_concurrent_freeze_of_the_same_article_serialises_on_the_article_lock` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 并发 freeze 由文章行锁串行化 |
| `pg_freeze_ownership_holds_when_the_session_defaults_to_repeatable_read` | 同上 | 会话默认 REPEATABLE READ 时 freeze 仍显式用 READ COMMITTED，归属不重复 |
| `pg_ai_off_selection_excludes_article_owned_by_active_snapshot` | 同上 | PG AI-off 选稿排除 |
| `pg_snapshot_ownership_conflict_prefers_published_then_lowest_id` | 同上 | PG 存量重复归属：已发布者优先、否则低 id 胜出；败方释放退还、保态 |
| `publish_remote_stops_the_higher_record_sharing_an_article_before_sending` | `crates/runtime/tests/publish_remote_tests.rs` | 存量重复归属：败方不发请求、保态、退还 claim |
| `publish_remote_stops_a_lower_record_whose_article_a_published_record_holds` | 同上 | 已发布的持有者无论 id 都胜出 |
| `publish_remote_batch_drops_only_the_record_losing_a_shared_article` | 同上 | 批量只剔除败方 |
| `ownership_loser_with_an_unverified_write_keeps_its_recovery_mark` | 同上 | 待恢复的败方：不发请求、退还，持久化 kind 仍为 `remote_write_unverified`，事件带 `earlier_write_unverified: true`（R4-1） |
| `three_owners_are_all_told_the_published_record_keeps_the_article` | 同上 | 三方共享：同一排序决定并报告胜方，两个败方都报已发布记录（R3F-P-B1） |
| `pg_three_owners_all_name_the_same_top_ranked_winner` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 三方共享同一胜方；胜方 failed 后低 id 胜出 |
| `publish_remote_sends_the_other_record_after_the_keeper_failed` | 同上 | 胜方 failed 后归属释放 |
| `store_local_stops_the_higher_record_sharing_an_article_before_writing` | `crates/runtime/tests/publish_store_local_tests.rs` | 败方不落盘 |
| `freeze_transient_candidate_load_error_keeps_record_pending_and_next_run_freezes` | 同上 | 瞬时存储错误保态、下轮继续 |
| `freeze_permanent_candidate_load_error_fails_record` | 同上 | 不可重试存储错误 → failed |
| `render_advances_snapshot_frozen_to_rendered_when_items_exist` | `crates/runtime/tests/publish_render_tests.rs` | render happy |
| `render_returns_failed_when_publish_record_has_no_items` | 同上 | 空 items 失败 |
| `store_local_with_no_remote_target_publishes_locally_and_promotes_articles` | `crates/runtime/tests/publish_store_local_tests.rs` | 本地 + promote |
| `store_local_uses_category_path_template_override` | 同上 | 分类 path override |
| `store_local_with_remote_target_advances_to_stored_local_without_promoting_articles` | 同上 | 有远端不 promote |
| `store_local_returns_article_conflict_when_promote_target_already_advanced` | 同上 | ArticleConflict |
| `store_local_returns_failed_with_local_io_error_when_target_dir_unwritable` | 同上 | 不可写 |
| `store_local_retryable_failure_keeps_rendered_state_and_reclaim_succeeds` | 同上 | 可重试保态 |
| `publish_remote_succeeds_promotes_articles` | `crates/runtime/tests/publish_remote_tests.rs` | 远端 happy + promote |
| `publish_remote_record_claims_only_the_requested_record` | 同上 | 远端 claim 指定 record |
| `publish_remote_batch_succeeds_with_one_commit_for_multiple_records` | 同上 | 多 record 单 commit |
| `publish_remote_rate_limit_keeps_state_and_articles` | 同上 | 429 |
| `publish_remote_rate_limit_persists_the_reset_and_skips_claims_until_then` | 同上 | 限流 reset 写入 `next_attempt_at`；期内重跑不领取、不请求；到点后发布 |
| `publish_remote_rate_limit_wait_is_clamped_to_one_hour` | 同上 | 远期 reset 钳制到 1 h |
| `publish_remote_rate_limit_with_a_wait_does_not_spend_the_last_attempt` | 同上 | 写入等待的限流不计预算：末次预算仍 `stored_local`、退还 claim，到点后发布（R3F-S12） |
| `publish_remote_rate_limit_with_a_passed_deadline_does_not_spend_the_last_attempt` | 同上 | 期限已过的限流同样不计预算：末次预算仍 `stored_local`、退还、不写等待，事件 `attempt_refunded: true`，下次即发布（R4-4） |
| `publish_remote_retry_after_zero_on_the_last_attempt_keeps_the_record` | 同上 | 真实 GitHub 客户端收到 `429` + `Retry-After: 0`：末次预算仍 `stored_local`、退还、无等待（R4-4） |
| `publish_failed_reports_no_refund_when_the_release_lost_the_lease` | 同上 | lease 已被他人取得、deferred 释放更新 0 行 → 事件 `attempt_refunded: false`，他人的 claim 不被退还（R4-7） |
| `exhausted_quota_reset_later_than_retry_after_wins` | `crates/publish/tests/github_classify_tests.rs` | 配额耗尽时取 `retry-after` 与 reset 中较晚者 |
| `retry_after_later_than_an_exhausted_quota_reset_wins` | 同上 | 较晚的 `retry-after` 胜出 |
| `reset_does_not_apply_while_quota_remains_and_retry_after_is_given` | 同上 | 仍有配额时 reset 不适用，只看 `retry-after` |
| `sqlite_rate_limit_wait_is_honoured_by_every_claim_and_cleared_on_advance` | `crates/storage/tests/publish_stage_recovery_tests.rs` | SQLite 两类 claim 按时刻遵守等待；推进 / 普通 release 清空 |
| `pg_rate_limit_wait_is_honoured_by_every_claim_and_cleared_on_advance` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 同语义 |
| `publish_remote_auth_failed_is_terminal_without_promoting_articles` | 同上 | 401 终态 |
| `publish_remote_rejects_record_frozen_for_another_target_without_sending` | 同上 | 目标漂移拦截 |
| `publish_remote_sends_record_whose_stored_target_matches` | 同上 | 目标一致照常发布 |
| `publish_remote_batch_skips_only_the_mismatched_record` | 同上 | 批量中只跳过漂移记录 |
| `target_identity_uses_the_publish_record_remote_target_format` | `crates/publish/src/github.rs` | 目标身份格式 |
| `publish_many_creates_one_commit_for_multiple_reports` | `crates/publish/tests/github_target_tests.rs` | target 层 batch |
| `publish_many_retries_once_after_non_fast_forward_then_succeeds` | 同上 | 422 重试 |
| `publish_many_surfaces_422_after_max_retries` | 同上 | 422 超限 |
| `publish_remote_batch_second_non_fast_forward_fails_the_records` | `crates/runtime/tests/publish_remote_tests.rs` | 第二次 422 → 记录 `failed` 且 kind 为 `remote_write_unverified`（failed-unknown，候选保留），文章保持 `ready_for_publish`，PATCH 恰 2 次 |
| `retry_after_lost_ref_update_response_records_existing_head_without_new_commit` | `crates/publish/tests/github_batch_idempotency_tests.rs` | ref 更新已落地但响应丢失：重试不新建 commit，按 HEAD 记回执 |
| `one_differing_blob_still_creates_a_commit` | 同上 | 任一 blob 不一致照常提交 |
| `blob_lookup_error_is_not_treated_as_already_published` | 同上 | 查询出错不当作已发布 |
| `ambiguous_ref_update_not_on_head_keeps_the_write_error` | 同上 | 歧义 PATCH 未落地：保留原 5xx 错误 |
| `ambiguous_contents_put_is_verified_against_head` | 同上 | 单报告歧义 PUT：HEAD 已含内容 → 成功回执 |
| `ambiguous_contents_put_not_on_head_keeps_the_write_error` | 同上 | 单报告歧义 PUT 未落地：保留原错误 |
| `refused_contents_put_is_not_verified` | 同上 | 4xx 写入被拒不核对 |
| `ambiguous_contents_put_with_a_failed_verification_is_unverified` | 同上 | 歧义 PUT + 核对 GET ref 失败 → `remote_write_unverified`（可重试），不是原写入错误 |
| `ambiguous_ref_update_with_a_rate_limited_verification_keeps_the_deadline` | 同上 | 歧义 PATCH + 核对被限流 → 未核实错误携带核对的限流期限 |
| `remaining_single_report_already_on_head_records_receipt_without_put` | 同上 | 批量部分回执后重跑剩一条：HEAD 已含 → 零 PUT |
| `matching_branch_blob_not_confirmed_at_head_still_puts` | 同上 | HEAD 已移动、文件已删 → 照常 PUT，请求体不带 `sha`（R3F-S2） |
| `matching_branch_blob_changed_at_head_puts_with_the_heads_sha` | 同上 | HEAD 已移动、文件变为 B → PUT 携带 B 的 sha（复核结果，非旧 sha） |
| `publish_remote_timeout_on_last_attempt_records_success_when_head_holds_the_report` | `crates/runtime/tests/publish_remote_tests.rs` | 最后一次尝试超时但已落地 → `published_remote` |
| `publish_remote_timeout_without_the_report_at_head_keeps_the_timeout` | 同上 | 未落地 → 维持超时语义 |
| `publish_remote_batch_timeout_records_success_when_head_holds_the_batch` | 同上 | 批量超时核对 |
| `publish_remote_unverified_write_on_the_last_attempt_keeps_the_record_and_its_articles` | 同上 | 末次预算：PUT 歧义 + 核对失败 → 保持 `stored_local`、退还 claim、文章仍归属，之后可再领取并发布 |
| `publish_remote_unverified_write_honours_the_verifications_rate_limit` | 同上 | 核对被限流 → 其期限写入 `next_attempt_at`，期内 `NothingToClaim` |
| `publish_remote_timeout_with_an_unfinished_check_keeps_the_record_on_the_last_attempt` | 同上 | 远端超时且核对也超时 → 末次预算不 `failed` |
| `publish_remote_batch_timeout_with_an_unfinished_check_keeps_every_record` | 同上 | 批量同上：每条记录保持 `stored_local`、退还 claim |
| `sqlite_deferred_retry_keeps_state_refunds_the_claim_and_persists_the_wait` | `crates/storage/tests/publish_stage_recovery_tests.rs` | 不计预算的释放：保态、清 lease、退还两计数、写 / 清 `next_attempt_at`；两类 claim 的投影带回 `last_error_kind`（R4-1；PG 同名 `pg_…`） |
| `unverified_record_whose_recovery_check_fails_again_keeps_ownership_then_records_the_receipt` | `crates/runtime/tests/publish_remote_recovery_tests.rs` | 审查序列（R4-1）：`(stored_local, 0, remote_write_unverified)` → 下次所有 GET 503 → 保态、退还、kind 与归属保留、零写请求；HEAD 含报告后 → 以该 commit 记回执、零写请求 |
| `unverified_record_whose_recovery_check_is_rate_limited_waits_out_the_deadline` | 同上 | 恢复比对被限流（`retry-after: 600`）→ 保态、退还、保留 kind、零写请求，期限写入 `next_attempt_at`，期内 `NothingToClaim` 且不发请求 |
| `unverified_record_confirmed_absent_is_written_and_charged_normally` | 同上 | 恢复比对确认缺失 → 照常 PUT；PUT 409 照常计预算（末次 → `failed`），持久化 kind 保持 `remote_write_unverified`（R5-6），事件为 `github_api_error` |
| `unverified_record_confirmed_absent_publishes_with_a_normal_write` | 同上 | 确认缺失 → 正常写入并发布 |
| `batch_checks_each_unverified_record_on_its_own_before_writing` | 同上 | 批量逐条比对：已落地者记回执不入批、比对失败者 deferred、缺失者与普通记录一起写入 |
| `unverified_record_whose_preparation_times_out_is_deferred` | 同上 | 比对前准备超时：末次预算仍不 `failed`、保留 kind、零写入 |
| `recovered_receipt_not_recorded_is_deferred_and_recorded_next_run` | 同上 | 审查序列（R5-1）：末次预算、恢复比对命中、回执落库遇可重试存储错误 → 保态、退还、保留 kind 与归属、清 lease（`cause_kind = db_unavailable`）；lease 过期 + maintenance 后下一次运行记回执、零写请求 |
| `written_receipt_not_recorded_is_deferred_and_recorded_next_run` | 同上 | 普通写入成功后回执落库失败（可重试 `db_unavailable` 与不可重试 `corruption` 各一遍）→ 同上 deferred，下一次运行由 HEAD 记回执、不再 PUT |
| `batch_receipt_not_recorded_defers_only_that_record` | 同上 | 批量：只有回执落库失败的那条 deferred，其余照常发布；下一批由恢复比对记回执、不再写 |
| `recovery_after_a_prefix_change_checks_the_recorded_path_and_writes_nothing` | 同上 | 审查序列（R5-2）：`reports/` 下歧义写入 + 核对失败 → 记录路径与 blob；前缀改为 `archive` 后比对再失败 → 记录保留；HEAD 只在 `reports/` 下有该 blob → 以该 commit 记回执、`remote_target` 指向原路径、只查原路径、零写请求，推进后记录清空 |
| `unrecorded_receipt_is_found_at_its_recorded_path_after_a_prefix_change` | 同上 | R5-1 + R5-2：写入成功、回执未落库 → 记录回执的路径与 blob；改前缀后下一次运行按原路径记回执、零写请求 |
| `batch_recovery_checks_each_recorded_write` | 同上 | 批量逐条按记录的写入（路径与 blob）比对：已落地者按记录路径记回执、不入批；路径对但 blob 不同且目的地已变者暂停（R5-4）；在原路径确认缺失者与普通记录随批写入 |
| `recovery_confirmed_absent_at_a_changed_destination_holds_until_restored` | 同上 | R5-4：记录的路径上确认缺失、前缀已改 → 零写请求、保留记录、事件带两条路径；恢复原前缀后在记录的路径上 PUT |
| `crash_after_a_landed_write_recovers_at_the_recorded_path_after_a_prefix_change` | 同上 | PUT 落地后进程"死亡"、改前缀 → 下一次运行在原路径记回执、零写请求（授权时已记录，R6） |
| `write_to_a_path_another_category_holds_is_held` | 同上 | R5-5（批量，复审序列）：另一分类在本批恢复于同一路径 → 不写、`remote_path_conflict`、退还；之后单独再跑仍不写；占用者改为同分类后写同一路径（`dest/newcat.md`） |
| `single_write_to_a_path_published_by_another_category_is_held` | 同上 | R5-5（单条，真实目标）：另一分类已发布于同一路径 → 零请求、`remote_path_conflict`、退还 |
| `batch_with_a_repeated_record_id_claims_and_sends_nothing` | 同上 | 批量重复 ID：不领取、不发送 |
| `sqlite_authorize_checks_ownership_then_appends_deduplicated_capped_candidates` | `crates/storage/tests/publish_stage_recovery_tests.rs` | R6 发送授权：一条语句复核 owner 与 `stored_local`（全有或全无），再写恢复标记、说明与路径，把 blob 去重追加进候选集合（至多 8 个，满 → `CandidatesFull`），保留 lease 与计数；格式不合法的请求什么也不写（PG 同名 `pg_…`） |
| `sqlite_authorize_is_held_by_another_categorys_destination` | 同上 | 占用者只认另一分类的已发布或同目标未决写入（`stored_local` 或 failed-unknown）；无记录路径的行不再占用；owner / repo / 路径 ASCII 大小写折叠、中文与 `É` 不折叠；被占用时整个授权回滚；只读的 `find_remote_destination_holder` 给出同一答案（PG：`pg_authorize_and_destination_holder`） |
| `sqlite_concurrent_authorizations_clear_one_writer_per_destination` | 同上 | 两个分类被第三个连接的写锁挡住后同时争一条空路径 → 恰好一个 `Authorized`、败方被胜方占用，其 kind 与候选集合不变（PG：`pg_concurrent_authorizations_clear_one_writer_per_destination`，挡在 advisory lock 上） |
| `rate_limited_same_path_recovery_keeps_the_mark_and_later_holds` | `crates/runtime/tests/publish_remote_recovery_tests.rs` | 复审序列（R6：未发出、C0 非空 → 不变）：同路径恢复（本次渲染不同）在 PUT 前的读取遇 429 → kind 与 claim 时的路径、blob 原样保留、零写请求；改前缀后暂停、零写请求；原 blob 在原路径出现后记回执、零写请求 |
| `failure_before_the_put_leaves_no_recovery_mark` | 同上 | R6：新记录写前读取 503（未发出）→ 不留恢复标记与候选、零写请求 |
| `takeover_after_the_gate_sends_no_put` | 同上 | 只读检查之后、PUT 之前租约易主 → 授权 `LeaseLost`、`write_not_confirmed`、零 PUT，记录留给接手者 |
| `batch_member_taken_over_before_the_write_sends_nothing` | 同上 | 批量一员在写入前租约已失 → 整批不发，仍持有的成员不计预算、不留候选 |
| `release_decision_follows_the_r6_table` | `crates/runtime/src/flows/publish/remote.rs` | R6 释放决定表：未发出 → C0 空则 `Clear`、否则 `Keep`；单报告明确拒绝且 B ∉ C0 → `Remove(B)`；批量与其它已发出情形 → `Keep`；持久化的 kind |
| `storage_mark_kind_is_the_publish_recovery_kind` | 同上 | 存储层的恢复标记与 publish 的 `remote_write_unverified` 同一拼写 |
| `timeout_before_the_authorisation_is_unsent`、`batch_timeout_before_the_authorisation_is_unsent` | `crates/runtime/tests/publish_remote_recovery_tests.rs` | R2：授权之前超时 → 不核对；新记录无标记、无候选，恢复中的记录 C 不变（单条与批量） |
| `refused_single_put_removes_its_own_blob` | 同上 | 单报告唯一一次获授权的 PUT 被 409 拒绝 → 新记录：真实 kind、无候选；恢复中（本次 blob 不在 C0）→ 删掉本次 blob、C0 与标记保留 |
| `refused_put_with_an_unreadable_body_removes_its_own_blob` | 同上 | R6：409 状态已收到、响应体中断（原始套接字服务器）→ 仍是明确拒绝，删掉本次 blob、真实 kind、计预算 |
| `refused_batch_patch_then_failed_rebuild_keeps_every_candidate` | 同上 | 批量第一次 PATCH 422、重建的 HEAD 读取 503 → 恰 1 个 PATCH，每个成员保留候选（批量从不删除） |
| `crash_around_the_authorisation_leaves_exactly_the_authorised_candidates` | 同上 | 崩溃模拟：授权前崩溃 → 接手者看到 C0；授权后崩溃 → 接手者看到 C0 ∪ {B} |
| `storage_error_at_the_authorisation_is_unsent`、`non_retryable_storage_error_at_the_authorisation_is_charged` | 同上 | 授权提交后报存储错误 → 按未发出：新记录清空、恢复中保留，记录仍可恢复；可重试不计预算，不可重试计预算 |
| `an_earlier_candidate_that_lands_late_settles_the_record` | 同上 | C = {A, B} 时 HEAD 出现 A → 以 A 的回执发布 |
| `permanent_failure_with_candidates_is_failed_unknown_and_keeps_its_articles` | 同上 | C 非空的永久失败 → failed-unknown，文章不可再选；settle 判定缺失后同一查询可选中（正对照） |
| `full_candidate_set_is_refused_and_charged` | 同上 | C 满 8 个 → 授权 `CandidatesFull`、零写请求、`remote_candidates_full` 计预算、C 不变 |
| `hold_found_at_the_authorisation_aborts_the_batch` | 同上 | 授权时才发现的占用 → 整批不发送，被点名成员 `remote_path_conflict`，其余未发出 |
| `batch_members_aimed_at_one_path_send_the_lowest_id` | 同上 | 批量两员同一路径 → 只发 id 最小者，另一个按占用释放 |
| `receipt_for_content_already_there_is_authorised_before_it_is_reported` | 同上 | 幂等命中（内容已在）也先经授权再报告回执；回执未落库时这次 blob 已在 C 中 |
| `non_atomic_target_publishes_a_batch_member_by_member` | 同上 | 非原子目标：批量逐个成员走单报告路径，第一个推进、第二个 409 删掉其 blob、不在 `stored_local` 的成员报告自己的 id，无批次 commit |
| `settle_finds_a_recorded_write_and_publishes_the_record`、`settle_leaves_a_write_it_does_not_find_to_the_operator` | `crates/runtime/tests/publish_remote_recovery_tests.rs` | settle：找到 → `published_remote`、文章晋升；没有找到 → R8 D1：不判定缺失，记录与候选不变、文章持续被持有，`operator_required` 带 HEAD 与 `publish-audit` |
| `settle_reports_a_legacy_record_as_operator_required` | 同上 | R7 L2：旧行不读远端、不改动，文章持续被持有，事件 `operator_required` 带 `publish-audit` 与当前路径 |
| `settle_reports_why_a_legacy_current_path_is_missing` | 同上 | R7 L2：当前路径渲染不出（报告日期无法解析）时，`current_path` 为空，原因写入事件 `reason` |
| `settle_finds_a_landed_report_that_was_edited_since`、`settle_finds_a_landed_report_that_was_deleted_since`、`settle_leaves_a_record_with_a_long_history_to_the_operator` | 同上 | R8 D1，DR3 #2：HEAD 上是编辑过的 blob（或文件已删），历史中的提交持有候选 → 找到、回执为该提交、文章不再释放；超过 10 个提交而无候选 → `operator_required`（"more than 10 commits"），只读 head 与 10 个提交 |
| `settle_advances_a_dead_stored_local_record_it_finds_and_leaves_the_rest` | 同上 | R8 P4：lease 已过期的带标记 `stored_local`：找到 → `published_remote`；没找到 → 保持 `stored_local`（`unsettled`），从不发送；lease 仍有效 → 不查 |
| `rate_limit_stops_the_settle_of_every_category_in_the_run` | 同上 | R8 P9：同一顶层运行中 ai 的 settle 限流后，ml 的 settle 不再查（`skipped`，"rate limited until"）；下一次运行再查 |
| `settle_reports_every_legacy_record_and_counts_what_it_caps` | 同上 | R8 P10：61 条旧行逐条 `operator_required`（跨过一页 50 条）；521 条 → 500 条 + 一条 `not_reported = 21` |
| `rate_limited_settle_stops_and_waits_for_the_reset` | 同上 | R7 S-b：限流 → 写入等待（约 1 h）、本次其余记录 `skipped` 不查；下一次运行（新的一次顶层运行）跳过等待中的记录 |
| `settle_covers_an_old_report_date_holding_a_new_article` | 同上 | R7 N4：报告日期在十天前、文章是今天的 → 照样判定 |
| `snapshot_sharing_an_article_with_a_quarantined_record_waits` | 同上 | R7 L4：与被隔离记录共享文章的快照不发送、退还、事件点名持有者；持有者判定缺失后照常发送 |
| `batch_member_already_holding_the_path_keeps_it` | 同上 | R7 S-c：同一路径上已持有候选的较大 id 保留路径，较小 id 按占用释放 |
| `a_refusal_after_two_authorisations_keeps_the_blob` | 同上 | R7 S-d：一次尝试授权两次后 409 → 候选保留、标记保留 |
| `refused_put_with_a_hanging_body_is_still_a_refusal`、`rate_limit_with_a_hanging_body_keeps_its_wait` | 同上 | R7 S-a：409 / 429 状态已到、响应体挂起（原始套接字）→ 阶段 deadline 之前按状态处理：删掉 blob、计预算 / 不计预算并写入等待 |
| `settle_error_touches_the_record_and_others_get_their_turn`、`settle_failure_does_not_block_the_freeze`、`settle_is_bounded_by_the_lease_budget` | 同上 | 出错 → 不变、刷新 `updated_at`、下次先试其它；列表失败不挡 freeze；deadline 之后其余 `skipped` |
| `settle_skips_a_record_of_another_target_identity`、`settle_leaves_records_before_the_window_alone`、`local_only_run_settles_nothing` | 同上 | 其它目标身份 → `skipped` 事件、不改动；早于下限 → 不处理；只本地运行 → 不处理 |
| `upgraded_overlapping_records_are_both_quarantined_and_each_needs_the_operator`、`absent_then_forced_publish_of_the_same_day_lands_the_released_articles` | `crates/runtime/tests/publish_settle_upgrade_tests.rs` | DR3 #1：昨天超时的 A 与今天死在 `stored_local` 的 B 共享文章 X，真实经过 0007 → 0011 后都被隔离；确认 A 缺失后 B 仍持有 X（`--force` 快照为空）；再确认 B，`publish --date <今天> --force` 的报告含 X 与 Y；同日普通 `publish` 遇到已失败的记录，`--force` 新记录把释放的文章写进报告 |
| `upgraded_legacy_record_holds_its_articles_until_an_operator_confirms`、`upgraded_record_confirmed_absent_releases_its_articles_to_the_next_freeze`、`upgraded_record_confirmed_found_publishes_its_articles` | `crates/runtime/tests/publish_settle_upgrade_tests.rs` | v0.10.4 升级故事：用 v0.10.4 自己的迁移与 SQL 造出超时失败的行，0011 隔离为旧行；不确认 → 文章不进今天的报告、不发 GitHub 请求、`operator_required`；确认缺失 → 下一次 freeze 选中；确认找到 → 发布、文章晋升 |
| `audit_pins_one_head_and_labels_every_path_with_its_commit`、`audit_without_a_remote_target_names_the_missing_evidence` | `crates/runtime/tests/publish_audit_tests.rs` | R8 P6：`publish-audit` 列出旧行与有记录的行；整个调用只读一次 HEAD（`expect(1)`），每项标目的地、路径与提交，当前路径与记录路径各自的树条目与历史，候选在何处看到；只读；无远端目标时证据错误按记录显示 |
| `found_is_prepared_without_writing_then_recorded_at_the_pinned_head`、`found_refuses_anything_but_a_regular_file`、`found_on_a_recorded_write_needs_one_of_its_candidates`、`found_at_a_held_destination_is_refused`、`found_for_another_destination_is_refused` | 同上 | `--found`：准备阶段不写，提交时回执为固定的 HEAD、文章晋升；symlink / submodule / 无文件 → 拒绝；有候选时文件不是候选 → 拒绝，历史中出现过候选 → 回执为那个提交；他人持有（另一分类已发布，或同分类未决，R8 P1）/ 目标不符 → 拒绝、不写 |
| `confirmations_refuse_a_record_of_another_category`、`found_at_another_destination_records_its_receipt` | 同上 | R8 P6：`--category ml` 对 ai 的记录 `--found` / `--absent` 都拒绝、不读不写；R8 P5：`--target archive/old:release --path … --commit …` 在该目的地只读核对普通文件、记该目的地的回执、`last_error` 保留原身份；目标格式错 / 提交 id 错 / 有记录写入的行用 `--target` → 拒绝 |
| `absent_releases_the_articles_whatever_the_evidence`、`a_dead_stored_local_record_is_audited_and_absent_is_terminal` | 同上 | `--absent`：取证失败也照常释放，已不是未决写入 → 拒绝；R8 P4：lease 已过期的 `stored_local` 出现在列表中，`--absent` 使其成为终态 `failed` |
| `publish_audit_lists_and_confirms_failed_unknown_records`、`publish_audit_binds_the_category_and_shows_the_evidence_first` | `crates/cli/tests/publish_cmd_tests.rs` | 命令层：列出（exit 0）、`--found` 无目标拒绝（exit 1）、`--absent`（exit 0）、重复或未知 id 拒绝；R8 P6：`--category ml` → `publish_audit_refused`；stdout 写不出 → `CliError::Io`、什么都不写；pretty 先打印证据与 "about to record"、最终摘要不重复；JSON 记录之前不输出、文档里带证据 |
| `args_parsing_parses_publish_audit` | `crates/cli/tests/args_parsing_tests.rs` | `--found` / `--absent` 互斥，`--path` 只配 `--found`；`--target` 需 `--found` 与 `--path`，`--commit` 需 `--found`（R9 E2：`--found 7 --commit H` 不带 `--target` 可解析），`--absent` 不接受二者 |
| `a_confirmation_prepared_before_a_new_send_is_refused_as_stale` | `crates/runtime/tests/publish_audit_tests.rs` | R9 Q1，审查 B1 的交错：`--absent` 取证 → 另一 worker claim、以同一 blob 授权、回执丢失释放 → 提交以 `Stale` 拒绝，记录不变（storage：`a_confirmation_at_another_row_version_writes_nothing`，PG：`pg_a_confirmation_at_another_row_version_writes_nothing`，计数或 `updated_at` 变了即 0 行，absent 的证据随状态写入） |
| `found_refuses_a_manual_path_that_is_not_canonical`、`found_on_a_recorded_write_is_bound_to_its_recorded_path` | 同上 | R9 Q2：`reports//AI/…`、`/./`、首尾 `/` → 拒绝且零请求；有候选的记录 `--path` 指向另一处的同内容副本 → 拒绝（publish：`a_path_that_is_not_canonical_is_refused_before_any_read`、`canonical_remote_paths`） |
| `found_does_not_accept_a_symlink_to_the_candidate_in_the_history`、`settle_does_not_accept_a_symlink_to_the_candidate_in_the_history` | 同上 | R9 Q3，审查 B3：HEAD 是另一普通文件、历史提交里 P 是指向候选内容的 symlink（Contents 答候选 blob）→ `--found` 拒绝、settle 不判找到 |
| `found_when_the_recorded_path_was_deleted_at_head_uses_the_history`、`found_with_a_commit_beyond_the_history_on_the_recorded_path` | 同上 | R9 Q4 / E2：P 在 HEAD 已删除 → 回执取历史中的候选提交；落地提交早于 10 个历史提交 → `--commit` 在记录的目标与 P 上核对并记该提交 |
| `evidence_that_could_not_be_read_is_not_shown_as_absent`、`a_confirmation_keeps_its_evidence_with_the_state_change`、`an_explicit_target_equal_to_the_configured_one_reuses_the_pinned_head` | 同上 | R9 Q10：树读取 503 → 条目 `None`（unknown），不是 `Absent`，候选查找失败为 `candidate_unknown`（命令层 `unread_evidence_is_shown_as_unknown`，`crates/cli/src/commands/publish_audit.rs`：JSON `entry = "unknown"`、`candidate_unknown = true`，pretty "unknown (could not check)"）；`--absent` 的 `last_error` 含 publish-audit、absent、HEAD、P、C；`--target` 等于配置目标时 ref 只读一次 |
| `settle_finds_a_match_in_the_second_of_eleven_history_commits` | 同上 | R9 E3：HEAD 不匹配、11 个历史提交中第 2 个匹配 → 找到（截断不影响正匹配） |
| `the_send_stage_honours_the_settle_rate_limit_of_the_run` | `crates/runtime/tests/publish_remote_recovery_tests.rs` | R9 Q11：同一次运行的 settle 遇限流后，批量发送不 claim、零写入，记录保持 `stored_local`、计数 0、无 lease |
| `special_files_at_the_report_path_do_not_hang_the_maintenance`、`a_temp_that_cannot_be_checked_keeps_its_mark` | `crates/runtime/tests/publish_store_local_tests.rs` | R10-2：P 处是无写入者的 FIFO、被写入者占着的 FIFO、socket（临时文件已不在）→ maintenance 在时限内返回、各自保留标记并报告 `publish_local_file_missing`，下一条照常改名；查看临时文件的错误不是"不存在"（文件名过长）→ 即使 P 是提交的内容也保留标记、报告 `publish_local_rename_pending` |
| `a_missing_temp_file_clears_the_mark_only_when_the_report_is_in_place`、`failing_pending_renames_do_not_starve_the_others`、`pending_renames_beyond_one_pass_are_counted` | `crates/runtime/tests/publish_store_local_tests.rs` | R9 Q5：改名失败后临时文件被删、P 仍是旧文件 → 标记保留、一条 `publish_local_file_missing`；P 写成提交的内容后清标记。R9 Q8：20 条更早的失败改名不挡第 21 条；502 条 → 一次取 500，一条 `publish_local_rename_pending`（`not_processed = 2`，不点名记录） |
| `a_staged_file_whose_directory_cannot_be_synced_fails_the_stage`、`a_directory_created_for_the_report_is_synced_into_its_parent`、`an_output_root_created_for_the_report_is_synced_into_its_parent`、`a_rename_whose_directory_cannot_be_synced_is_an_error`、`a_staged_file_stays_private_until_its_commit` | `crates/publish/src/local.rs` | R9 Q5：目录（或为报告新建目录的父目录）不能 fsync → 暂存失败（不提交）；改名后目录不能 fsync → 报错（保留标记），再试时报告已在原位也先 fsync 目录才报 `AlreadyInPlace`；R9 Q9：暂存的临时文件提交之前是 0600 |
| `the_last_local_commit_wins_whatever_the_stored_digits`、`a_local_store_is_timed_at_its_commit_not_by_its_caller` | `crates/storage/tests/publish_terminal_advance_tests.rs` | R10-1：SQLite 按 `julianday` 的整毫秒量化（四舍五入、上限 .999）比较；对 1851 个旧存储时刻（每毫秒配各位亚毫秒数字，秒 / 分 / 时 / 日 / 年末的 .xxx0–.xxx9、≥ .9995、九位、R9 之前的微秒值、`Z` / `+00:00`，时钟早于旧值），后提交者在 `LIST_PENDING_RENAMES` 中都不被判 superseded；提交时刻在锁之后取，不取调用方的时钟（PG：同名 `pg_…`） |
| `superseded_follows_the_commit_order_not_the_claim_time`、`superseded_follows_the_commit_order_within_one_millisecond` | `crates/storage/tests/publish_terminal_advance_tests.rs` | R9 Q7，审查 B7：B 先提交（较晚的 claim 时刻）、A 后提交（较早的）→ A 是更新的存储，其待改名不被判 superseded（PG：`pg_superseded_follows_the_commit_order_not_the_claim_time`，另验 `count_pending_renames`） |
| `publish_maintenance_completes_a_rename_keeping_the_replaced_mode`、`publish_maintenance_exits_1_while_a_report_is_not_in_place`、`publish_maintenance_lists_a_store_within_its_lease` | `crates/cli/tests/publish_cmd_tests.rs` | R10-3：`publish-maintenance` 经真实 CLI：提交、改名失败、旧 P 0644、一个 lease 之后 → exit 0、P 为新字节且权限 0644；临时文件已不在、P 为旧文件 → exit 1、`report_missing` 附 `rebuild-report --publish-id <id> --to-registered-path` 提示、标记保留，R21-3：这条提示按空白切分后原样解析执行，P 得到提交的字节，下一次 `publish-maintenance` exit 0、清标记；提交不到一个 lease → exit 1、`within_lease`、不动临时文件 |
| `publish_maintenance_refuses_a_report_path_whose_link_was_repointed`、`publish_maintenance_refuses_a_repointed_link_with_the_temp_gone`、`publish_maintenance_lists_every_pending_rename` | `crates/cli/tests/publish_cmd_tests.rs` | R11-1：经 `AI → v1` 暂存、改名被打断，`AI` 改指 `v2`（有旧报告）→ exit 1、`failed` 写出两处目录、保留标记、`v2` 的报告与 `v1` 的临时文件不动；改回 `v1` → exit 0、P 为提交的字节；临时文件已不在时同样。R11-4：`local_path` 为空、`local_stored_at` 读不出、存于 9999-12-31T12:00 的行都列出、exit 1（storage：`every_pending_rename_is_inventoried`，PG 同名 `pg_…`） |
| `a_report_replaced_by_a_publish_keeps_its_access_acl`、`a_report_replaced_atomically_keeps_its_access_acl`、`a_report_without_an_acl_gets_none`、`an_acl_that_cannot_be_read_or_copied_is_an_error` | `crates/publish/src/local.rs`（只在 Linux 上） | R12-1：替换带访问 ACL、属主与属组都与写入者相同的 P（发布路径与 `replace_file_atomically`）→ `system.posix_acl_access` 的字节与权限前后相同；没有 ACL 的仍没有（不支持 ACL 的文件系统上跳过，R13-1）；读不到或写不上 ACL → 报错、写明 P 与 errno |
| `a_report_whose_group_differs_is_not_replaced`、`a_report_whose_owner_differs_is_not_replaced`、`a_link_to_a_report_with_an_acl_is_not_replaced`、`a_report_without_an_acl_does_not_inherit_one`、`a_refused_commit_keeps_the_staged_temp_private`、`a_size_that_keeps_changing_keeps_the_last_errno` | `crates/publish/src/local.rs`（只在 Linux 上；改属主、属组的需 root） | R13-1（J1）：带 ACL 的 P 属组 / 属主与写入者不同 → 拒绝，消息写明 `group <gid> ≠ <写入者 gid>` / `owner …` 与 "left as it is"，P 的字节、ACL、属组不变，没有遗留临时文件；P 是指向带 ACL 的 Q 的链接 → 拒绝（R15-4 起为 `the report path <P> is a symbolic link; replace or remove it by hand`），P 仍是链接、Q 不变（指向无 ACL 的 Q 同样拒绝，见 R15 行）；P 无 ACL、目录后加了带具名项的默认 ACL → 替换后 P 没有 ACL、权限不变；经暂存路径被拒 → 临时文件保留、0600、继承的掩码不给具名项权限；`ERANGE` 一直出现 → 4 次后报最后一次的 `ERANGE` |
| `a_refused_acl_copy_keeps_the_mark_and_the_temp_private` | `crates/runtime/tests/publish_store_local_tests.rs`（只在 Linux 上；需 root 与 `setfacl`） | R13-1（J1）：经真实的 store_local（提交后改名）：旧 P 带 ACL、属组不同，目录有带具名项的默认 ACL → 提交照常（`PublishedLocal`），改名被拒：P 的字节、ACL、属组不变，标记保留，临时文件 0600 且 `mask::---`，一条 `publish_local_rename_pending` 写明 `group <gid> ≠ <写入者 gid>` |
| `a_temp_that_is_not_a_regular_file_is_refused`、`a_reused_temp_is_made_private_before_a_refusal`、`an_installed_acl_is_the_last_permission_change` | `crates/publish/src/local.rs`（只在 Linux 上；切换用户读取与改属组的需 root） | R14-1（第 9 轮 K-a … K-e）：临时文件换成指向带 ACL 的 Q 的链接 / FIFO → 拒绝，消息写明 T 与 `is a symbolic link, not a regular file; nothing was renamed` / `is a FIFO`，Q 的 ACL、权限、字节不变，P 不变，T 不动；同一 T 两次提交（目录有带具名项的默认 ACL；第一次 P 处是目录、改名失败，T 留在 `0640`、具名项有效；之后 P 换成收紧为 0600、带 ACL、属组不同的报告）→ 第二次拒绝，T 先成为 0600、掩码不给具名项权限；P 带 ACL 且 setgid（`02640`）→ 新 P 的 ACL 字节相同、权限恰为 ACL 给的 `0640`（装 ACL 之后没有 chmod） |
| `a_temp_replaced_by_a_link_keeps_its_mark_and_the_link_target` | `crates/runtime/tests/publish_store_local_tests.rs`（只在 Linux 上；需 `setfacl`） | R14-1（K-b），经 maintenance：保留标记所指的临时文件路径是指向另一份带 ACL 的报告 Q 的链接 → 改名被拒，Q 的 ACL、权限、字节不变，P 不变，链接不动，标记保留，一条 `publish_local_rename_pending` 写明 `is a symbolic link, not a regular file; nothing was renamed` 与 R15-5 的警告（"…; while the cause of a refusal remains the mark stays, unless a newer commit of the same path supersedes it"） |
| `a_report_path_that_is_a_link_is_refused_at_the_stage`、`a_report_path_that_became_a_link_is_refused_at_the_commit` | `crates/publish/src/local.rs`（所有 Unix） | R15-4（L1 (1)）：P 是指向 Q 的末级链接 → `stage_local` 与 `publish` 都以 `invalid path: the report path <P> is a symbolic link; replace or remove it by hand` 拒绝，没有临时文件，P 仍是链接，Q 不变；暂存之后 P 才变成链接 → 提交以同一消息拒绝，临时文件保留，Linux 上它先被收紧为 0600（即使上一次尝试已把它设成 `0644`，R15-5） |
| `a_link_to_a_report_without_an_acl_is_not_replaced`、`a_temp_with_another_link_is_refused`、`a_commit_that_loses_the_race_leaves_the_report_alone`、`a_commit_waits_for_another_commit_of_the_same_temp`、`an_acl_that_changes_while_it_is_read_is_refused`、`a_failed_acl_copy_makes_the_temp_private_again` | `crates/publish/src/local.rs`（只在 Linux 上；竞态与 ACL 变化用 `cfg(test)` 暂停点） | R15：指向无 ACL 的 Q 的链接（目录有默认 ACL）→ 拒绝，Q 不变；T 是带 ACL 的 Q 的硬链接 → `has 2 links` 拒绝，Q 的权限、ACL、字节不变；同一 T 两次提交，A 在加锁前暂停、B 改名 → A 是 `AlreadyInPlace`、B 是 `Renamed`，P 保持 `0644`（不是 A 收紧的 `0600`）；A 持锁暂停在改名前 → 另一个描述符的 `flock(LOCK_EX \| LOCK_NB)` 得 `EWOULDBLOCK`（R16-2），B 同时开始 → B 等锁，A `Renamed`、B `AlreadyInPlace`；两次 ACL 读取之间 P 得到 ACL → `changed while it was read` 拒绝，P 不变、没有遗留临时文件；`fsetxattr` 失败 → 消息写明 `made private again`，T 为 0600 |
| `a_report_path_that_is_a_link_is_refused_before_the_commit` | `crates/runtime/tests/publish_store_local_tests.rs`（Unix） | R15-4：经 store_local，P 是末级链接 → `Failed { invalid_path }`，没有待改名标记、没有提交时刻，文章仍是 `ready_for_publish`，P 仍是链接，Q 不变，没有临时文件 |
| `a_temp_is_opened_read_only`、`a_temp_its_owner_cannot_write_still_commits` | `crates/publish/src/local.rs`（只在 Linux 上；后者以非 root 的 uid 10001 运行，root 时跳过） | R17-1（P1，撤回 R16-1）：0600 的 T 的描述符以 `O_RDONLY` 打开，内容不被截断；`0444` 的 T（属主不能写）在本地文件系统上照常提交（`Renamed`，P 为新字节、权限 `0644`），描述符 `O_RDONLY`，加锁之后收紧为 0600 |
| `a_temp_removed_after_its_open_is_refused_as_removed` | `crates/publish/src/local.rs`（只在 Linux 上；`cfg(test)` 的 `after_open` 暂停点） | R17-2：T 在打开与 `fstat` 之间被删除（链接数 0）→ 拒绝，消息为 `the temp file <T> was removed after it was opened (it has no other name); nothing was renamed`，不再提"另一个名字"，P 不变 |
| `a_temp_that_does_not_hold_its_report_is_not_renamed`、`a_temp_whose_name_records_no_blob_is_not_renamed` | `crates/publish/src/local.rs`（所有平台） | R18-1（S2，第 12 轮 X4 / E3）：暂存之后 T 的字节被换成别的内容 → 拒绝，消息为 `the temp file <T> does not hold the report its name records (blob <want>, found <got>); nothing was renamed`，P 与 T 的字节不变；换回正确字节后同一 T 照常提交（`Renamed`，守卫）；名字里没有 blob id → `has no blob id in its name, so what it holds cannot be checked; nothing was renamed`，什么都没改名 |
| `a_temp_that_does_not_hold_its_report_keeps_its_mark` | `crates/runtime/tests/publish_store_local_tests.rs` | R18-1：经 maintenance，有标记的 T 的字节与名字不符 → 标记保留，P 与 T 不变，一条 `publish_local_rename_pending` 写明两个 blob id |
| `the_streamed_blob_id_is_git_blob_sha`、`a_temp_that_cannot_be_read_or_changes_size_is_refused` | `crates/publish/src/local.rs`（后者在 Unix 上） | R19-1（第 14 轮 B3）：流式的 blob id 在空、短、CRLF、含 NUL 与跨多个 64 KiB 块的内容上都等于 `git_blob_sha`（短内容另与 `git hash-object` 对照），reader 每次只给几个字节时也一样；R19-2（N3）：读取返回 `EIO` → 消息 3 `cannot read the temp file <T> to check what it holds: <EIO>; nothing was renamed`；内容比元数据短或长 → `changed size while it was checked (<len> bytes by its metadata, <read> read); nothing was renamed` |
| `a_temp_refused_for_its_content_keeps_its_mode` | `crates/publish/src/local.rs`（只在 Linux 上） | R19-2（N3）：保留的 T 为 `0640`（属主可读）、字节与名字不符 → 拒绝之后仍是 `0640`，内容核对在第一次 `fchmod(0600)` 之前 |
| `publish_from_record_publishes_the_records_own_category_and_date` | `crates/cli/tests/publish_cmd_tests.rs` | R21-1（Y1）：键 `123` 与 `'123'`、同一日期各一条记录；`publish --from-record <123 的记录> --force` → 只新建一条 `123` 记录（`forced`、`from_record` 为该 id），`'123'` 的记录行与目录不变；pretty 多一行 `Record:   from publish record <ID>: category "123", date "<日期>"`；不带 `--force` 的 `--from-record <'123' 的记录>` 就是那条记录，`123` 不变 |
| `publish_from_record_refuses_an_unknown_record_or_an_unconfigured_category`、`publish_from_record_refused_runs_no_maintenance`、`publish_from_record_refuses_a_given_category_or_date`、`publish_from_record_conflict_is_refused_before_the_log_file` | `crates/cli/tests/publish_cmd_tests.rs` | R21-1：只配置 `ai`；`--force` 下未知 id、`math`、`ai` 后跟 NUL、带换行的日期 → exit 1、消息原文（键与日期转义），`publish_records` / `rule_versions` / `run_events` 行数与报告字节都不变；崩溃留下的临时文件（提交已超过一个 lease）与 P 处的旧报告在被拒的 `--from-record` 之后原样、标记保留（拒绝在 maintenance 之前）；同时给 `--category` 或 `--date` → exit 2、`publish_from_record_conflict`，在读配置之前（配置目录不存在）；R22-2：经 `run_with` 带 `--log-file <dir>/x.log` 时 exit 2、`<dir>` 未被创建 |
| `rebuild_report_to_the_registered_path_writes_exactly_there`、`rebuild_report_to_the_registered_path_refuses_what_it_cannot_write`、`rebuild_report_to_a_registered_symlink_is_refused_naming_the_flag` | `crates/cli/tests/publish_cmd_tests.rs`（Unix 上） | R21-2（Y3）：登记路径含 `"`、`'`、`$`、`\`、空格与 `é` → 该路径上的旧文件被替换为提交的字节，`output_path` 为该路径，目录里没有别的文件；没有登记路径（或为空串）、路径含 Tab → exit 1、`rebuild_registered_path_unusable`、消息原文（路径转义）、什么都不写；登记路径是链接 → `rebuild_output_not_a_regular_file`，消息写 `rebuild-report --to-registered-path <P>: it is a symlink, …`，链接与目标不变、目录里没有别的文件 |
| `args_parsing_parses_the_id_only_flags` | `crates/cli/tests/args_parsing_tests.rs` | R21-1 / R21-2 / R21-3：`publish --from-record 12 --force` 解析；与 `--date` 冲突；`publish-all --from-record` 是未知参数；`rebuild-report --to-registered-path` 需要 `--publish-id`、与 `--output` / `--date` 冲突、不接受 `--dry-run`；`--category=-x'y` 读作值，`--category -x'y` 被拒 |
| `the_rebuild_hint_names_only_the_record`、`a_shell_word_is_read_back_as_itself` | `crates/runtime/src/flows/publish/store_local.rs` | R21-3：普通路径、含 `'`、`$`、反引号、`"`、`\` 的路径与含 Tab 的路径，hint 都是 `rss-ai-news rebuild-report --publish-id 7 --to-registered-path`，没有路径时没有 hint；Z8：`/bin/sh` 对每个 shell 单词（含空串）读出 `$# = 1` 与原值 |
| `the_sqlite_token_is_the_configured_files_identity`、`a_database_section_inside_a_template_does_not_move_the_identity`、`a_non_empty_database_url_wins_over_sqlite_path`、`an_empty_database_url_falls_back_to_sqlite_path` | `crates/cli/tests/database_identity_cmd_tests.rs`（Unix 上） | R22（X1）：`database-identity` 的标记是 `sqlite\|<st_dev>\|<st_ino>\|UTF-8`，等于所配文件的 `std::fs::metadata`，pretty 只有这一行，JSON 带 `driver`、`path`、`dev`、`ino`、`encoding`；多行 `report_template` 里的 `[database]` 与 `sqlite_path = "<archive>"` 不改变它（AA1）；非空的 `DATABASE_URL` 优先，设了但为空时用 `sqlite_path` |
| `a_missing_database_is_refused_and_not_created`、`a_database_without_a_regular_file_is_refused`、`an_older_schema_is_reported_and_left_unchanged`、`a_utf16_database_reports_its_encoding`、`database_identity_accepts_dry_run` | `crates/cli/tests/database_identity_cmd_tests.rs`（Unix 上） | R22（X1）：所配文件不存在 → exit 1，文件与 `-wal` / `-shm` 都不建；`:memory:` 与 `/dev/null` → exit 1、`database_identity_refused`、消息原文；有待执行迁移的库照常报告，库文件字节与迁移历史不变；UTF-16 库报告 `UTF-16le`；接受 `--dry-run` |
| `a_hard_linked_database_is_refused_until_it_has_one_name` | `crates/cli/tests/database_identity_cmd_tests.rs`（Unix 上） | R23（DB2，AC1）：库文件有第二个名字（硬链接）→ exit 1、`database_identity_refused`、消息原文（`has 2 names (hard links)`），目录里不多任何文件（回滚日志模式）；删去第二个名字后同一个文件照常报告标记 |
| `the_postgres_token_is_the_identity_sql_and_names_the_database` | `crates/storage/tests/database_identity_pg_tests.rs`（ignored，PG 容器） | R22（X1）：只读连接上的标记等于直接执行 `POSTGRES_IDENTITY_SQL` 的结果，前缀为 `postgres\|<库名 hex>\|<oid>\|`，`rule_versions` 与 `_sqlx_migrations` 行数不变；同一服务器上另一个库的标记不同 |
| `a_missing_report_with_a_control_character_in_its_path_is_shown_escaped` | `crates/runtime/tests/publish_store_local_tests.rs` | R21-3：登记的 P 含 Tab（T2 之前登记的）、临时文件已不在 → `publish_local_file_missing` 的消息全文：P 以转义形式出现、不含原始控制字符，命令为 `rss-ai-news rebuild-report --publish-id <id> --to-registered-path`；标记保留 |
| `the_audit_command_reads_back_as_three_words`、`upgraded_legacy_record_holds_its_articles_until_an_operator_confirms` | `crates/runtime/src/flows/publish/settle.rs`；`crates/runtime/tests/publish_settle_upgrade_tests.rs` | R21-3（Z5 / Z8）：键 `ai`、`-x'y`、`L'équipe $5`、`'123'` 的列表命令经 `/bin/sh` 读回恰好三个词，第二个为 `--category=<键>`；含 Tab 的键给 `rss-ai-news publish-audit`；旧行的 settle 理由全文为 ``…confirm with `rss-ai-news --category='ai' publish-audit` and `publish-audit --found <id>` or `--absent <id>` `` |
| `publish_maintenance_does_not_rename_a_store_without_a_commit_time` | `crates/cli/tests/publish_cmd_tests.rs` | R12-2：`local_stored_at` 为空、临时文件仍可改名的旧记录与同一 P 上更新的提交 → exit 1、旧记录 `failed`、P 保留更新的字节、标记保留（storage：`a_pending_rename_without_a_commit_time_is_not_due`，PG 同名 `pg_…`） |
| `a_report_directory_spelled_in_another_case_is_the_same_directory` | `crates/publish/src/local.rs` | R11-1：大小写不敏感的卷上，配置写法 `AI` 与磁盘上的 `ai` 是同一目录（两边都取规范形式），照常改名 |
| `a_refusal_before_any_read_shows_the_candidates_as_unknown`、`rebuild_report_refuses_an_output_that_is_a_symlink`、`rebuild_report_refuses_an_output_that_is_a_fifo`、`rebuild_report_replaces_a_regular_output_atomically_keeping_its_mode` | `crates/cli/tests/publish_cmd_tests.rs` | R11-3：读取之前即被拒绝的 `--found` 显示的候选状态为 unknown。R11-5：`--output` 是指向 Q 的链接 / 无读者的 FIFO → 拒绝（exit 1）、Q 不变、不等待；普通 0640 文件 → 原子替换（旧硬链接保留旧字节）、权限 0640、内容正确 |
| `a_candidate_not_looked_for_is_unknown` | `crates/runtime/tests/publish_audit_tests.rs` | R10-4：HEAD 读取 503（或没有远端目标）→ 有候选的记录候选状态为 unknown，`--absent` 保存的证据摘要为 "candidate unknown (not checked)"；查找完成而没看到 → not seen |
| `a_same_day_plain_publish_completes_a_pending_local_rename`、`a_missing_report_rebuilt_in_place_clears_its_pending_rename`、`publish_audit_listing_writes_nothing`、`audit_absent_then_forced_publish_puts_the_released_article_in_the_new_report` | `crates/cli/tests/publish_cmd_tests.rs` | R9 Q6：提交、改名失败（P 为旧文件）、一个 lease 之后同日普通 `publish`（以及 `publish-all`）→ P 为新内容；R9 Q5：临时文件不见、P 为旧文件 → 标记保留、`publish_local_file_missing`，`rebuild-report --publish-id <id> --output <P>` 写回提交的字节后下一次运行清标记；R9 Q10：无参数列出不新增 config 版本行；R9 Q12：真实 CLI `--absent` → `publish --date D --force`（生产的 pending render 路径）→ 释放的文章 id 在新报告中 |
| `a_store_that_dies_before_its_commit_leaves_no_report_at_the_path`、`a_rename_that_fails_after_the_commit_is_completed_by_the_next_run`、`a_superseded_pending_rename_is_discarded` | `crates/runtime/tests/publish_store_local_tests.rs` | R8 D2：暂存之后、提交之前死亡 → 目标路径没有文件、记录仍 `rendered`、文章未发布，另一分类随后可用该路径、本记录重试被拒；提交之后改名失败、目标处有旧文件 → 已推进、文章已发布、旧文件与临时文件都在，lease 内不动，lease 之后改名就位、标记清空；已被更晚的记录登记同一路径 → 临时文件丢弃，不覆盖新报告 |
| `single_write_without_a_recorded_blob_is_refused_before_sending`、`batch_member_without_a_recorded_blob_fails_alone_before_sending` | `crates/runtime/tests/publish_remote_tests.rs` | R7 N5：无 blob → `invalid_path`、零写入；批量中只该成员失败 |
| `sqlite_0011_converts_released_rows_and_rolls_back_to_one_blob` | `crates/storage/tests/publish_candidates_migration_tests.rs` | 0011 (a) / (b) 转换、能证明未写入的 kind 不动、down 改回列名只留集合末项（PG 同名 `pg_…`） |
| `sqlite_releases_apply_the_candidate_update_and_the_final_kind_rule` | `crates/storage/tests/publish_stage_recovery_tests.rs` | `Keep` / `Remove` / `Clear` 与最终 kind 规则：deferred、计预算、永久、耗尽 sweep（PG 同名 `pg_…`） |
| `failed_unknown_owner_holds_its_articles_everywhere_a_new_send_could_reuse_them` | `crates/storage/tests/publish_freeze_tests.rs` | R7 L4：failed-unknown 在两条选稿与 freeze 复查中都是持有者；`remote_write_absent` / 普通失败不是 |
| `freeze_after_the_owner_became_failed_unknown_since_selection_is_refused` | 同上 | R7 N1 审查交错：B 选稿 → A 冻结并成为 failed-unknown → B 冻结被拒，只有一个快照持有文章（PG：`pg_freeze_refuses_an_article_of_a_failed_unknown_owner`） |
| `pre_upgrade_frozen_snapshot_waits_for_its_failed_unknown_owner` | 同上 | R7 L4 / DR2 #4：升级前冻结的较小 id 快照被 failed-unknown 持有者挡住；缺失后放行，找到后已发布者胜出（PG：`pg_snapshot_ownership_conflict_prefers_published_then_lowest_id`） |
| `settle_candidates_are_scoped_by_the_selection_window_and_least_recently_touched_first`、`settle_skipped_lists_failed_unknown_records_of_other_destinations`、`settle_found_and_absent_are_guarded_by_failed_unknown` | 同上 | settle 列表：按快照文章的时间窗（不看报告日期）、目标身份、有记录写入、等待已过、`updated_at` 顺序与上限；旧行另列；其它目标身份另列；found / absent 只作用于 failed-unknown（PG：`pg_settle_found_and_absent_are_guarded_by_failed_unknown`） |
| `operator_confirmation_rechecks_the_destination_holder`、`failed_unknown_records_are_listed_for_the_audit` | 同上 | R7 L3 / 审查 #5：运维确认复查目的地持有者（未决或已发布 → 拒绝），确认后该记录持有目的地；审计列表（PG：`pg_operator_confirmation_rechecks_the_destination_holder`） |
| `find_remote_blobs_reads_one_head_then_the_recorded_path`、`inspect_remote_path_walks_the_trees_to_the_entry_mode`、`head_commit_and_blob_at_a_commit_are_single_reads`、`path_history_lists_the_commits_of_a_path_from_a_pinned_commit`、`for_destination_targets_another_repository_and_branch` | `crates/publish/tests/github_target_tests.rs` | 候选核对：一次 HEAD 读取，再读该 commit 上记录的路径；R8 P6：Trees API 逐级查到条目，按 mode 区分普通文件 / symlink / submodule / 目录，截断的列表 → 错误；历史从固定提交读、多请求一个判断截断；R8 P5：另一目的地的目标保留凭据与前缀，畸形身份 → 无 |
| `hanging_error_body_keeps_the_status_within_the_deadline`、`hanging_422_body_is_not_a_non_fast_forward` | `crates/publish/tests/github_write_once_tests.rs` | R7 S-a：响应体挂起时在调用方 deadline 之前按状态分类；422 不重建 |
| `the_budget_is_five_seconds_or_less_before_the_deadline` | `crates/publish/src/deadline.rs` | 错误响应体读取时限 = min(5 s, deadline − 250 ms) |
| `content_already_there_is_reported_only_after_the_guard` | `crates/publish/tests/github_write_guard_tests.rs` | 单报告幂等命中：先问 guard 再报告回执 |
| `unreadable_refusal_body_keeps_the_status`、`unreadable_success_body_stays_ambiguous` | `crates/publish/tests/github_write_once_tests.rs` | R6：409 / 429 响应体中断 → 明确拒绝 / 限流（`retry-after` 期限保留）、不核对；2xx 响应体中断 → 歧义，先核对 HEAD |
| `store_local_refuses_a_path_another_category_stored_on_another_date` | `crates/runtime/tests/publish_store_local_tests.rs` | B2：`{MM}/{DD}`（ai，01-02）与 `{DD}/{MM}`（math，02-01）→ 第二个不写文件、`failed`、`local_path_conflict`，消息与事件点名两个分类 |
| `store_local_lets_a_category_replace_its_own_file` | 同上 | B2 只拦其它分类：同一分类在两个日期写同一路径照常覆盖 |
| `local_store_commit_checks_other_categories_then_advances_and_promotes`、`pending_renames_are_listed_until_cleared_and_marked_superseded` | `crates/storage/tests/publish_terminal_advance_tests.rs` | R8 D2：本地提交的持有者为其它分类、任何状态、id 最小者、按存储的拼写比较，被持有 / 租约已失 / 文章已不 ready → 什么都不写；提交写下路径与待改名并晋升文章；待改名按提交时刻列出、被更晚的同路径提交标为 superseded、清除后不再列出（PG：`pg_local_store_commit_checks_other_categories_then_advances`） |
| `every_write_pool_connection_is_wal_with_synchronous_full` | `crates/storage/tests/sqlite_write_pool_tests.rs` | R8 P7：写池的每条连接 WAL + `synchronous = FULL`（PG：`pg_authorisation_and_local_commit_wait_for_a_durable_commit`，连接默认 `off` 时授权与本地提交仍以 `on` 执行） |
| `legacy_records_page_by_id_and_count_the_rest` | `crates/storage/tests/publish_freeze_tests.rs` | R8 P10：旧行按 id 分页、计数之后的行 |
| `pg_unsettled_write_holds_its_destination_against_the_same_category`、`pg_authorisation_time_is_the_first_of_the_current_set` | `crates/storage/tests/publish_record_pg_tests.rs` | R8 P1：未决写入对同分类也占用，同分类已发布不占用（SQLite：`sqlite_authorize_is_held_by_another_categorys_destination` 的同分类行）；R8 D1：第二次授权保留首次授权时刻（SQLite：`sqlite_authorize_checks_ownership_then_appends_deduplicated_capped_candidates`） |
| `refused_guard_sends_no_contents_put`、`confirmed_guard_lets_the_contents_put_through`、`refused_guard_sends_no_ref_patch`、`rebuild_after_a_non_fast_forward_asks_the_guard_again` | `crates/publish/tests/github_write_guard_tests.rs` | `WriteGuard` 的位置：单报告在内容读取之后、PUT 之前；批量在建好 commit 之后、PATCH 之前；422 重建再问一次，拒绝即不发 |
| `git_blob_sha_matches_git_hash_object` | `crates/publish/src/github.rs` | blob sha 与 `git hash-object` 一致（含中文） |
| `auth_failure_maps_to_github_auth_failed` | 同上 | 401 映射 |
| `chinese_path_leaves_the_client_percent_encoded_on_get_and_put` | `crates/publish/tests/github_contents_path_tests.rs` | 中文路径请求行按段编码（原始字节） |
| `create_chinese_path_sends_encoded_get_then_put_without_sha` | 同上 | 新建：GET 404 → PUT 无 sha；ref 编码 |
| `update_chinese_path_sends_encoded_get_then_put_with_existing_sha` | 同上 | 更新：GET 200 → PUT 带 sha |
| `space_and_reserved_characters_are_encoded_exactly_once_per_segment` | 同上 | 空格 / `%#?` 只编码一次 |
| `ascii_path_request_target_is_unchanged` | 同上 | ASCII 路径回归 |
| `batch_ref_routes_encode_hash_percent_and_keep_slashes_in_the_branch` | `crates/publish/tests/github_ref_route_tests.rs` | ref GET / PATCH 分支名按段编码（原始请求行，`#` `%` `/`） |
| `plain_hierarchical_branch_ref_route_is_unchanged` | 同上 | 含 `/` 的普通分支名不变 |
| `transport_failure_after_the_ref_patch_is_verified_against_head` | 同上 | PATCH 发出后连接断开（传输失败）→ 只读核对 HEAD → 记成功；PATCH 恰 1 次 |
| `landed_put_with_a_dropped_connection_is_sent_once_and_verified` | `crates/publish/tests/github_write_once_tests.rs` | 客户端不透明重发（R3F-B1）：PUT 落地后断线，若重发会 422；实际只 1 次 PUT，核对 HEAD 记回执 |
| `rate_limited_request_is_not_resent_by_the_client` | 同上 | 429 不在本次 claim 内重发（窗口内恰 1 个请求） |
| `contents_get_failure_keeps_operation_status_message_and_request_id` | 同上 | 失败保留操作、状态、固定词表摘要、request id；服务端回显的正文标记与 token 不出现 |
| `malformed_or_token_bearing_request_id_is_dropped` | 同上 | 形状不符（含 `12:34` 等非五组值，R3F-B6）或含 token 的 request id 整值丢弃 |
| `auth_failures_keep_the_actual_status_and_request_id` | 同上 | 401 / 403 认证失败保留实际状态、操作、request id |
| `rate_limits_keep_operation_status_and_request_id` | 同上 | 两类 403 限流与 429 保留上下文 |
| `oversized_success_keeps_its_request_context` | 同上 | 过大成功响应保留上下文 |
| `success_missing_a_required_field_keeps_its_request_context` | 同上 | 缺字段 2xx：502 + 实际状态 + request id |
| `contents_200_without_sha_is_a_protocol_error` | 同上 | Contents 200 无 sha → 协议错误 |
| `response_reason_keeps_only_known_phrases_never_server_text` | `crates/publish/src/github.rs` | 持久化原因只来自固定词表 |
| `request_id_is_kept_only_in_githubs_shape_and_never_with_the_token` | 同上 | request id 整值校验：只接受五组十六进制 |
| `github_failure_persists_only_sanitized_reason_and_valid_request_id` | `crates/runtime/tests/publish_remote_tests.rs` | `last_error` 与 `publish_failed` 事件均不含回显标记与 token；事件 payload 含 `operation` / `http_status` / `request_id` |
| `contents_put_failure_keeps_operation_and_request_id` | 同上 | PUT 失败上下文 |
| `contents_rate_limited_403_is_still_retryable_with_request_context` | 同上 | 403 限流分类不变 |
| `rate_limit_maps_to_github_rate_limit` | 同上 | 429 映射 |
| `forbidden_with_exhausted_quota_maps_to_retryable_rate_limit` | 同上 | 403 + remaining=0 → 限流 |
| `forbidden_with_retry_after_maps_to_retryable_rate_limit` | 同上 | 403 + retry-after → 限流 |
| `forbidden_without_rate_limit_signals_maps_to_auth_failed` | 同上 | 普通 403 → 认证失败 |
| `status_403_naming_a_rate_limit_maps_to_rate_limit` | `crates/publish/tests/github_classify_tests.rs` | message 含 (secondary) rate limit |
| `status_403_without_rate_limit_signal_maps_to_auth_failed` | 同上 | 普通 403 |
| `forbidden_with_an_http_date_retry_after_is_a_rate_limit_until_that_date` | 同上 | HTTP 日期形式 `retry-after` |
| `obsolete_http_date_forms_of_retry_after_give_the_real_deadline` | 同上 | RFC 850 与 asctime 形式的 `retry-after` 得到真实期限，而非 60 s 回退（R3F-S11） |
| `unparsable_retry_after_still_marks_a_403_as_rate_limited` | 同上 | 头存在即限流信号 |
| `oversized_retry_after_seconds_are_capped_without_overflow` | 同上 | 超大秒数封顶、无溢出 |
| `past_http_date_retry_after_means_now` | 同上 | 过去日期 = now |
| `rate_limit_phrase_past_the_diagnostic_cap_is_still_a_rate_limit` | `crates/publish/tests/github_contents_path_tests.rs` | 8 KiB 之后的 "rate limit" 仍识别 |
| `http_date_retry_after_on_a_403_is_a_rate_limit` | 同上 | 线上 403 + HTTP 日期 |
| `local_fs_target_rejects_path_with_parent_traversal` | `crates/publish/tests/local_target_tests.rs` | 路径穿越拒绝 |
| `local_fs_target_creates_parent_directories` | 同上 | 父目录自建 |
| `local_fs_target_replaces_existing_report_without_truncating_it_in_place` | 同上 | 临时文件 + rename，不原地截断 |
| `local_fs_target_rejects_parent_symlink_escaping_the_root` | 同上 | 越界父目录链接拒绝 |
| `local_fs_target_rejects_destination_symlink_escaping_the_root` | 同上 | 越界目标链接拒绝 |
| `local_fs_target_follows_symlinks_that_stay_inside_the_root` | 同上 | 根内链接照常 |
| `interrupted_write_before_commit_leaves_old_report_intact` | `crates/publish/src/local.rs` | 中断写保留旧报告 |
| `taken_temp_name_is_neither_written_nor_removed` | 同上 | 临时名被占用：不碰他人文件，换名 |
| `every_temp_name_taken_is_an_error_that_removes_nothing` | 同上 | 重试耗尽报错且不删任何文件 |
| `temp_names_are_short_and_unique` | 同上 | 临时名短且唯一 |
| `first_create_temp_file_is_created_0600` | 同上 | 临时文件（含首次创建，无文件可替换）一律 0600 创建（R3F-S9） |
| `local_fs_target_keeps_the_permissions_of_the_report_it_replaces` | `crates/publish/tests/local_target_tests.rs` | 替换保留 0600 / 0640 |
| `local_fs_target_new_report_gets_the_default_create_permissions` | 同上 | 新报告最终为默认创建权限（0600 临时文件写完后设定） |
| `local_fs_target_publishes_a_report_whose_name_is_near_the_name_limit` | `crates/publish/tests/local_target_tests.rs` | 240 字节文件名可发布、无残留临时文件 |
| `publish_force_creates_unique_non_active_render_versions_on_a_fresh_db` | `crates/cli/tests/publish_cmd_tests.rs` | --force 每次唯一且非 active |
| `bootstrap_refuses_a_superseded_default_rule_when_none_is_active` | `crates/runtime/tests/publish_rule_bootstrap_tests.rs` | 无 active render 规则（default 已 superseded）→ 建记录前报错 |
| `bootstrap_refuses_a_superseded_default_selection_policy` | 同上 | selection_policy 同规则 |
| `bootstrap_returns_the_active_rules_and_seeds_them_on_a_fresh_db` | 同上 | 新库登记 active；已有非 default active 行照用 |
| `publish_all_refuses_categories_whose_paths_collide_on_the_report_date` | `crates/cli/tests/publish_cmd_tests.rs` | 真实日期路径碰撞在写入前拦截 |
| `publish_all_collision_check_runs_before_any_database_write` | 同上 | 碰撞检查早于打开存储：空库不建库，已有库的 rule_versions（含 config）不变 |
| `month_day_and_day_month_templates_collide_on_eleven_eleven` | `crates/runtime/src/flows/publish/paths.rs` | 11-11 碰撞 / 其它日期不碰撞 |
| `paths_differing_only_in_case_collide` | 同上 | 仅大小写不同的路径碰撞 |
| `a_report_path_that_is_another_reports_directory_collides` | 同上 | 文件路径是另一路径的父目录 → 碰撞 |
| `paths_differing_only_in_letter_case_collide` | `crates/config/src/validate/checks.rs` | 共享碰撞规则：大小写折叠（含非 ASCII）、整段父子、整段前缀才算 |
| `long_s_and_s_collide` | 同上 | `ſ`（U+017F）与 `s` 同名（R3F-B3） |
| `sharp_s_capital_sharp_s_and_double_s_collide` | 同上 | `Straße`、`STRASSE`、`Straẞe`（U+1E9E）同名（R4-6） |
| `capital_sharp_s_parent_directory_collides_with_a_child_path` | 同上 | `ẞ` 目录与 `ss` 子路径按整段父子碰撞（R4-6） |
| `composed_and_decomposed_letters_collide` | 同上 | 组合 `é` 与分解 `e`+U+0301（含大写）同名 |
| `caseless_normalization_also_applies_to_parent_directories` | 同上 | 整段父子判定同样用该比较键 |
| `publish_default_date_uses_the_effective_timezone_and_rejects_unknown_zones` | `crates/cli/tests/publish_cmd_tests.rs` | 默认日期按目标时区；未知时区写库前报错 |
| `shanghai_after_midnight_is_the_local_date_not_the_utc_date` | `crates/runtime/src/flows/publish/report_date.rs` | 2026-11-21T00:30+08:00 → 2026-11-21（另含负偏移、夏令时、未知时区用例） |
| `real_iana_zones_are_accepted_and_made_up_ones_rejected` | `crates/config/src/validate/checks.rs` | validate 按 IANA 库校验 |
| `etc_unknown_is_rejected_in_any_case` | 同上 | 共享解析拒绝 `Etc/Unknown`（任意大小写） |
| `surrounding_whitespace_is_not_trimmed_away` | 同上 | 不 trim，三处同规则 |
| `etc_unknown_is_an_error_not_a_utc_fallback` | `crates/runtime/src/flows/publish/report_date.rs` | 运行时默认日期拒绝 `Etc/Unknown` |
| `etc_unknown_and_padded_names_fail_like_in_validate` | `crates/runtime/src/doctor/health.rs` | doctor 与 validate 一致 |
| `publish_category_never_claims_another_categorys_pending_record` | `crates/cli/tests/publish_cmd_tests.rs` | 命令层跨分类 record 隔离 |
| `sqlite_lease_predicates_compare_instants_not_rfc3339_text` | `crates/storage/tests/publish_stage_recovery_tests.rs` | SQLite lease 谓词按时刻（.5Z vs 整秒 now） |
| `sqlite_claim_lease_is_not_expired_before_its_instant` | 同上 | claim 写入的 lease 不提前过期 |
| `pg_lease_predicates_treat_subsecond_lease_as_live` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 同语义 |
| `pg_claim_by_ids_skips_row_locked_by_another_transaction` | `crates/storage/tests/publish_record_pg_tests.rs` | PG 按 ID claim `SKIP LOCKED` 不阻塞 |
| `publish_store_local_failure_is_reported_as_failure` | 同上 | 本地写失败 → exit 1 |

## 按记录 ID 精确续跑（J-37）

`publish --resume-record <ID>` 单独使用。真实 CLI 用临时 SQLite 库建立同日普通记录与带稿件的强制记录，在强制记录冻结后中断。改变分类显示名、Markdown 模板和路径模板后再次调用，验证仍按原路径、原标题与原模板渲染。在本地写入之前再次中断，此时可直接读取数据库内已登记的 Markdown。恢复成功时逐字节核对文件，`rebuild-report --publish-id <ID>` 的输出也须与文件完全一致。移走已发布的文件再运行精确续跑，验证回执仍带原记录 ID、规则版本、文章数与本地路径，文件保持缺失。同日期的普通记录始终保持原状态与尝试次数。

升级前记录的夹具保留已冻结文章和中间状态。缺少原始渲染凭据时，CLI 退出 1，JSON 标明 `publish_resume_refused` 及记录 ID。程序没有生成日报，发布记录的状态、尝试次数、文章状态、记录数与渲染规则数保持原值。六种参数冲突分别验证退出 2、提示冲突及无数据库创建。真实 CLI 的本地用例见 [J-37 测试](../../../tests/user_journeys/resume_publish.rs)。

对 `stored_local` 与 `failed` 两类带 `remote_write_unverified` 的记录，真实 GitHub 适配器连接本机 HTTP 替身。固定 HEAD 或路径历史有获授权的 blob 时，核对落库的提交 SHA、远端路径与文章终态；再次运行时连读取请求也为零。缺文件、同名异内容、候选歧义、缺授权或原始字节不符时，重复调用均明确拒绝。所有分支逐次检查远端写入为零、另一份日报及其文章未受影响；拒绝还要保留原尝试次数、候选及稿件归属。[远端续跑验收](../../../crates/runtime/tests/publish_remote_recovery/resume.rs)

## 当前状态

`passing`

## 相关文档

- 设计：[../../plan/04-publish.md](../../plan/04-publish.md)
- 状态机：[../../plan/08-state-machines.md](../../plan/08-state-machines.md)（PublishState）
- 模板与 path：[../../plan/06-config.md](../../plan/06-config.md) §[publish.template]
- 决策：`../../adr/0003-publish-snapshot-immutable.md`、`../../adr/0008-per-category-path-template.md`

## 过期与归属

[J-65、J-68](../../operations/user-journeys.md) 要求维护只处理明确处于交付前的过期记录。`screening::scheduled_retirement_keeps_history_and_allows_exactly_one_new_delivery` 另用真实 CLI 中断 force、排除显式日期、过期后重新选稿、检查历史、正文和再次发布。跨午夜回归 `crossing_midnight_does_not_retire_the_preflight_report_date` 通过 `publish-all` 的预检后入口验证本次报告日受保护，到下个报告日才可写入 `failed / stale_snapshot`。
