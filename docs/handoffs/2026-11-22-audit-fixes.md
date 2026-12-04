# 2026-11-21 审计修复与两起线上事故（中文路径 400 / AI 任务生成饥饿）

- 日期：2026-11-22
- 作者 / Agent：Claude Code（Opus 5.5，集成）+ 各包 Opus 子代理（实现）+ Codex gpt-6.2-astra（独立审计 / 复审）
- 分支：`audit/2026-11-fixes`（基于 `main` f420d95）
- 当前 HEAD：见 `git log -1`
- 相关 commit：`f420d95..HEAD`，每个非合并提交以 `[ID]` 标注对应发现（A*/B*/C*/D*、R1-*/R2-*/R3-*、R3E/R3F/R3G-*）
- 相关 tag / release：N/A（未推送、未发布、未部署）
- 状态：`validated`（仅本地）

## 工作摘要

对 v0.10.4 做全仓审计（Claude 初审 + Codex 盲审 + 对抗核查），按用户批准的设计修复全部经核实的发现，
并修复 2026-11-21 的两起线上事故：单报告 GitHub Contents API 对中文路径返回 400（路径未逐段百分号编码），
以及四个分类在 08:30 发布前没有任何 AI 任务（task_gen / AI claim 按最小 id 服务、无视发布窗口）。
修复后又经三轮 Codex 复审；每轮都还有新发现，**没有一轮给出"通过"**。最后一轮（H1–H3，`26b2282..88d544f`）
只做了一次只出报告的审查，其 2 个 BLOCKER、4 个 SHOULD_FIX 未修，记入下方遗留风险。

## 影响范围

- crate / 模块：extractor、feed、storage（全部 repo）、runtime（extract / ingest / ai_run / backfill / reindex /
  decision_run / publish / replay / rebuild_report / doctor）、publish、report、config、cli（ingest / ai_run / publish /
  publish_all / rebuild_report / reindex / replay / run）、tools/acceptance、.github、docker
- 真相源对象：FeedSource、FeedEntry、Article、ArticleAiResult、PublishRecord、PublishItem、RuleVersion、ReindexJob、DecisionResult
- 额外影响：
  - migration `0008_publish_stage_budget_and_item_article_index`（`stage_attempt_count`、`next_attempt_at`、
    `idx_publish_items_article`）、`0009_ai_share_state_and_article_origin_index`（`ai_fresh_share_state`、
    `idx_articles_origin_feed_entry`），两方言 up/down，已 pin
  - 新 ADR 0012（按阶段发布预算 + 快照归属 + 歧义写入核对）
  - CLI 行为：默认报告日期按 target_timezone；`run` 在 ingest 失败后继续 AI / publish；extract 批次超预算时缩批；
    新的 summary 字段与退出码（extract / ai 自身存储失败 → 1）
  - 新依赖：`encoding_rs`、`jiff`（tzdb bundle）、`unicode-normalization`、`httpdate`、`sha1`（均为小型、多数已在锁文件中）
  - CI：发布前强制同 SHA 的 PG lane 与 cargo audit；按版本推送后"对齐到最高已发布版本"的别名晋升；action SHA pin；
    dependabot github-actions / docker；权限与超时；工具链与部署版本一致性检查；scheduler 真实执行 smoke

## 关键变更

### 用户批准的契约变更（constitution §7.1，2026-11-21）

- 发布重试预算按阶段计（`stage_attempt_count`），`attempt_count` 保留为累计审计
- 选稿排除已在其他非 failed 快照中的文章；freeze 事务内复查；failed 释放归属
- 默认报告日期按有效 target_timezone
- `run` 在 ingest 失败后仍在数据库可用时跑 AI 与 publish，退出码反映 ingest 失败

### 线上事故

- 事故 1：Contents GET/PUT 与 Git ref 路由逐段编码，`ref` 作为编码后的查询参数；失败保留操作、状态、固定词表原因与
  GitHub request id；发布客户端禁用透明重试；歧义写入先只读核对 HEAD，核对未完成则保留阶段与归属、退款预算
- 事故 2：task_gen 与 AI claim 给发布窗内文章有界份额（窗口内先到期者优先、article id 打平），旧积压保留非零份额；
  batch=1 时按 `ai_fresh_share_state` 跨 run 轮换；窗口内 C3 对账计入 fresh 份额

### 其余（按领域）

- 抽取：CJK 按 floor(字数/2) 计词；按 BOM / Content-Type / meta 预扫描解码（不猜未声明编码）；存储瞬时错误走预算重试；
  article 写入与 entry 推进同一事务；429 可重试并遵守 Retry-After；Referer 关闭；Atom alternate 链接；`--category` 约束 extract
- 存储：SQLite lease / TTL 按时刻比较（共享 helper）；SQLite 扩展忙 / 锁码可重试；PG AI claim `FOR UPDATE OF aar`；
  304 保留 validator；fetch 回写带端点保护
- 发布：本地原子写与权限保留、Unicode 大小写 / 规范化不敏感的路径碰撞；generated_at 固定；force 版本唯一且不 active；
  规则版本登记下沉 runtime；限流等待持久化
- reindex / decision：可续跑（规则指纹）、批内事务与续租、PG 保存点、decision keyset 游标、NUL 安全前缀
- 分层：replay 下沉为只读 `ReplayFlow` + 存储投影

## 验证与验收

### 自动化验证（集成分支最终 HEAD）

- `cargo fmt --all -- --check`：通过
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过
- 以下三条在 `88d544f`（全部包合并后）一次通过，无重试：
- `CARGO_PROFILE_RELEASE_STRIP=none cargo acceptance run --lane static --lane workspace --lane sqlite --lane release --expected-version 0.10.4`：通过（38 步）
- `DATABASE_URL=<一次性 PG 16 容器> cargo acceptance run --lane postgres`：通过（8 步，含 storage `--ignored` PG 测试与 CLI migrate run/check）
- `cargo acceptance run --lane docker`：通过（15 步，三镜像构建 + scheduler 真实执行带空格参数的 job）
- 之后的提交只改本 handoff 与 `docs/map/architecture-code.lisp`
- 第四轮合并后（`4416f6c`）：static / workspace / sqlite / release 通过（38 步），docker 通过（15 步）；postgres lane 的
  7 个非 storage 步骤（含真实 PG 16 上的 CLI migrate run/check）通过；其 storage 步骤 3 次因本机端口冲突失败（每次不同的测试
  二进制，均为 `expected to read 1414811696 bytes` / 非 PG 协议应答，127.0.0.1 上有 VS Code / Electron / node / claude 监听
  55xxx–59xxx），直接运行 `cargo test -p rss-ai-news-storage --locked --no-fail-fast -- --ignored --test-threads=1`：95 passed，0 failed

### 手工验收

- release.yml 的晋升、门禁与标签核对：未执行（需真实 tag；脚本已用本地 registry 与假 registry 验证）
- 真实 GitHub / RSSHub / AI 请求：未执行

## 结果

- 全部门禁通过，但**最后一次审查未通过**（见遗留风险前两条）；是否合并由 Develata 审阅后决定。未推送。
- 事故 2 的修复保证新文章有份额，不保证覆盖：默认批大小下每分类每次 ai-run 只生成约 10 个窗口内任务；
  积压量远大于此时，不调整调度频率或 task_gen 容量，08:30 前无 AI 任务的现象仍可能复现。
- 首次真实发布前先在 tag 上观察新 release.yml。

### 升级影响（对现有部署）

- 未知时区（含 `Etc/Unknown`）→ 配置错误退出 78；RSSHub 展开结果必须是 http(s) 且带 host
- lease 连一整波 extract 都放不下 → 跳过 extract、退出 1；extract / ai-run 自身存储失败 → 退出 1
- 暂停 / 归档源的待抓取条目不再被 extract 领取
- 第一次写命令自动应用迁移 0008、0009；版本号仍是 0.10.4
- 部署前建议先用新二进制对生产配置跑一次 `validate-config`

## 风险与后续事项

第四轮（R4，2026-11-22，用户要求"先修再落地"）修了上一轮审查的 2 BLOCKER + 4 SHOULD_FIX + 2 NICE（提交带 `[R4-N]`）。
随后一次只出报告的 Codex 复核：3 项 CLOSED、5 项 PARTIAL，并在**新加的恢复路径**上报告（未修，未经本会话独立复现）：
- BLOCKER：恢复时 HEAD 已命中、但回执落库遇可重试数据库错误，记录只返回 Failed、留下 lease；lease 到期后若阶段预算已满会被
  清扫为 `failed` 并释放归属。修复方向：该分支走 owner 守卫的 deferred release，保留恢复标记。
- BLOCKER：歧义写入后、恢复前修改了 `github_path_prefix`，恢复会核对新路径的 404 并再写一份。修复方向：记录歧义写入当时的
  最终路径与 blob SHA，恢复按原值核对（目标身份目前不含 path_prefix，B4 已知限制）。
- SHOULD_FIX：批内一条恢复记录被限流后，同批后续请求仍继续发；ADR 人工核对可能拿到被同路径覆盖的本地文件、且首次 SELECT 未
  排除仍有有效 lease 的行；registry 适配器在无凭据时接受任意主机的匿名 404（工作流本身总传凭据）；fresh 游标用 0 表示"从头"，
  显式 id=0 的导入数据可卡住 batch=1。
- NICE：全批均经恢复命中时批级 `commit_sha` 为 None；docker lane 等于截止时刻仍判成功。

既有：
- 记录若反复以"未核实"或"限流等待"结束，永不进入 failed 并持有文章（ADR 0012 §3/§3a）
- 限流等待上限 1 h、extract Retry-After 上限 1 天：超出的服务器期限会被提前重试
- 旧端点的 200 响应在过期判定前仍可能写入 entries
- 并发 batch=1 worker 的轮换是尽力而为；SQLite 亚毫秒窗口边界
- release 脚本改为以认证的精确 manifest HEAD 判定 tag 缺失（R4-2）；首次真实 GHCR 运行仍需确认 token 交换
- doctor deep scan 仍比较累计 attempt_count；doctor 不读 RSSHub 展开标记
- 刻意未做：未声明编码页的 windows-1252 猜测、extract 排除集合改造、去除 aws-lc JWT、合并 html5ever、release LTO、arm64 镜像
- 遗留在中间提交上的 bisect 风险：部分包的中间提交单独不能通过 clippy / static lane（各包报告已列出）

## 给下一位 Agent 的备注

- 入口：`docs/adr/0012-*.md`、`docs/plan/03-ai.md §5.1/§5.2`、`docs/plan/04-publish.md`、`docs/plan/02-extract.md §5`
- 提交消息里的 `[ID]` 对应会话内的审计 / 处置清单，该清单未入库（含生产细节，仓库公开）；每个提交本身已写明修复内容
- 事故 1 相关提交：c83c1e8、06fa4d0、d7c1e87、4ab654f、8aab7d0、7cfd822、15751b0、9a01405；锁定测试在
  `crates/publish/tests/github_{contents_path,ref_route,write_once,batch_idempotency,classify}_tests.rs`
- 事故 2 相关提交：4ca3347、31b2d3b、79b7919、3ce4ece、9577bba、b48657a、13301b0；锁定测试为
  `crates/runtime/tests/ai_run_tests.rs` 中的 `fresh_*` / `batch_size_*` / `older_backlog_*` 用例
- 两起事故的修复分散在本分支多个提交中，不是两个独立的最小补丁；如需先单独热修，可按上面的提交挑选

## 2026-11-23 追加：R5 —— 第四轮复核遗留的两个 BLOCKER 及两轮复审发现

- 作者 / Agent：Claude Code（Opus 5.5，实现与集成）+ Codex gpt-6.2-astra（独立复审，max，三轮）
- 分支：`fix/r5-recovery-blockers`（基于 `main` `cb5f562`，即 PR #10 合并后）
- 相关 commit：`7b2d931` [R5-1]、`eeaa719` [R5-2]、`4e4fb02` [R5-3..R5-5]、`5c1ab54` [R5-6..R5-9]、`2f36cc9` [R5-10]
  （`cb5f562..HEAD`）
- 相关 tag / release：N/A（未推送、未发布、未部署）
- 状态：`validated`（仅本地）；第三轮独立复审仍判 BLOCKER，按 Develata 决定只修其中的缺陷后停止（未再复审）

### 工作摘要

修上文"风险与后续事项"中第四轮只出报告复核留下的两个 BLOCKER：恢复命中后回执落库失败被 sweep 成 `failed`（R5-1），以及
歧义写入后改 `github_path_prefix` 导致恢复去新路径判缺失、再写一份（R5-2，migration 0010，Develata 按宪法 §7.1 批准）。
第一轮独立复审（`cb5f562..eeaa719`）判两条主场景成立，另给 3 个 BLOCKER → R5-3/4/5（Develata 决定全修；跨批次路径占用按
Develata 批准的"数据库持久检查"实现）。第二轮（`cb5f562..4e4fb02`）又给 4 个 BLOCKER → R5-6/7/8/9（Develata 决定全修）。
第三轮（`cb5f562..5c1ab54`）再给 4 个 BLOCKER；Develata 决定只修其中确属本分支实现缺陷的部分（R5-10），其余记录在案、不再追加轮次。

### 关键变更

- R5-1：远端终态推进（拿到回执之后）返回任何存储错误 → deferred（保态、退还、`remote_write_unverified`），下一次比对补回执。
- R5-2：migration 0010（`unverified_write_path` / `unverified_write_blob_sha`，两方言 up/down，已 pin）；恢复按记录的确切
  路径与 blob 在固定 HEAD 上核对（`PublishTarget::remote_blob` / `find_remote_blob`）。
- R5-3：每个写请求发出前带守卫登记恢复标记与路径 / blob（`record_remote_write`，保留 lease）。
- R5-4：在记录的路径上确认缺失、但本次要写别处 → 不写、保留记录；ADR 给出普通记录的人工解除语句。
- R5-5：另一分类已发布于 / 未决于同一目的地 → 不写、退还、`remote_path_conflict`（单条与批量、跨运行）。
- R5-6：恢复标记不变量（恢复中一律保留；新记录只有 4xx 拒绝或未发出才清空；5xx / 超时保留）；新的
  `release_retryable_failure_keeping_mark`；持久化 kind 为恢复 kind，事件带真实 `error_kind` 与 `recovery_mark_kept`。
- R5-7：登记与占用检查同一事务（SQLite 写先行取写锁；PG `READ COMMITTED` + 目的地 advisory lock）。
- R5-8：占用比较只折叠 ASCII 大小写（SQLite `lower()`、PG `translate()`，非 ASCII 两方言一致）；存储的身份与回执不变。
- R5-9：`WriteGuard` 在 PUT / PATCH 之前、依赖的读取之后按 lease owner 复核（422 重建再问）；批量任一成员闸口租约已失则整批不发。
- R5-10：恢复中的记录本次写入被拒或未发出时写回 claim 时那一对；"已发出"以 `WriteGuard` 放行为准；租约复核改为单条语句；
  0010 之前的恢复行占用其目标的所有路径；事件只在释放落库后报告 `recovery_mark_kept`；并发测试校验败方回滚。
- 另：批量重复 record id 拒绝；freeze SQL 清空记录的写入；ADR 人工查询带新列；登记文案改为"意图已登记"；测试按确切路径与
  blob 匹配、同分类用例写同一路径。
- 文档：ADR 0012 §3（R5-1…R5-9，R5-10 的修正并入其中；残留限制、人工步骤）、plan/04 §4.2 与错误表、plan/05 迁移表、plan/08、plan/11、plan/15、
  acceptance 04。

### 验证与验收（HEAD `2f36cc9`）

- `cargo fmt --all -- --check`：通过
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过
- `cargo test --workspace --locked --no-fail-fast`：1457 passed，0 failed（exit 0）
- `cargo test -p rss-ai-news-storage --locked --no-fail-fast -- --ignored --test-threads=1`（testcontainers，真实 PG 16）：
  98 passed，0 failed（exit 0）
- 变异核对：R5-1 用例在修复前失败；R5-2…R5-10 各自的用例在去掉对应机制时失败（含两方言并发用例；均已还原）
- 验收 lanes（每条都带 `CARGO_PROFILE_RELEASE_STRIP=none`，完整日志留存）：static / workspace / sqlite / release 一次运行通过（exit 0）；
  postgres（一次性 PG 16 容器）通过（exit 0）；docker 首次在 scheduler 镜像构建时 `apt-get` 连不上 `deb.debian.org`（网络超时，
  本分支未改 `docker/`）失败，单独重跑通过（exit 0）
- 手工：真实 GitHub 请求未执行；release.yml 未在真实 tag 上执行

### 独立复审

- 第一轮（`cb5f562..eeaa719`）：**BLOCKER**（3 BLOCKER、5 SHOULD_FIX、2 NICE、1 NEEDS_VERIFICATION），已修 3 BLOCKER 与其中 4 项。
- 第二轮（`cb5f562..4e4fb02`）：**BLOCKER**（4 BLOCKER、6 SHOULD_FIX、1 NICE），已修 4 BLOCKER 与其中 4 项 SHOULD_FIX、1 NICE。
- 第三轮（`cb5f562..5c1ab54`）：**BLOCKER**（4 BLOCKER、6 SHOULD_FIX、1 NEEDS_VERIFICATION）。按 Develata 决定修了其中两个实现缺陷
  （429 后保留了新 blob 而非原 blob；未发出也按已发出处理）、逐行租约复核、0010 之前行的占用漏洞、事件标志、并发测试与 ADR 步骤；
  "复核之后、请求到达之前被接手"的窗口无法用 lease 关闭（需目的地围栏令牌），已在 ADR 写明；其余 SHOULD_FIX 记入 ADR 0012。
  修复后未再做独立复审。

### 风险与后续事项（未修，均已写入 ADR 0012 或此处）

- R5-9 复核之后、请求到达 GitHub 之前被接手的窗口（需目的地围栏令牌，GitHub 不提供）。
- 崩溃发生在本阶段最后一次预算时，lease 过期后 sweep 仍转 `failed`（需为耗尽行提供只读核对入口，另行设计）。
- R5-4 暂停的记录需要运维处理（恢复原路径配置，或按 ADR 守卫语句核实后置 `failed`）；暂停期间持有文章归属。
- 回执串无法区分分支与路径的边界（`release` + `2026/x.md` 与 `release/2026` + `x.md`），R5-5 可能误判占用。
- 非 GitHub 目标的默认 trait 行为：`find_published` 的 `Ok(None)` 被当作缺失、默认 `publish_many` 丢逐项回执。
- 已收到的 429 响应体中断时被合成为 503；目标漂移守卫逐字节比较身份（只改 owner / repo 大小写会让记录按漂移失败）；
  公开的 `with_client` 可带入会重发的 Octocrab；含 `.` 段的路径在占用比较中不同键（GitHub 行为未核实）；0010 的 down 未钉哈希。
- 0010 之前的恢复行在恢复结束前挡住其它分类对同一目标的写入（保守规则）。
- 私库权限丢失时 Contents 404 被当作缺失；PG 提交结果未知时回执已落库却报 Failed；R5-1 回执未存 commit sha；
  终态推进收到重复文章 ID 时两方言行为不同（基线已有）。

### 给下一位 Agent 的备注

- 入口：ADR 0012 §3 中 R5-1…R5-9 段落（R5-10 并入 R5-5 / R5-6 / R5-9 段）；`crates/runtime/src/flows/publish/remote.rs`（`check_earlier_write`、
  `destination_changed`、`gate_remote_write`、`mark_after`、`LeaseGuard`）；`crates/storage/src/repo/publish_record_impl.rs`
  （`record_remote_write`）；`crates/publish/src/github.rs`（`publish_with` / `publish_many_with` 中的 guard 位置）。
- 写前闸顺序（单条与批量相同）：恢复比对 → R5-4 → [R5-5 + R5-3 同一事务] → R5-9 复核 → 发送；批量中闸口在逐条处理之后。

## 2026-12-04 追加：R6–R24 —— v0.11.0 发布门槛（第 1–20 轮独立评审）与修复

- 作者 / Agent：Claude Code（协调者；实现者 A 负责代码与 ADR，实现者 B 负责运维手册与证明）+ Codex（每轮一份代码审查与一份发布
  dry run；只有第 20 轮的记录写明模型与 effort：`gpt-6.2-astra`，max）
- 分支：`fix/v0.11-blockers`（基于 `origin/main` `7da74bb`，即 PR #12 合并后）；运维手册在 `fix/v0.11-ops-and-pipeline` 上写，
  合并回来（ops → blockers 的合并提交：`2dbb476`、`17e09e2`、`8415f09`、`8d09ff0`、`1486763`、`e39db3c`）
- 相关 commit：`7da74bb..HEAD`；实现者 A 的提交以 `[Rk-n]` 标注，实现者 B 的以 `[DR-Rk-n]` 标注；协调者的记录提交不带标注
  （例如 `bf8d070`、`aa0a576`）。发版准备：`a14101f`（`chore(release): prepare v0.11.0`）
- 相关 tag / release：`v0.11.0` 已准备（`docs/reports/releases/v0.11.0.md`），未打 tag、未推送
- 状态：第 20 轮两份评审都是 PASS（固定提交 `e88a152`）；Develata 于 2026-12-04 签认 ADR 0012 §3 的全部残留（D3）

规格与评审报告在仓库之外的评审目录（`RSS-AI-News.worktrees/reviews/`：`r6-design.md`、`r7-spec.md`…`r24-spec.md`、
`r12-triage.md`、`r13-triage.md`、`2026-*-review.md`、`2026-*-v0.11.0-dryrunN.md`、`d3-signoff-2026-12-04.md`）。下面的 SHA、结论与
数字都取自这些文件或 `git log`。

### 工作摘要

R5 之后（PR #12，`7da74bb`），v0.11.0 的发布门槛是"每轮一份独立代码审查 + 一份发布 dry run，都不判 BLOCKER"。实现轮次 Rk 回应第
k−5 轮评审的发现（R6 回应第 1 轮，R24 回应第 19 轮）。从 R8 起（D3），评审只拿"本版本引入或承诺修复而未修复"的问题阻断，既有问题
写进 ADR 0012 §3 的残留清单，由 Develata 签认。第 1–19 轮每轮至少一份 BLOCKER；第 20 轮（`e88a152`）两份都是 PASS。

主线：
- R6–R11：发布记录的候选集合与迁移 0011、v0.10.4 遗留行的隔离与 `publish-audit`、本地报告先提交后改名、`publish-maintenance`、
  升级 / 回滚清单与回滚脚本。
- R12–R19：本地报告替换的权限与 ACL（Linux 上经临时文件的一个描述符完成）、支持的威胁模型（L2 / M1 / P1）、NFS 不受支持、
  二进制核对临时文件的 blob id。
- R20–R24：运维不再手打安全查询里的值（T1）、报告路径禁止控制字符（T2）、只按记录 id 的 CLI 入口（W1）、`database-identity`
  （X1）、宿主路径操作进服务容器（X2）、数据库部署条件 6（DB1）。

### 轮次对照

| 评审轮 | 固定提交 | 代码审查 | dry run | 回应的实现轮 |
|---:|---|---|---|---|
| 1 | `7da74bb`（代码审查为 R5-10 `2f36cc9`） | BLOCKER | BLOCKER | R6 |
| 2 | `2dbb476` | BLOCKER（"未达到发布门槛"） | BLOCKER | R7 |
| 3 | `80b53ef` | BLOCKER（10 项） | BLOCKER（5 项） | R8 |
| 4 | `ba2850a` | BLOCKER | BLOCKER | R9 |
| 5 | `e32581d` | BLOCKER | BLOCKER | R10 |
| 6 | `fadc52f` | BLOCKER | BLOCKER | R11 |
| 7 | `845b331` | BLOCKER | BLOCKER | R12 |
| 8 | `489cf90` | BLOCKER（3 项） | BLOCKER（4 项） | R13 |
| 9 | `9e5ccbc` | BLOCKER（5 项） | BLOCKER（1 项） | R14 |
| 10 | `b94d676` | BLOCKER（4 项） | BLOCKER（5 项） | R15 |
| 11 | `8666289` | BLOCKER | BLOCKER | R16 |
| 12 | `b6b554b` | BLOCKER | BLOCKER | R17 |
| 13 | `f821e64` | **PASS** | BLOCKER（3 项） | R18 |
| 14 | `562bb09` | BLOCKER（2 项） | BLOCKER（3 项） | R19 |
| 15 | `1dcae76` | BLOCKER（1 项） | BLOCKER（2 项） | R20 |
| 16 | `11b706a` | BLOCKER（3 项） | BLOCKER（4 项） | R21 |
| 17 | `dddfd1f` | BLOCKER（4 项） | BLOCKER（5 项） | R22 |
| 18 | `be64f3a` | BLOCKER（3 项） | BLOCKER（4 项） | R23 |
| 19 | `9c379aa` | **PASS** | BLOCKER（1 项） | R24 |
| 20 | `e88a152` | **PASS** | **PASS** | —（发版） |

模型与 effort：第 8–13 轮的规格规定"Codex，max"；第 20 轮记作 Codex `gpt-6.2-astra`、max（`d3-signoff-2026-12-04.md`）；其余各轮的
报告与规格都没有写，不推测。第 11 轮的代码审查第一次运行被模型服务的分类器拒绝，改写提示后重跑（`r16-spec.md`）。

### 关键变更与决定（按轮次分段）

决定都是 Develata 的，日期为规格所记。编号沿用各轮规格（R7 规格里的 L1–L4 是任务名，不是决定；决定 L1–L2 在 R15）。

**R6–R8（2026-11-24 至 11-25）**
- R6（`f6ba412`..`6f5f3cd`）：候选集合 C（`unverified_write_blob_shas`，至多 8 个）与迁移 0011；发送授权一个事务完成；超时只在
  `guard.sent` 时核对；B1 settle 先于选稿；B2 跨分类拒绝同一 `local_path`（`local_path_conflict`）。决定（2026-11-24）：改为持久候选
  集合、新增 0011、缺失就释放文章；A6"全部同意"（B2 终态拒绝与三个新 kind）。
- R7（`af7956c`..`80b53ef`）：迁移 0011 就地修订，隔离 v0.10.4 所有可能进入过远端阶段而无回执的行（旧行）；旧行从不自动判定，报
  `operator_required`；新命令 `publish-audit`；failed-unknown 在 freeze 复查与发送前归属检查里都算持有者。决定（2026-11-25）：v0.10.4
  遗留行改为"隔离 + 运维确认"。
- R8（`ed217bf`..`ba2850a`；B 到 `fa59938`）：未决写入对同一分类也占用目的地；settle 读至多 10 个历史提交；`publish-audit --found --target --commit`；
  授权时 SQLite `synchronous = FULL`；本地写入顺序"预留 → 临时文件 → 事务 → 改名"；`migrate check` 先校验历史；backfill flag 校验；
  回滚清单（恢复前导出、新空库、恢复后标记已发布）。决定（2026-11-25）：D1 缺失只由运维判定，settle 只认找到；D2 本地顺序"临时文件 →
  一个事务 → 改名"；D3 评审只拿本版本引入或承诺修复而未修复的问题阻断，既有问题进 ADR 残留、由 Develata 签认；D4 签认 P1、P5 的
  `--target` / `--commit`、P4 只读、O3；D5 回滚的两项保守扩展；D6 签认 D2 的实现差异（下一次运行由 maintenance 把临时文件改名就位，
  不从快照重渲染）。

**R9–R11（2026-11-25 至 11-26）**
- R9（`649490c`..`c03df6a`；B 到 `e32581d`）：`--absent` / `--found` 按行版本捕获；拒绝不规范的 `--path`；一次 Trees 核对（mode 与
  blob 属于 C）；提交前 fsync 目录；`publish` / `publish-all` 开头跑待改名 maintenance；superseded 按提交顺序；一次至多 500 条；
  提交前保持 0600；回滚标记脚本用 v0.10.4 的 active render 键。迁移 0001–0011 自此固定为与 `ba2850a` 逐字节相同。决定
  （2026-11-25）：E1 回滚范围（B10 列为残留）、E2 `--found --commit <H>`、E3 D1 的措辞、E4 第 5 轮为收尾审查。
- R10（`506a6f5`..`4aea209`；B 到 `fadc52f`）：SQLite 毫秒并列的提交时刻改为串行；P 处的 FIFO / 特殊文件；新命令
  `publish-maintenance`（仍有待改名记录即 exit 1）；候选状态初始为 `unknown`。决定（2026-11-26）：F1 未发布构建迁移过的数据库不受
  支持、F2 回滚的文件处置移进二进制（`publish-maintenance`，导出失败关闭）、F3 第 6 轮为收尾审查、F4 三项部分修复；之后 G1、G2
  （回滚第 3 步对 `report_missing` 保留手工出口）。
- R11（`be09161`..`c89750a`；B 到 `845b331`）：改名前比较规范化的父目录与暂存目录；Windows 只读句柄不 `sync_all`；最终盘点列出所有
  `local_pending_rename`；`rebuild-report --output` 原子写入、拒绝非普通文件。决定（2026-11-26）：H1 范围、H2 第 7 轮为收尾审查。
  同日 #15（`reasoning_effort`）经 `5b207c8` 合入 main 并进入本分支。

**R12–R15（2026-11-26 至 11-28）**
- R12（`fa4d4ea`..`6a39f50`；B 到 `489cf90`）：Linux 上替换时复制 P 的 POSIX 访问 ACL，失败关闭；`local_stored_at` 为 NULL 的行不算
  到期。决定（2026-11-26）：I1 复制 ACL、I2 不改指链接、I3 范围、I4 第 8 轮为收尾审查（Codex，max）；DR-R12-4：升级起点只支持 v0.10.4。
- R13（`d11dc5d`..`aab4517`；B 到 `9e5ccbc`）：`commit_temp` 的 ACL 顺序（属主、属组都与临时文件相同才复制，否则拒绝；P 没有 ACL 时
  移除继承的 ACL）。决定（2026-11-27）：J1（ACL 只对同 uid / gid 的普通文件复制）、J2（R11-1 的不一致与解析不出的暂存目录在回滚时
  停下，撤回 I2 的扩大）、J3 第 9 轮为收尾审查。
- R14（`50e55db`..`b94d676`；B 到 `c94b3db`）：ACL 步骤在一个描述符上按固定顺序完成（`O_NOFOLLOW` 打开、fstat、先 `fchmod 0600`、`fsetxattr` 最后）。
  没有新决定（K-a..K-e 是 J1 的实现缺陷）。
- R15（`117620c`..`905ecef`；B 到 `8666289`）：拒绝 `nlink ≠ 1` 的临时文件；按临时文件 `flock` 并复核 (dev, ino)；ACL 读两次；所有平台
  拒绝 P 处的末级符号链接；先收紧临时文件。决定（2026-11-27）：L1 修四项、umask 列为残留；L2 第 11 轮为收尾审查，写明支持的威胁模型。

**R16–R19（2026-11-28 至 12-01）**
- R16（`87a5210`..`187c71e`；B 到 `b6b554b`）：临时文件以读写打开、`EACCES` 回退只读（后被 P1 撤回）；确定性的锁测试。决定
  （2026-11-28）：M1（发布期间只有服务帐号写输出树）、M2、M3（支持带服务端锁的 NFS，后被 P1 取代）、M4 第 12 轮为收尾审查。
- R17（`d684319`..`940a5e7`；B 到 `f821e64`）：撤回读写打开，临时文件只读打开；NFS 上以 `EBADF` 失败关闭。决定（2026-11-29）：P1 输出
  树必须在本地文件系统上（取代 M3）、P2 运维的手工改动限于 runbook 指示的、P3 第 12 轮的非阻断项一并修。
- R18（`88c5717`..`126b0e6`；B 到 `562bb09`）：提交前经描述符核对临时文件的 blob id，不符即拒绝。决定（2026-11-30）：S1 从 NFS 移到本地
  只给要求与交接、不给命令；S2 二进制核对 blob id；S3 条件文字加一句（留下不受支持状态的 runbook 步骤按它对本地树的影响来审）。
- R19（`b287492`..`bd28742`；B 到 `1dcae76`）：流式计算 blob id；手册改用交互式 `psql` 会话、S1 清单覆盖整棵树。没有新决定。

**R20–R24（2026-12-01 至 12-04）**
- R20（`5f64d73`..`fefe23b`；B 到 `11b706a`）：路径模板、分类键、输出根拒绝控制字符；ID 键控的占用、同日、G2 查询。决定（2026-12-01）：
  T1 安全查询不用运维手打的值，T2 报告路径不含控制字符。
- R21（`137b096`..`87ac996`；B 到 `7c45af6`，协调者 `dddfd1f`）：`publish --from-record <ID>`、`rebuild-report --publish-id <ID>
  --to-registered-path`，提示只含记录 id。决定（2026-12-02）：W1 分类键、日期与路径从不从显示复制进命令。
- R22（`42de82e`..`0ea6a59`；B 到 `99294d2`）：`--from-record` 的冲突检查移到建日志文件之前；新命令 `database-identity`；手册删去
  Perl 探针与宿主 URL 推导，宿主路径操作改在服务容器里做。决定（2026-12-03）：X1 二进制报告它打开的库，X2 宿主路径操作进服务
  容器、ACL 的查看与修改停下交接，X3 不阻断的发现只做删除或一行修正，其余进残留与发布说明。
- R23（`240fe9b`..`af652d3`；B 到 `383a7c4`）：`database-identity` 拒绝有不止一个名字的 SQLite 文件；ADR §3 加条件 6；手册恢复 URL
  查询串含 `+` 即停与回滚的 `/app/data/rss-ai-news.db` 路径核对。决定（2026-12-03）：DB1 数据库部署条件（条件 6）、DB2 恢复 R22 删掉的
  两条守卫（部分进二进制）、DB3 接受 WAL 旁路文件（措辞为"不新建库文件"；2026-12-04 删去"属服务用户"一句，R24 / AE1）。
- R24（协调者 `5da6e0c`、`e88a152`，没有 `[R24-n]` 提交）：第 19 轮的发现按 X3 只做删除或一行修正（AE1–AE6）；AE9（verify-r20 里
  一次 `SnapshotEmpty` 的测试失败）分析为 SQLite 上 freeze 按文本比较时间，列为残留。没有新决定。
- 评审之后：`bf8d070`（条件 6 指向回滚的挂载要求；freeze 文本比较的残留）、`aa0a576`（D3 签认，第 20 轮未改项列入残留）。

### 验证与验收

各轮规格引用的协调者核验（同一 SHA 上的数字照录；未列出的轮次规格里没有数字）：
- `fadc52f`：`cargo test --workspace --locked --no-fail-fast` 158 个测试二进制，1651 passed / 0 failed / 139 ignored。
- `845b331`：workspace 全量 exit 0；lane 中只在 macOS 上出现已知的 `octocrab build: Other`（2 个）。
- `b94d676`、`1dcae76`：fmt、clippy、rustdoc、PG、docker lane 都 exit 0；macOS workspace 85 个失败，全部 `octocrab build: Other`。
- `11b706a`：同上，workspace 在 3600 s 上限处 exit 124。
- `dddfd1f`：全部 lane exit 0；macOS workspace 1694 passed / 0 failed（冷构建，`octocrab` 失败消失）。
- `be64f3a`：全部 lane exit 0；macOS workspace 1705 passed / 0 failed；storage `--ignored` 135 passed。
- `9c379aa`：除 macOS workspace（1705 passed / 1 failed，`freeze_with_ai_off_passthrough_promotes_persisted_articles_in_same_tx` 一次
  `SnapshotEmpty`，见 AE9 与 ADR 残留"SQLite 上 freeze 按文本比较来源时间与窗口边界"）外全部 exit 0。
- `e88a152`（verify-r21）：迁移差异 0、swallowed-error 0、fmt / clippy / rustdoc 0、workspace 0（1706 passed / 0 failed / 142 ignored）、
  main / PG / docker lane 0、storage PG 0。
- 实现者 A 的测试、变异检查与 Linux 容器运行，以及实现者 B 的手册证明，按轮记在 ADR 0012 的 R6–R23 段落里，这里不重抄。
- 发版准备（`a14101f`）：`cargo test -p rss-ai-news-acceptance --locked repository_` 通过；`sh .github/scripts/release-github.sh notes
  0.11.0 docs/reports/releases/v0.11.0.md` exit 0；发布说明的标记段由脚本核对包含条件 6、`database-identity`、`--from-record`、
  `--to-registered-path`、`reasoning_effort`、NFS 与 §3 的全部 60 条残留；`rss-ai-news --version` 为 `0.11.0`。带
  `--expected-version 0.11.0` 的完整验收尚未在最终 SHA 上运行。

### 风险与后续事项

- **残留**：ADR 0012 §3"残留"一节共 60 条，Develata 已于 2026-12-04 全部签认（D3）；发布说明逐条列出。
- **第 20 轮未改项（发布后补丁）**，取自 `d3-signoff-2026-12-04.md` §二，Develata 决定按已评审的手册发布、发布后单独修：
  1. 上一次回滚留下的 `data-upgraded/` 还在时，第 6 步 `mv data data-upgraded` 把当前库目录移成 `data-upgraded/data/`，手册说
     升级后的库留在 `data-upgraded`，会让人看错那一代（`data-upgraded/data` 已存在时 `mv` 报错、`&&` 停下）。
  2. 宿主上的 `data` 本身是挂载点时，第 6 步第一条 `mv` 报 `EBUSY`（`&&` 跳过第二条，什么都没移动）。
  3. `COMPOSE_STATUS_STDOUT=1` 时 Compose 的进度进 stdout，身份核对打印 `STOP`（误停，不会误放行）。
  4. T:1017–1019 的 `migrate check` 说明：有 sidecar 时旧版 `migrate check` 不一定 exit 0（只是诊断说明，第 5 步的写事务仍把关）。
  5. T:229"显示一行 URL"没说只数 stdout（Compose 进度在 stderr；偏保守，可能多一次交接）。
  6. 测试 `a_hard_linked_database_is_refused_until_it_has_one_name` 读环境里的 `DATABASE_URL`，本地设了该变量时单独跑会失败（CI 跑
     CLI 测试的 job 不设这个变量）。
- **D2 的差异**：ADR 0012 第 819 行"与决定的差异（待 Develata 签认）"仍写着待签认；而 `r8-spec.md` 的 D6 记载 Develata 已于 2026-11-25
  签认这一差异（下一次运行由 maintenance 把临时文件改名就位，不从快照重渲染），`d3-signoff-2026-12-04.md` 没有提到它。需要 Develata
  确认后改 ADR 的这一处措辞，或说明它不在 D6 的范围内。
- **发版准备没有改的版本引用**：按"已评审的手册只改 release lane 检查的版本引用"，`docs/operations/docker-and-scheduler.md:52`（"当前
  `0.10.4`"）、`docs/operations/acceptance-matrix.md` 的四条示例命令（`--expected-version 0.10.4`）与 `docs/operations/ci-and-release.md`
  的 release 表（缺 v0.11.0 一行）保持原样，放进发布后的补丁。

### 给下一位 Agent 的备注

- 入口：ADR 0012 §3（R6–R24 各段、"支持的威胁模型"含条件 6、"残留"）；运维：`docs/operations/troubleshooting.md` 的升级 / 回滚清单、
  `docs/operations/cli-reference.md`（`publish-audit`、`publish-maintenance`、`publish --from-record`、`rebuild-report
  --to-registered-path`、`database-identity`）、`docs/operations/rollback/`；代码：`crates/publish/src/local.rs`（`commit_temp` /
  `prepare_temp_blocking`）、`crates/runtime/src/flows/publish/`（settle、store_local、remote）、`crates/cli/src/commands/
  database_identity.rs`。
- 发布剩下的步骤：协调者在要推送的 SHA 上跑带 `--expected-version 0.11.0` 的完整验证，并核对它与 `e88a152` 相比 `docs/operations`
  只差版本引用、`migrations` 不变、`crates` 只差版本号；推送分支、开 PR；合并与打 tag 前再问 Develata；tag 之后另起提交回填
  `docs/reports/releases/v0.11.0.md` 的发布证据（与 v0.10.4 的 `6c26373` 一样）。
- 发布后的补丁：上面"第 20 轮未改项"六条与三处版本引用；改了运维手册就要重跑 B 的相关证明。
- 迁移 0001–0011 自 R9 起固定为与 `ba2850a` 逐字节相同；之后任何改动都要新迁移。
- 各轮规格的硬规则延续：每次长运行都带硬超时，"hung" 与 "failed" 分开报告；提交只用本地身份、不加署名，只 stage 确切路径。
