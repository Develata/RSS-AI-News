# 04 — 发布段

本章详解主链路第四段：从 `articles.state=ready_for_publish` 到 `articles.state=published`。

```text
ready_for_publish (articles)
  → freeze:  INSERT publish_records (pending → snapshot_frozen) + 拷贝候选到 publish_items
  → render:  Markdown + frontmatter（无持久副作用）
  → store:   写 <local_output_dir>/<path_template 渲染结果>（本地 target）
  → push:    GitHub Git Data API（atomic batch + 422 retry）
  → published_local / published_remote
```

## 1. 边界

本章覆盖：
- 选稿与冻结快照（`PublishRecord` + `PublishItem`）
- Markdown 渲染（含 frontmatter）
- 本地 fs target + GitHub target
- per-category path_template 覆盖（v0.3）
- atomic batch publish（v0.3）+ 422 lost-update retry
- `rebuild-report` 子命令（byte-equal 重渲染）

**不覆盖**：
- 选稿评分逻辑（在 AI 阶段判定 `articles.state=ready_for_publish` 时已决）→ [./03-ai.md](./03-ai.md)
- 发布快照不可变契约 → [../adr/0003-publish-snapshot-immutable.md](../adr/0003-publish-snapshot-immutable.md)

## 2. 选稿与冻结

由 `PublishFlow::freeze()` 在 [`crates/runtime/src/flows/publish/freeze.rs`](../../crates/runtime/src/flows/publish/freeze.rs) 编排。

### 2.1 候选选取

冻结前按分类读取候选。来源时刻取 `COALESCE(feed_entries.published_at, feed_entries.discovered_at)`，
与 `published_since`、`published_until` 比较，两端都包含。SQLite 按 UTC 秒和可变小数位数比较，左端绑定最短小数、右端绑定九位小数，
保留历史时区偏移与纳秒精度。PostgreSQL 按 `TIMESTAMPTZ` 的微秒精度比较。
同一次发布的 settle 用同一来源时刻投影判断未决记录中是否有窗内文章。

AI 开启并使用[正式筛稿](./18-typed-decision.md#9-正式筛稿)时，`run`、`publish-all`、`publish` 在领取 `pending` 报告前检查相同分类、相同来源时间窗的 gate 和 top_k 来源。以下任一情况会返回 `freeze ScreeningPending`（退出 1），保留原记录，不领租约、不消耗发布尝试、不写条目或报告。

- 文章仍是 `persisted` 且无 AI 行，已有对应问题版本和执行身份的判断。包括判断刚完成、正式筛稿尚未提交的间隙。对于在线零补判预算且会实际执行 `block` 的路由，无判断行也等待。
- 文章处于 `ai_pending`，首次筛稿关联的在线 AI 任务仍是 `pending` 或 `running`。

直送来源、单独启用影子任务、历史回填任务和窗外稿不触发此等待。已冻结或已交付的记录不重选。分类独立，其他分类可继续发布。处理预取和 AI 队列后重试相同报告日，跨日可用 `run --publish-date` 或 `publish --date`。重试时窗口随当前时间移动，分数、最大篇数和归属条件仍生效。检查后才进入系统的新稿没有本次收录保证。

AI 路径每篇取最高分的合格结果，同分取最小结果 id；文章按重要性降序、创建时间降序、文章 id 升序。AI-off 路径按文章创建时间降序、文章 id 升序。
两者均以 `max_items_per_report` 为上限。SQLite 按胜出结果 id 读取其摘要与标签，PostgreSQL 用 LATERAL 直接返回胜出行。资格、评分和同分规则由两种方言共用。[AI 胜出规则](../../crates/storage/src/repo/select_publish_ai_winner.sql) · [分类、窗口与归属](../../crates/storage/src/repo/select_publish_ai_window.sql) · [AI-off 选稿](../../crates/storage/src/repo/select_publish_direct.sql)

AI 关闭模式（`ai.enabled=false` + `include_unscored=true`）下还包含 `state='persisted'` 行，
同事务升格到 `ready_for_publish`。

**快照归属（2026-11-21，[ADR 0012](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md)）**：
一篇文章同一时刻至多属于一份**活动快照**——即 `publish_items` 中出现该文章、且所属记录 `state <> 'failed'`，或是
**failed-unknown**（`failed` 且 `last_error_kind = remote_write_unverified`：报告是否已在远端未知，R6 / R7 L4）的记录
（`published_*` 记录的文章已是 `published`，自然不再入选）。两条选稿路径在两种数据库上都排除已被
活动快照持有的文章；记录转普通 `failed`（远端写入已排除，或从未开始）即释放其文章，下一份报告可重新选入；failed-unknown 继续持有，
直到 settle 找到其报告或运维以 `publish-audit` 判定（ADR 0012 §3，R8 D1）。
AI-off 下，未被持有的 `ready_for_publish` 遗留文章（先前快照失败后留下）照常入选、保持原状态冻结，
与待升格的 `persisted` 文章区分处理，不会因此整批回滚。

### 2.2 冻结：PublishRecord + PublishItem

```sql
-- 1. 创建 record
INSERT INTO publish_records (id, category_key, report_date, render_version, state, ...)
VALUES (?, ?, ?, ?, 'pending', ...);

-- 2. 拷贝候选到 publish_items（冷列冻结）
INSERT INTO publish_items (publish_record_id, article_id, frozen_title, frozen_summary,
                            frozen_tags_json, frozen_score, frozen_link, ...)
SELECT ...
FROM articles JOIN article_ai_results ...
WHERE article_id IN (...);

-- 3. 推进 record 状态
UPDATE publish_records SET state='snapshot_frozen' WHERE id=?;
```

实际事务顺序（`freeze_snapshot`，两方言一致）：① 带 owner/state 守卫的 record → `snapshot_frozen`（首条语句即写，
SQLite 由此持有写锁、串行化并发 freeze）；② PG 按 id 顺序 `SELECT … FOR UPDATE` 锁住快照内的文章（并发 freeze 同一文章时后者等待，
随后在 READ COMMITTED 下看见前者已提交的 items；固定顺序避免死锁；PG freeze 事务首条语句显式
`SET TRANSACTION ISOLATION LEVEL READ COMMITTED`，不依赖数据库 / 角色默认隔离级别）；③ 事务内复查归属，被其它活动快照持有 →
回滚，`ArticleOwnershipConflict`；④ AI-off 文章：`persisted` → `ready_for_publish`，已是 `ready_for_publish` 则保持，
其它状态 → 回滚，`ArticleStateConflict`；⑤ 写 publish_items、提交。
冲突时 runtime 立即释放 lease（`release_freeze_conflict`：记录回 `pending`、两个计数都退还、写 `last_error_kind`
= `article_owned_by_active_snapshot` / `article_state_conflict`），不发生任何外部写入；本次 freeze 阶段结果为
`ArticleConflict`（exit 1），下一次运行重新选稿时不再包含该文章。

存量数据（0008 之前已有两份未失败快照持有同一文章）由写前拦截处理：store_local 与 remote（单条 / 批量）在任何外部写入前
查询本快照是否与**胜出**的未失败记录（已 `published_*` 者优先，否则 id 较小者）共享文章；败方不写、释放 lease、退还 claim、
保持阶段态，`ArticleConflict`（`last_error_kind = article_owned_by_active_snapshot`），批量中只剔除败方。见 ADR 0012 §2。

**冻结契约**：`publish_items.frozen_*` 列**只读不改**。即使 article 后续被 backfill 改了 AI 结果，
已冻结的 PublishItem 仍引用旧值。

### 2.3 幂等

报告日期：`--date` 显式给定时按给定值；省略时 `publish` / `publish-all` 取本次运行时刻（每次运行采样一次）在
**有效目标时区**（`--timezone`，否则 `[publish].target_timezone`）下的日历日期，而不是 UTC 日期
（`runtime::flows::publish::default_report_date`）。例：`Asia/Shanghai` 下 2026-11-21 00:30 运行 → `2026-11-21`。
时区须为 IANA 时区库中存在的名称（jiff 查询：有系统 zoneinfo 用系统库，否则用内置库；validate-config、doctor 与运行时同一查询）；
未知时区在任何写入之前报错，绝不回退到 UTC。三处共用一个解析函数 `config::validate::parse_target_timezone`
（R1-P-S14）：按配置原样解析、不 trim（前后空白不是合法 IANA 名），并拒绝 jiff 的特殊 `Etc/Unknown`（任意大小写；
该"未知时区"按 UTC 运算，若接受就会悄悄按 UTC 日期发布）。

唯一约束 `(category_key, report_date, render_version)`。重复 freeze 同一组合返回
`PublishInitOutcome::AlreadyExists`。

`--force`（`publish` / `publish-all`）每次调用都新建一条 `kind='render'` 的 trace 行（tag 含本次 run id，
同一秒内重复 force 也互不复用），状态恒为 `pending`（ADR 0004 的 partial unique 之外），因此产生新的
render_version / 新记录，且**不会**成为 active——新库上首次 force 之后，普通发布仍使用 `default` render 规则。

`publish --from-record <ID>`（2026-12-02 R21-1，W1：分类键与日期从不从显示复制进命令）从发布记录 `<ID>` 取分类与报告日期，
等同 `--category <其键> publish --date <其日期>`（`--force`、`--local-only` 照常）；用哪条记录、是否新建，与那条等价命令相同（不是
定向续跑：不带 `--force` 时是 active render 版本的那一条）。键与加载的配置逐字节比较、不退到唯一的分类；记录不存在、配置里没有该键
（错误里键以转义形式出现，消息让运维停下交接）或日期不是 `YYYY-MM-DD` 时，在 maintenance 与 `--force` 的 trace 之前拒绝（exit 1）；
同时给 `--category` 或 `--date` 在读配置之前拒绝（exit 2）。`publish-all` 没有这个 flag。消息原文见 cli-reference 与 ADR 0012 的 R21。

非 force 时，publish / publish-all 用的 render 与 selection_policy 版本必须是该 kind 当前 **active** 的行（无任何行时登记
`default` 为 active）。若 `default` 行已 `superseded` 且没有 active 行，引导在建任何记录之前报错（`RuntimeError::Config`），
不再按 tag 回读并盖上一个已 superseded 的版本（R1-P-S6；否则按日期 rebuild-report 随后会失败）。

### 按原记录精确续跑

`publish --resume-record <ID>` 读取指定记录的状态、发布目标和快照。适用于普通及 force 记录。原记录的阶段预算、租约和文章归属继续生效。数据库须已完成当前版本的迁移；运行时沿用部署的配置目录和本地输出根。

| 执行前的记录 | 处理与用户回执 |
|---|---|
| `pending` | 还没有冻结选稿，拒绝精确续跑。若要按日期重新选稿，可用现有发布入口。 |
| `snapshot_frozen` | 用创建记录时固定的显示名、标题、有效模板和目标渲染。首次成功渲染生成正文、相对路径和 SHA-256，并与状态推进一起提交。 |
| `rendered` / `stored_local` | 使用已登记产物继续剩余阶段。字节、路径或目标无法核验时给出拒绝原因。相同登记路径已有后创建的记录占用时，精确写入返回占用记录 ID。 |
| 上次远端写入可能已经落地 | 通过现有 audit 的固定提交及路径历史读取普通文件条目。只有原目标、路径和唯一获准发送的 blob 有对应证据才补记回执。仍有歧义时返回失败，提示 `publish-audit`，保留快照归属。 |
| 已发布 | 返回该 ID 的历史回执，包括原路径或 commit 和快照条目数。若本地改名仍挂起，指向 `publish-maintenance`。 |
| 旧记录或终态失败 | 有已完成回执可读，有唯一远端发送证据可核对。继续渲染或写入需要该记录自己的原始输入或产物。缺证据时失败并给出原因。 |

`--resume-record` 与 `--category`、`--timezone`、`--date`、`--local-only`、`--force`、`--from-record` 互斥。成功回执中的 `publish_record_id` 始终是传入的 ID，`stages` 给出起始状态、完成状态和本次动作。已有记录的 JSON 或 Markdown 备份可留作人工核对；程序不会凭同名文件自动修复旧记录。[恢复决策](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md#精确续跑与持久报告产物) · [J-37 用户旅程](../operations/user-journeys.md)

本地安装还要处理两个任务交错。多个任务可以并行渲染、写各自的临时文件。提交后安装最终文件时，普通发布、精确续跑和维护都先重查该临时文件的登记与提交顺序，在同一把锁内完成改名与确认；迟到的旧提交丢弃自己的临时文件。PostgreSQL 对同一登记路径加锁，SQLite 在这段时间占用写锁，慢盘会延长写者等待。路径按数据库登记的拼写比较；同一物理文件的符号链接或大小写别名沿用现有部署限制。[安装实现](../../crates/runtime/src/flows/publish/install.rs)

## 3. Markdown 渲染

`crates/report/src/render.rs` 的 `render_markdown(publish_record_id, category_key, report_date, frozen_items,
&RenderConfig)` 实现：**无持久副作用**的纯函数，只读冻结快照与 `[publish.template]` 四个模板
（`path_template` / `frontmatter_template` / `report_template` / `item_template`），按 `{name}` 占位符替换。
各模板允许的占位符由 `validate-config` 白名单校验（`crates/config/src/validate/checks.rs`），未知占位符 → 配置错误：

| 模板 | 允许的占位符 |
|---|---|
| `path_template` | `{category_key}` `{CATEGORY_KEY}` `{date}` `{YYYY}` `{MM}` `{DD}` `{YYYYMMDD}` |
| `frontmatter_template` | `{title}` `{title_yaml}` `{date}` `{YYYY}` `{MM}` `{DD}` `{YYYYMMDD}` `{excerpt}` `{excerpt_yaml}` |
| `report_template` | `{frontmatter}` `{title}` `{title_md}` `{date}` `{YYYY}` `{MM}` `{DD}` `{YYYYMMDD}` `{category_key}` `{CATEGORY_KEY}` `{category_display_name}` `{category_display_name_md}` `{excerpt}` `{excerpt_yaml}` `{excerpt_block}` `{items}` `{generated_at}` |
| `item_template` | `{item_title}` `{item_title_md}` `{score}` `{score_badge}` `{tags}` `{tags_block}` `{source}` `{source_md}` `{source_code}` `{url}` `{url_md}` `{summary}` `{summary_inline}` `{summary_blockquote}` |

`{date}` 是报告日期 `YYYY-MM-DD`；`{CATEGORY_KEY}` 为分类 key 的大写。`report_template` 必须含 `{items}`；
`item_template` 必须含 `{item_title_md}` 或 `{item_title}`，以及一个摘要占位符。

### 3.1 frontmatter

frontmatter 由 `frontmatter_template` 渲染后填入 `report_template` 的 `{frontmatter}`。默认模板：

```yaml
---
title: {date}
date: {date}
excerpt: {excerpt_yaml}
---
```

`{generated_at}` 只在 `report_template` 中可用（ISO 8601，例如 `2026-06-04T12:34:56.123456000Z`）。
`generated_at` 来自 `publish_records.rendered_at`：render 阶段取**一个**时刻（UTC，截断到整微秒——PostgreSQL
`timestamptz` 与 SQLite 都能原样往返的精度），既渲染进报告、又写入 `rendered_at`。新记录的后续阶段读取保存的正文。旧记录通过普通发布或重建入口重渲染时使用持久化时刻；RebuildReportFlow 的显式时间覆盖仍优先。

### 3.2 正文格式

每个冻结的 PublishItem 用 `item_template` 渲染后按顺序拼入 `{items}`。默认模板：

```markdown
## {item_title_md}{score_badge}

{tags_block}- **Source:** `{source_code}` | [阅读原文]({url_md})

> [摘要]
{summary_blockquote}

---

```

## 4. PublishTarget

`PublishTarget` trait 在 [`crates/publish/src/target.rs`](../../crates/publish/src/target.rs) 定义。
两个生产实现：

| 实现 | 用途 | 代码 |
|---|---|---|
| `LocalFsTarget` | 本地 fs 写文件 | [`crates/publish/src/local.rs`](../../crates/publish/src/local.rs) |
| `GithubTarget` | GitHub Git Data API | [`crates/publish/src/github.rs`](../../crates/publish/src/github.rs) |

CLI `publish` 子命令同时调用两者（本地必发，GitHub 可选）。

### 4.1 LocalFsTarget

路径模板由配置决定（相对 `[publish].local_output_dir`；GitHub target 另加 `github_path_prefix`）：

```toml
# app.toml
[publish.template]
path_template = "{CATEGORY_KEY}/{YYYY}/{YYYYMMDD}.md"  # 全局默认，必须含 {category_key} 或 {CATEGORY_KEY}
```

v0.3 引入**分类级覆盖**：

```toml
# categories/ai.toml
[category.publish_override]
path_template = "zh-news/{category_key}/{YYYY}/{YYYYMMDD}.md"  # 覆盖全局；可省略分类占位符
```

`EffectiveConfig.path_template` 合并：category override > global fallback。
详见 [./06-config.md](./06-config.md) + [../adr/0008-per-category-path-template.md](../adr/0008-per-category-path-template.md)。

支持的占位符：`{category_key}` / `{CATEGORY_KEY}` / `{date}` / `{YYYY}` / `{MM}` / `{DD}` / `{YYYYMMDD}`；
必须含日期占位符（`{date}`、`{YYYYMMDD}`，或 `{YYYY}` + `{MM}` + `{DD}`），不得含 `..` / `\` / 绝对路径，也不得含控制字符
（2026-12-01 R20-1，T2：Unicode Cc，含 tab、换行、回车；诊断 `must not contain control characters (tab, newline, carriage return, ...): found <字符>`）。同一规则也用于分类 key（代入
`{category_key}`）与 `publish.local_output_dir`，登记的报告路径于是不含控制字符；可打印的非 ASCII 允许。

写入语义（2026-11-21）：先在目标目录内写隐藏临时文件并 fsync，再 `rename` 覆盖目标（Unix 上随后 fsync 目录），
中断不会留下截断或半份报告。临时文件名（2026-11-22，R1-P-S8）与报告文件名无关、长度固定且短
（`.rss-ai-news.<pid>.<纳秒>.<计数>.tmp`，十六进制），接近 255 字节上限的报告名也能发布；`create_new` 遇到已存在的同名文件
视为他人所有，不写、不删，换名重试（最多 8 次，仍冲突则 `LocalIoError`）；只有本次调用创建成功的临时文件才会在写入失败时被删除。
权限（R1-P-S9，2026-11-22 R3F-S9 修订）：Unix 上**每个**临时文件（替换与首次创建）都以 0600 创建，写入期间其他用户
无法打开它（先打开的描述符在之后 chmod 后仍可读，所以必须从创建起就收紧）；写完、rename 前再设最终权限：替换时为原文件的权限
（替换后权限不变），新报告为该目录下普通创建会得到的权限（0666 去掉 umask，或目录默认 ACL 决定的权限）——std 无法读取 umask、
调用 `umask(2)` 又会与其它线程竞争，因此用一个空的探测文件（同样的隐藏临时名，`create_new`）读出该权限后立即删除，探测文件
从不含报告内容。store_local 的分步写入（下文 B2 / R8 D2）同样以 0600 创建临时文件，但**直到记录提交之后、改名之前**才设最终权限
（R9 Q9）；其临时文件名另带报告内容的 git blob id（`.rss-ai-news.<blob>.<pid>.<纳秒>.<计数>.tmp`，R9 Q5），临时文件不见时据此判断
目标路径上是否就是提交的内容；写入后 fsync 临时文件、其目录与为它新建的每一级目录，任何失败都返回错误、不提交（R9 Q5）。
**Linux 上替换时的访问 ACL**（2026-11-27 R13-1，J1；ADR 0012 §3）：设最终权限之前、临时文件仍为 0600 时处理。P（R15-4 起不会是链接）有
`system.posix_acl_access` 时，只在 P 的属主与属组都与临时文件 T（描述符的 `fstat`）相同时把它装到 T 上；否则拒绝、不改名，P 保持
原样并保留 ACL：`local IO failure: cannot keep the access ACL of <P>: <owner <P 的 uid> ≠ <T 的 uid> | group <P 的 gid> ≠ <T 的 gid>，
以 ", " 连接>; <P> keeps its ACL and is left as it is`。P 没有 ACL（`ENODATA`，也可能是对调用者
不可见）时移除临时文件从目录默认 ACL 继承的访问 ACL，P 的权限位即全部权限；不支持 ACL（`ENOTSUP`）时不处理。其它失败（读 / 装 /
移除 ACL、读属主）报错并写明 P 与 errno，`ERANGE` 重试用尽时报最后一次的 `ERANGE`。拒绝与失败都在最终权限之前，分步发布保留临时
文件与标记（T 此时的样子按最后完成的一步，见 ADR 0012 §3 R16 的表）；新报告（没有 P）不变。只有权限位的 P 替换后属主与属组是写入者的（ADR 0012 残留）。
**R14-1 的顺序**（第 9 轮 K-a … K-e，ADR 0012 §3）：Linux 上这一步经临时文件 T 的一个描述符完成。T 先按 `lstat` 与描述符上的
`fstat` 核对为普通文件（`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` 打开），否则拒绝：`the temp file <T> is <a symbolic link | a FIFO | …>,
not a regular file; nothing was renamed`；然后先 `fchmod(0600)`；P 有 ACL 时 `fsetxattr` 是最后一次权限修改
（之后不 chmod，P 的特殊权限位不带过来）；P 没有 ACL 而是链接时不移除继承的 ACL、设链接目标的权限（同 489cf90）；是普通文件时
`fremovexattr` 再 `fchmod`；`ENOTSUP` 时只 `fchmod`。T 在各步之后的样子按最后完成的一步（ADR 0012 §3 R16 的表：收紧之后、最终权限
之前的拒绝为 0600，最终 chmod 失败时权限未确认，`fsetxattr` 失败后再次收紧，最终权限装上之后改名失败则带最终权限）；收紧之前的
拒绝或失败 T 保持原样。其它 Unix 仍按路径 chmod。
**R16 / R17**（第 11、12 轮）：R16 曾以 `O_RDWR` 打开 T（为了 NFS 上的排他锁），R17 按 P1 撤回：Linux 上 T 以 `O_RDONLY`
（`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`）打开，没有回退，加锁之前从不修改 T 的权限。**输出树必须在本地文件系统上**（P1，取代
M3）：所有 NFS 配置与其它网络或 FUSE 文件系统都不受支持。带服务端锁的 NFS（默认；在 NFSv4.2 `local_lock=none` 上测过）上加锁得
`EBADF`，发布停在 `cannot lock the temp file <T>: Bad file descriptor (os error 9); nothing was renamed`、保留标记，这是有意的失败
关闭；`local_lock=flock|all` 上锁只在客户端本地、可能成功，同样不受支持（`ENOLCK`、`EOPNOTSUPP` 也停下）。链接数为 0（R17-2）报
`the temp file <T> was removed after it was opened (it has no other name); nothing was renamed`。
**R18**（第 13 轮，S2）：加锁与 (dev, ino) 复核之后、第一次改权限之前，T 的内容（经同一个描述符读出；Linux 以外按路径）必须是名字
里 blob id 所记的报告，否则 `the temp file <T> does not hold the report its name records (blob <名字里的 id>, found <内容的 id>); nothing was renamed`，什么都不改；名字里没有 blob id 时同样拒绝（`the temp file <T> has no blob id in its name, so what it holds cannot be checked; nothing was renamed`，失败关闭：这一版只写
带 blob id 的临时文件名），读 T 失败为 `cannot read the temp file <T> to check what it holds: <errno>; nothing was renamed`（打开之后的读取错误，例如 `EIO`）。
R19-1：T 以流的方式核对（长度取自加锁描述符的 `fstat`，其它平台取打开的那个句柄的元数据；先散列 `blob <长度>\0`，再按 64 KiB 的块），
不把整个 T 读进内存，没有大小上限；读到的字节数与长度不符时拒绝：`the temp file <T> changed size while it was checked (<len> bytes by its metadata, <read> read); nothing was renamed`。三处调用（分步提交、不分步发布、`rebuild-report --output`）都经
`commit_temp`。
**R15**（第 10 轮，L1 / L2；ADR 0012 §3，含"支持的威胁模型"）：发布在所有平台上拒绝替换 P 处的末级符号链接——暂存时（不提交，
记录以 `invalid_path` 失败）与提交时（P 之后才变成链接，保留标记）都是 `the report path <P> is a symbolic link; replace or remove it
by hand`，上面"链接 P 不移除继承的 ACL"一项不再适用；Linux 上 T 的描述符在 `fstat` 之后要求 `st_nlink == 1`（否则 `the temp file <T>
has <n> links, not 1 (…); nothing was renamed`），再取 `flock(LOCK_EX)` 并持有到改名之后，取得锁后 T 的路径必须仍指向同一 inode，
否则什么都不动、按临时文件已不在处理（P 是提交的内容即 `AlreadyInPlace`）；T 收紧之后才看 P、做默认权限探测；P 的 ACL 读两次，
不一致即拒绝（`the access ACL of <P> changed while it was read; nothing was renamed`）；`fsetxattr` 失败后尽力再收紧 T 并在消息里
说明。去掉属主读位的 umask 与管理员的并发修改在支持模型之外（残留）。
**Windows 限制**：临时文件继承目录 ACL，`set_permissions` 只能复制只读位，被替换文件的显式 DACL 不会保留，
写入期间临时文件的可读范围也由目录 ACL 决定；需要时应收紧输出目录本身的 ACL。

**已接受风险：输出根内的并发恶意写者（R1-P-B4，2026-11-22 决定暂缓）**。路径检查返回的是路径字符串，创建临时文件与
`rename` 时操作系统会重新解析各级父目录；若另一个进程能在检查之后、写入之前把已检查的目录换成指向根外的符号链接，
写入可能落到根外（检查—使用竞态，TOCTOU）。现有防护只覆盖静态存在的越界链接。接受理由：`local_output_dir` 由本服务独占
（容器卷 / 服务用户目录），威胁模型里没有在其中并发写入的不可信进程。运维要求：不要把输出目录与不可信写者共享。
后续可选实现：持有已验证目录的句柄，以相对句柄的 `openat` / `renameat` 逐级完成解析、创建与替换（需引入平台相关依赖，
另行评估）。路径逐级在输出根（canonical）之下解析：既有符号链接仅在其 canonical 目标仍位于
输出根内时才跟随；越界的父目录链接 → `PublishError::InvalidPath`，根外不创建任何目录或文件。报告路径本身（末级）是符号链接时，
不论是否越界，一律 `InvalidPath`（R15-4，暂存与提交时都检查）。

### 4.1.1 跨分类碰撞检测

`validate-config` 校验：所有分类的 effective path_template 渲染后**不**应碰撞。
碰撞示例：两个分类的 override 都写 `docs/news/{date}.md`（缺 category 占位符），产物互相覆盖。

碰撞 → `Diagnostic`，`validate-config` exit 78。

validate 只用一个样例日期（`2026-01-03`，ADR 0008）渲染，无法发现只在部分日期碰撞的组合
（如 `{YYYY}/{MM}/{DD}.md` 与 `{YYYY}/{DD}/{MM}.md` 在月 = 日时同路径）。因此 `publish-all`（含 `run` 的发布段）
在 preflight 里、即独立 `publish-all` **打开存储之前**（打开存储会跑迁移并轮换 active config 行，R1-P-S7），
也就在任何写入（迁移、config 轮换、rule_version 登记、init、落盘）之前，确定一次报告日期（同一值传给后续执行），
用发布渲染器按**本次报告日期**渲染全部所选分类的真实路径，
归一化（`\` → `/`、去掉空段与 `.` 段）后查重；有碰撞 → `RuntimeError::Config`（列出路径与分类），exit 1。
实现：[`crates/runtime/src/flows/publish/paths.rs`](../../crates/runtime/src/flows/publish/paths.rs)。

碰撞规则（2026-11-22，R1-P-B5；validate 与 publish-all 共用 `config::validate::report_path_collisions`）：
按段比较，且**忽略大小写与 Unicode 规范化差异**——`News/{date}.md` 与 `news/{date}.md` 在 macOS / Windows 默认的
大小写不敏感卷上是同一文件；比较键（2026-11-22，R3F-B3，`path_segment_key`）为 NFD → `to_lowercase().to_uppercase().to_lowercase()`
（近似 Unicode 完整大小写折叠：`ſ` → `s`、`ß` → `ss`，单纯小写会漏掉；开头的小写让大写 `ẞ` 先变 `ß` 再折成 `ss`，R4-6）→ 再 NFD，
即近似 Unicode §3.13 的 canonical caseless match，因此 `ſ` 与 `s`、`ß` / `ẞ` 与 `SS`、组合与分解的 `é` 也算同名
（APFS 实测 `04-publiſh.md` 与 `04-publish.md`、`Straße`、`Straẞe`、`STRASSE` 三种拼写都指向同一文件）。这是近似，
不是某一文件系统（APFS / HFS+ / NTFS 各有自己的折叠表）的精确规则，偏向多报碰撞；一个路径是另一个路径的**整段前缀**（`news/2026-01-03` 与 `news/2026-01-03/ml.md`）也算碰撞，
一个分类要写文件的位置另一个分类需要目录。Git tree 路径本身区分大小写，但每份报告都先落本地，因此统一用更严格的规则。
根内目录符号链接造成的别名不在此检查之列。

**跨日期的本地路径冲突（B2，2026-11-24；R8 D2，2026-11-25；ADR 0012 §3）**：上面两处检查都只按一个日期渲染，`{MM}/{DD}` 与
`{DD}/{MM}` 这样的模板仍会在**不同日期**把两个分类写到同一文件（`01/02.md` 既是 ai 的 1 月 2 日，也是 math 的 2 月 1 日）。
store_local 的顺序是**临时文件 → 一个事务 → 改名**：报告先写入目标目录内的临时文件（目标不动）；一个事务内查询另一个分类、
`local_path` 相同（任何状态，按存储的拼写：`local_output_dir` 与相对路径的拼接）的记录，没有则推进记录（本地发布连同文章晋升）并
写入 `local_path` 与待改名的临时文件（`local_pending_rename`；SQLite 写先行，PostgreSQL 先取该路径的 advisory lock 并要求同步提交）；
提交之后才把临时文件改名就位、清标记。提交之前崩溃：目标路径上没有本次的报告，文章未发布，不会两个日期各有一份（不再需要写前预约）。
`local_stored_at` 在提交事务内、同一把锁之下取时并赋值：max(提交时刻, 同一路径其它记录最晚的 `local_stored_at` + 1 ms)（R9 Q7；
SQLite 按 `julianday` 的整毫秒量化计算并只存整毫秒，R10-1），因此同一路径
的提交顺序就是 `local_stored_at` 的顺序。提交之后改名或目录 fsync 失败或崩溃：保留待改名标记；之后每次运行的 maintenance（每个阶段
入口，以及 `publish` / `publish-all` 在 init 与终态短路之前，R9 Q6）在提交一个发布 lease 之后把临时文件改名就位；若已有更晚提交的记录
登记了同一路径则丢弃临时文件；临时文件已不在时，目标文件的 git blob id 等于临时文件名里的 id 才清标记，否则保留标记并报告
`publish_local_file_missing`（`rebuild-report --publish-id <id> --to-registered-path` 重建，R9 Q5；R21-2 之前为 `--output <P>`）；P 不是普通文件（FIFO、设备、socket）同样
保留标记、报告 `publish_local_file_missing`，以非阻塞方式打开、从不等待（R10-2）；查看临时文件的错误除"不存在"外都保留标记（R10-2）。
`rss-ai-news publish-maintenance` 只运行这套 maintenance，之后仍有待改名记录（不论多久之前提交，不加其它过滤，R11-4）即 exit 1
并逐条列出（R10-3）。改名与临时文件已不在的核对之前，`local_path` 现在解析到的目录必须就是暂存时的目录（规范形式比较），否则保留
标记、列为 `failed`（R11-1：途中的链接被改指向）。`rebuild-report --output <P>` 与 `--to-registered-path`（写登记的 P）原子写入，P 不是
普通文件即拒绝、从不打开（R11-5）。每次至多 500 条、单条失败不中断，其余以
`publish_local_rename_pending` 事件计数（R9 Q8）。存在持有者 → 丢弃临时
文件、不改名，记录以 `local_path_conflict` 终态 `failed`，`last_error` 写明路径、两个分类与持有记录的 id，并建议在路径模板中加入
`{category_key}`。同一分类覆盖自己的文件，不在此列。

### 4.2 GithubTarget

走 GitHub Git Data API（Tree / Blob / Commit / Ref）：

```text
1. GET refs/heads/main → base SHA
2. GET commits/<base> → base tree SHA
3. POST blobs（每个新文件）→ blob SHA
4. POST trees（with base_tree=<base tree SHA> + 新 blobs）→ new tree SHA
5. POST commits（with tree=<new tree>, parents=[<base>]）→ new commit SHA
6. PATCH refs/heads/main → new commit SHA
```

这是一次提交多个文件的 atomic 操作。优于"循环 PUT contents API"。

ref 路由（`GET git/ref/heads/{branch}`、`PATCH git/refs/heads/{branch}`）中的分支名与 Contents API 路径同规则编码：按 `/` 分段、
每段一次 RFC 3986 百分号编码，保留层级 `/`（`release#daily/50%` → `release%23daily/50%25`；`release/2026` 不变）。
未编码时 `#` 之后会被 URI 解析截掉，批量发布会读写另一个分支（R1-P-B3）。回执里的 `remote_target` 仍用逻辑分支名。

单报告（`publish` 单分类，或 `publish_many` 只有一份报告时）走 Contents API：
`GET /repos/{owner}/{repo}/contents/{path}?ref={branch}` 取既有 sha，再 `PUT /repos/{owner}/{repo}/contents/{path}`
（更新时带 sha）。`{path}` 按 `/` 分段、每段以 UTF-8 做一次 RFC 3986 百分号编码（仅 unreserved
`A-Z a-z 0-9 - . _ ~` 保留字面），分隔符 `/` 保留；`ref` 作为编码后的查询参数（`release/2026` → `release%2F2026`）。
记录与产物里的路径（`remote_target`、Git tree JSON 的 `path`、输出文件名）仍是逻辑路径，不编码。
来由（2026-11-21 事故；R1-P-S17 把观测与推断分开写）：
- **生产事实**：当天唯一非空的报告位于中文分类目录下，本地写出成功；其 publish record 经多次尝试后 `failed`，
  `last_error` 为 "github api error: status 400"，`remote_published_at` / `commit_sha` 为空。
  当时的 `publish_failed` 事件既没记失败的操作（GET 还是 PUT），也没记 GitHub request id；生产请求行和返回 400 的网络节点
  均未留证。
- **对照试验**（另行、只读、针对仓库内一份已存在的中文路径报告）：请求目标含字面 UTF-8 时返回 400，同一路径百分号编码后
  返回 200 并带 GitHub request id。400 是经过中间层看到的。
- **结论**：路径未编码是有证据支持的原因判断，而非对生产请求的完整重建；修复按此在请求边界编码，并补上失败时的操作与
  request id 记录，以便下次能直接定位。

单报告幂等（2026-11-22，R1-P-S2）：`GET contents` 取到的既有 blob sha 等于本地内容的 git blob sha 时，先 `GET ref` 取 HEAD
commit、按该 commit 复核同一路径；一致 → 以 HEAD commit 记回执，不发 PUT。批量发布中途中断（第一条回执已落库）后重跑只剩
一条报告、走单报告路径时，因此不再重复提交、也不需要写权限。复核不一致（HEAD 已移动）时照常 PUT，且 PUT 携带**复核查询**
看到的结果（2026-11-22，R3F-S2）：该文件现在的 blob sha，或文件已不存在时不带 `sha`（创建），而不是第一次查询的旧 sha——
GitHub 只接受被替换文件当前的 blob sha。

GitHub 调用失败时，`PublishError::GitHubApiError` / `GitHubAuthFailed` 的消息带上失败的操作
（`GET contents` / `PUT contents` / `GET ref` / `GET commit` / `POST tree` / `POST commit` / `PATCH ref`）、
HTTP 状态、GitHub message 的**固定词表摘要**与 `x-github-request-id`（若有），并进入 `last_error` 与
`publish_failed` 事件；不含凭据与报告正文。分类（auth / rate limit / 422 fast-forward）在附加上下文前完成，不受影响。

持久化诊断的保密规则（2026-11-22，R1-P-B6）：GitHub 的 `message`（以及无法解码的错误正文）是服务端自由文本，可能回显请求里的
报告片段、其 Base64 或凭据，因此只在内存中整段扫描已知短语（`rate limit`、`fast forward`、`bad credentials`、`not found`、
`validation failed`、`bad request` 等，大小写不敏感），持久化的只是对应的固定措辞，多个以 `; ` 连接；一个都不认识时写
`unrecognized GitHub message omitted (<N> bytes)`；无法解码的正文前缀 `unreadable error body: `。重试分类依赖的信号
（`not a fast-forward`、`rate limit`）属于该词表，且在任何截断之前从完整文本中提取。`x-github-request-id` 只有整值符合
GitHub 形状（恰好 5 组、每组 1–16 位十六进制、以 `:` 分隔——GitHub 文档示例与实测均为此形，如
`828A:4A44E:40DA1B1:CEE6757:6B01CE59`；2026-11-22 R3F-B6 由此前无依据的"2–8 组"收紧，`12:34` 之类不再保留）且不含 token
时才保留，否则整值丢弃（不再"过滤成合法字符"）。客户端侧的传输错误文本（无服务端内容）最多 512 字节。

结构化请求上下文（2026-11-22，R1-P-S1）：`GitHubAuthFailed` / `GitHubApiError` / `GitHubRateLimit` / `ResponseTooLarge`
都带 `GitHubRequestContext { operation, http_status, request_id }`（`PublishError::github_context()`）：401 与无限流信号的
403 由 `http_status` 区分；403 / 429 限流、超过 16 MiB 的成功响应、缺必需字段（`object.sha` / `tree.sha` / `sha` /
`commit.sha`）的 2xx 也保留操作、实际状态与 request id（缺字段仍按 502 协议错误分类，显示 `(http 201)` 之类的实际状态）。
Contents API 200 但无字符串 `sha`（如目录列表）是协议错误，不当作"文件不存在"。runtime 的 `publish_failed` 事件 payload
增加 `operation` / `http_status` / `request_id` 三个字段。远端阶段的该事件另有 `attempt_refunded`：仅当本次以不计预算的
`release_deferred_retry` 释放**且该释放确实更新了记录**时为 `true`；lease 已被他人取得、释放更新 0 行时为 `false`（R4-7）。

### 4.2.1 Atomic batch publish

v0.3 引入：`publish_many(reports: &[RenderedReport])` 在一次 commit 内推送多个 report。
减少 commit 噪音 + 节省 API 配额。

**重试幂等（2026-11-21，ADR 0012）**：取到 HEAD commit 后、建 tree/commit 之前，按该 commit sha（不是分支名）
对批内每个路径 `GET contents?ref=<head commit>`，与本地按 git 规则（SHA-1 over `blob <len>\0` + 内容）算出的 blob sha 比对。
**全部**路径都存在且 blob 一致 → 视为上一次尝试的 ref 更新已落地（响应丢失），直接以该 HEAD commit 记回执（每份报告一条、按输入顺序），
不再新建 commit；任何一个路径缺失 / 不一致 → 照常建 commit；查询出错 → 本次失败（按原分类重试），绝不当作"已发布"。
单报告走 Contents API，其幂等见 §4.2 上文"单报告幂等"。

**歧义写入的只读核对（2026-11-22，ADR 0012 §3）**：`PATCH ref`（批量）或 `PUT contents`（单报告）发出后遇到传输失败 /
2xx 响应体不可读 / 5xx，或 runtime 的远端 deadline 在本次写入**获授权之后**切断了调用时（R2：授权之前被切断的调用什么也没发出，
按未发出的 `RemoteTimeout` 释放），释放前先 `GET ref` 取 HEAD commit、按该 commit 比对全部 blob；
一致 → 以 HEAD commit 记成功；不一致 → 保留原错误按分类释放。4xx 与限流不核对；已收到 4xx / 429 状态、只是响应体读取中断时
按真实状态分类（R6，诊断 `response body unreadable`），因此 409 / 422 仍是明确拒绝、429 仍是限流，不再被合成为 503。响应体**挂起**
时（R7 S-a）：限流信息先从响应头取出，响应体的读取时限为 min(5 s, 阶段 deadline − 250 ms)，超时即按状态分类（`response body
unreadable (timeout)`），状态因此在阶段 deadline 之前回到 runtime；读不到响应体的 422 从不当作 non-fast-forward。
核对本身出错 / 被限流 / 用完时限 → `RemoteWriteUnverified`（R3F-B2）：保持 `stored_local`、退还本次 claim、不转 `failed`、
文章归属保留；核对遇限流时其期限写入 `next_attempt_at`。
**下一次 claim 先恢复（R4-1，ADR 0012 §3）**：claim 带回 `last_error_kind`；为 `remote_write_unverified` 的记录在任何写请求前
先对自己这一份报告做固定 HEAD 只读比对（批量中逐条单独比对）：已含 → 以 HEAD commit 记回执、不写；确认缺失 → 照常写、照常计预算；
比对再失败 / 被限流 / 超时 → `EarlierWriteUnverified`（同一 `error_kind`）：保态、退还 claim、保留该 kind 与文章归属。
比对之前的可重试失败（准备超时、快照 / 归属读取的可重试存储错误）同样退还并保留该 kind；目标漂移与永久渲染错误照常 `failed`。
**远端已有、回执未落库（R5-1，ADR 0012 §3）**：拿到回执后终态推进返回存储错误（可重试与否）→ 同样 deferred：保态、退还、
写 `remote_write_unverified`，下一次 claim 由恢复比对补回执、不再写；不留 lease 等过期后被 sweep 转 `failed`。
**恢复按记录的写入核对（R5-2，migration 0010 / 0011，ADR 0012 §3）**：记录上保存写入的最终路径 P（`unverified_write_path`，
含 `github_path_prefix`）与候选集合 C（`unverified_write_blob_shas`：获准发往 P、是否落地未定的 git blob id，逗号分隔，至多 8 个）。
恢复比对 `find_remote_blobs(P, C)` 在固定 HEAD 上读 P 处的 blob，属于 C 即以该 commit 记回执，不按当前前缀 / 路径模板 / 报告模板
重新计算，因此其间改配置不会让恢复去新路径判"缺失"再写一份。比对未出结论时 C 不变；不记录 blob 的目标退回按当前渲染比对。
**写前检查与发送授权（R5-4 / R5-5 / R6，ADR 0012 §3）**：任何写请求之前依次 —— 恢复比对 → **目的地改变即暂停**（确认缺失但本次
要写的路径与 P 不同：不写、deferred、保留 P 与 C，事件带两条路径；恢复原前缀 / 模板后定向续跑，或按 ADR 0012 §3 人工处理）→
**他人占用的只读检查**（另一分类的记录已发布于该路径，或另一条记录——同一分类的也算，R8 P1——在该路径上的写入未决：
`stored_local` 或 failed-unknown：不写、退还、`remote_path_conflict`；它只为跳过 GitHub 读取）→ 目标自己的读取 → **发送授权**：`WriteGuard::confirm` 在每个 `PUT` / `PATCH`
之前（422 重建后再问一次）、幂等命中报告回执之前调用，一个存储事务内复核 lease owner 与 `stored_local`、复核占用、把本次 blob
加入 C 并写恢复标记（SQLite 写先行；PostgreSQL `READ COMMITTED` 并按目的地排序取 advisory lock，两个分类并发争同一空路径只放行
一个；R8 P7：SQLite 写池 `synchronous = FULL`，PostgreSQL 该事务 `SET LOCAL synchronous_commit = on`，提交返回即已持久）。
只有授权通过才发送；租约已失 → deferred，占用 → `remote_path_conflict`，C 已满 → `remote_candidates_full`（计预算、
保留 C），存储错误 → 按未发出处理（可重试 deferred、不可重试计预算）。批量中同一路径上的成员只留 id 最小者，其余按占用释放；
授权才发现的占用 / 满集合使本次整批不发送；同一路径上已持有候选的成员优先保留该路径（R7 S-c）。owner / repo / 路径按 ASCII
折叠大小写比较（R5-8）。授权只接受 40 位小写十六进制的 blob id；C 由空变非空时记下授权时刻（R8 D1：当前集合的首次授权，settle
读历史的下界）；目标给不出 blob 的报告在任何发送之前以 `invalid_path` 失败（R7 N5，批量中只该成员失败）。
**释放决定（R6）**：本次未发出 → C0（claim 时的 C）为空则清空、否则保留；单报告本次恰好一次获授权（R7 S-d）、该 `PUT` 被明确
拒绝（4xx，含 409 / 422 / 429）且本次 blob 不在 C0 → 只删掉这个 blob；其余已发出的情形（5xx、传输失败、超时、核对未完成、批量的任何结果）
一律保留。更新后 C 非空时持久化的 kind 总是 `remote_write_unverified`（事件 `error_kind` 为真实错误并带 `recovery_mark_kept`），
因此永久失败与预算耗尽在 C 非空时成为 **failed-unknown**（`failed` + 恢复标记），在选稿中继续持有快照的文章。
**settle（B1；R7 / R8 修订，ADR 0012 §3）**：分类的 freeze 在 claim 与选稿之前处理该分类在范围内的未决写入（failed-unknown，以及
lease 已过期的带标记 `stored_local`，R8 P4）——范围按快照文章的条目时间是否落在本次选稿时间窗内（R7 N4），与报告日期无关。
**settle 只判定"找到"**（R8 D1）：
- 有记录写入（P 与 C）的行，初始化为当前目标身份、不在限流等待中，按 `updated_at` 至多 10 条，在远端 deadline 内只读查找（R9 E3
  的措辞）：P 在 HEAD 是普通文件且 blob 属于 C，或 P 自首次授权（减一天余量）以来的前 10 个提交中**任一**在 P 处显示候选（落地后
  被编辑或删除；历史截断不影响正匹配）→ `published_remote`（回执为找到它的提交）、晋升仍为 `ready_for_publish` 的文章。回执所指的
  提交一律经 Trees 核对：P 的条目 mode 为 `100644` / `100755`、blob ∈ C（R9 Q3：`candidate_at`，与 `publish-audit --found` 同一个；
  Contents 只用于缩小查找，symlink 不算）。没有找到 → failed-unknown 不变、继续持有文章，事件 `operator_required`（由运维以
  `publish-audit` 判定；历史截断时提示 `--found <ID> --commit <SHA>`），`stored_local` 留给其远端阶段或运维（`unsettled`）；出错 /
  超时 → 不变，下次再试；限流 → 写入重置时刻（`next_attempt_at`，单调：取较晚者）并停止本次**顶层运行**里对该目标的全部 settle
  （R7 S-b / R8 P9：`publish-all` 的后续分类也不再查），同一次运行的远端发送阶段也不 claim、不发送，结果 `github_rate_limit`（R9 Q11）。
- 旧行（带恢复标记、P 为空，即 migration 0011 隔离的 v0.10.4 记录，R7 L1 / L2）从不自动判定：每次 freeze 对范围内的每一条报告
  `operator_required`（按 id 分页，至多 500 条，其余以带 `not_reported` 计数的事件报告，R8 P10），由运维以 `publish-audit` 确认
  （`--found <ID> [--path <P>] [--target <owner/repo:branch>] [--commit <SHA>]` / `--absent <ID>`，见 ADR 0012 §3 与 cli-reference）。
  有候选的记录只在其记录的目标与 P 上确认（`--path` 只能省略或等于 P，`--target` 仅限旧行；`--commit` 指定历史之外的落地提交，R9 E2）；
  手写的 `--path` 必须规范（R9 Q2）；确认以取证时的行版本为守卫（R9 Q1），并把证据摘要随状态一起写入 `last_error`（R9 Q10）。
- 每条一个 `publish_settle` 事件（`found` / `unsettled` / `skipped` / `operator_required`）。缺失只由运维判定：R7 的静默期已撤销。
**failed-unknown 的归属（R7 L4）**：选稿、freeze 事务内的冲突复查与发送前的阶段归属检查都把 failed-unknown 当作持有者；阶段检查中
它排在已发布者之后、其余持有者之前，与其共享文章的快照（例如升级前已冻结的）在它被判定之前不发送（不计预算的归属冲突）。
**批量的原子性（R6）**：`PublishTarget::batch_is_atomic()`；GitHub 为 `true`（一个 commit、一次快进 ref 更新，全有或全无）。
非原子目标的批量由 runtime 逐个成员走单报告路径发布，各自结果、各自释放，没有批次 commit。

### 4.2.2 422 lost-update retry

PATCH refs/heads 时如果 base SHA 不再是 HEAD（并发 push 了别的 commit），GitHub 返 422
`"Update is not a fast forward"`。

处理：
- 单次 retry：重新获取 base SHA，重新构造 tree/commit/ref
- MAX_ATTEMPTS=2，第二次仍失败 → 返 `PublishError::GitHubApiError`，状态转 `Failed`；批量的写入已获授权、候选从不删除，
  因此持久化的是 failed-unknown（`remote_write_unverified`，文章继续被持有，由 settle 判定；R6）

`is_branch_concurrently_updated()` 用正则匹配 message lowercase 含 `"fast forward"` / `"not a fast-forward"`。

## 5. Publish Flow 完整路径

```text
1. freeze(category) → publish_record_id（state='snapshot_frozen'）
2. render(record_id) → markdown string（state='rendered'）
3. store_local(markdown) → 写文件（state='stored_local'）
   - 可重试失败 → 保持 'rendered'，计本阶段预算（耗尽 → 'failed'）；不可重试 → 'failed'（§7）
4. publish_remote(markdown) → GitHub atomic commit
   - 422 non-fast-forward → 同一次尝试内 retry 1 次；第二次 422 → 永久错误 → 'failed'（候选保留 → failed-unknown，R6）
   - 成功 → state='published_remote'
   - 可重试失败（5xx / 传输失败 / 超时 / 限流 / 409）→ 保持 'stored_local'，计本阶段预算（耗尽 → 'failed'）；
     不可重试 → 'failed'（本地文件保留；候选未清空时为 failed-unknown，由 settle 判定，R6）
5. UPDATE articles SET state='published' WHERE id IN (...) AND state='ready_for_publish'
```

### 5.1 record-scoped claim（v0.3）

旧版本：claim 用 state-scan，多 record 并行时容易抢资源。
v0.3 改为 record-id-scoped claim（`claim_publish_by_ids(state, ids)`），把同一 record 的所有
items 一次性圈走，避免跨 record 互抢。

详见 commit `9080223` "Fix publish-all record-scoped claims"。

freeze 的选稿按调用方的 `category_key` 进行，因此（R1-P-S15）无 ID 的 `PublishFlow::freeze` 只领取同分类的 pending 记录
（`claim_pending_for_freeze_in_category`，两方言）；按 ID 的 `freeze_record` 把分类写进 claim 的 `WHERE`
（`claim_pending_for_freeze_by_id_in_category`，两方言，2026-11-22 R3F-S15），分类不符的记录**不会被领取**（也就不会因中断而被计
预算、被耗尽清扫转 `failed`）。未领到时只读查一次该记录：存在且分类不同（无论当前可领取还是被他人租用）→
`Failed { error_kind: "category_mismatch" }`，不选稿、不改该记录；否则 `NothingToClaim`。不会把一个分类的文章冻结进另一个分类的记录。

## 6. rebuild-report

```bash
rss-ai-news rebuild-report --publish-id <id> [--output <PATH>]
rss-ai-news rebuild-report --publish-id <id> --to-registered-path
rss-ai-news --category <KEY> rebuild-report --date <YYYY-MM-DD> [--output <PATH>]
```

`--to-registered-path`（2026-12-02 R21-2，W1）写到记录登记的 `local_path`（从数据库读出，路径不经人手），与 `--output` 同一套原子
替换与拒绝；记录没有登记路径或路径含控制字符（T2 之前登记的）时在渲染之前拒绝、什么都不写，消息让运维停下交接。需要
`--publish-id`，与 `--output`、`--date` 冲突，不接受 `--dry-run`。`publish-maintenance` 的 `report_missing` hint 与
`publish_local_file_missing` 事件给的就是这条只含记录 id 的命令（R21-3）。它在服务的工作目录里运行，也就是服务容器里（`/app`）：
登记的路径是配置的 `local_output_dir` 原样接上渲染出的相对路径，`local_output_dir` 为相对路径时登记的也是相对路径，按运行时的
工作目录解析，在别处运行会写到另一个文件。

对已有渲染产物的记录，校验 SHA-256 后直接返回已保存的 Markdown。其余记录沿用冻结条目重渲染。
`--output` 写文件，省略时（且没有 `--to-registered-path`）pretty 模式 stdout 为同样的 Markdown 字节（不补末尾换行；JSON 模式放入
`summary.markdown`）。旧记录在**相同 snapshot、模板、render config、generated_at 与渲染器构建**下与原始发布的
Markdown **byte-equal**；跨渲染器版本（例如 YAML 引号规则调整）不作字节保证，只保证解析后的值不变或被修正。

测试锁定：[`crates/runtime/tests/rebuild_report_tests.rs`](../../crates/runtime/tests/rebuild_report_tests.rs)
中的 `rebuild_returns_byte_equal_markdown_to_original_render` 与
`rebuild_without_generated_at_override_falls_back_to_record_rendered_at_and_matches_original`。

这是发布快照不可变契约的最强验证：上述输入都不变时，重渲染产物必字节一致。

## 7. 失败路径速查

与代码对齐（2026-11-22，R1-P-S16；分类见 `crates/publish/src/error.rs` 的 `is_retryable`）。"计预算"= 维持当前阶段态、
释放 lease，`stage_attempt_count` 达 `retry.publish_max_attempts` 时同一 release 折叠为 `failed`（ADR 0012 §1）。

| 失败点 | 错误变体 | 处理 |
|---|---|---|
| init 时 `(category, date, render_version)` 已存在 | `PublishInitOutcome::AlreadyExists` | 返 idempotent outcome，不视为失败（终态 `failed` 记录由 CLI 报 `PublishConflict`） |
| 阶段内读库 / 冻结写入失败 | `ReportError::Storage` / `StorageError`（保留类型） | 按 `is_retryable()`：可重试 → 维持阶段态 + 计预算（耗尽 → `failed`）；否则 `failed` |
| 本地落盘失败 | `PublishError::LocalIoError` | `Interrupted` / `WouldBlock` / `TimedOut` → 保持 `rendered` + 计预算；其它 IO 错误（权限、空间等）→ `failed` |
| 路径越界 / 非法 | `PublishError::InvalidPath` | `failed` |
| GitHub 401；无限流信号的 403 | `PublishError::GitHubAuthFailed`（`context.http_status` 区分 401 / 403） | `failed`；单报告新记录被拒的 blob 删除后为普通 `failed`，批量或恢复中的记录候选未清空时为 failed-unknown（见下文 R6 行） |
| GitHub 429；带限流信号的 403（`x-ratelimit-remaining: 0`、存在 `retry-after`，或 message 含 "rate limit" / "secondary rate limit"，见 GitHub REST 文档 "Exceeding the rate limit"） | `PublishError::GitHubRateLimit { reset_at }`（适用期限中最晚者：`retry-after`，以及配额耗尽（`remaining: 0`）或无可用 `retry-after` 时的 `x-ratelimit-reset`；都没有 → now+60s，R3F-S12；`retry-after` 接受秒数与 HTTP 日期（RFC 9110 §10.2.3；日期按 §5.6.7 接受 IMF-fixdate、RFC 850、asctime 三种形式，经 `httpdate` 解析，R3F-S11），秒数封顶 24 h、受检加法，过去的日期视为 now；只要有 `retry-after` 头（即使无法解析）403 就算限流；message 中的 "rate limit" 从完整文本提取，R1-P-S11） | retryable：维持阶段态；`reset_at`（钳制到 1 h 内）写入 `next_attempt_at`，claim 到点前不领取（R1-P-S12）；任何限流尝试都**不计预算**（退还 claim，最后一次预算也不 `failed`；R3F-S12，R4-4）：期限已到 / 已过（如 `Retry-After: 0`）时不写等待，下一次运行即可再领取 |
| GitHub 422 lost-update | `GitHubApiError { status: 422 }`（`is_branch_concurrently_updated`） | 同一次尝试内重新取 HEAD 再试 1 次；第二次 422 为永久错误 → `failed`（不保持 `stored_local`）；批量从不删除候选，持久化 kind 为 `remote_write_unverified`（failed-unknown，文章在 settle 判定前继续被持有；R6） |
| 其它 GitHub 4xx（如 400 / 404 / 其它 422） | `GitHubApiError { status }` | `failed`；候选未清空时为 failed-unknown（同上） |
| GitHub 409 | `GitHubApiError { status: 409 }` | 保持 `stored_local` + 计预算 |
| GitHub 5xx / 传输失败 / 2xx 响应体读取失败 | `GitHubApiError { status: 5xx }`（传输类与 2xx 响应体读取失败归为 503） | 写请求之后的歧义失败先只读核对 HEAD（已落地 → 成功，ADR 0012 §3）；确认未落地 → 保持 `stored_local` + 计预算，本地文件保留；候选保留（R6） |
| 已收到 4xx / 429 状态，响应体读取中断 | 按真实状态分类（`GitHubApiError { status }` / `GitHubAuthFailed` / `GitHubRateLimit`，诊断 `response body unreadable`；R6） | 与同状态码的完整响应相同（409 计预算、其它 4xx `failed`、429 限流），不做歧义核对 |
| 远端 deadline（lease 的 80%）超时 | `PublishError::RemoteTimeout` | 本次写入已获授权 → 先只读核对 HEAD（已落地 → 成功）；确认未落地 → 保持 `stored_local` + 计预算。授权之前超时 → 未发出（R2） |
| 歧义写入 / 远端超时之后的只读核对本身失败、被限流或超时 | `PublishError::RemoteWriteUnverified { write, verification }`（R3F-B2） | 保持 `stored_local`、**退还**本次 claim（不计预算，最后一次预算也不转 `failed`）、文章归属保留；`verification` 为限流时其期限（钳制 1 h）写入 `next_attempt_at`；下一次 claim 先做只读恢复比对（R4-1） |
| 上次以 `remote_write_unverified` 释放的记录，本次写前的恢复比对失败、被限流或超时（或比对前的可重试失败） | `PublishError::EarlierWriteUnverified { verification }`（R4-1；`error_kind = remote_write_unverified`） | 未发写请求；保持 `stored_local`、**退还**本次 claim、文章归属与该 kind 保留；`verification` 为限流时其期限写入 `next_attempt_at`；请求上下文取自失败的比对 |
| 恢复比对在记录的路径上确认缺失，本次要写的路径与之不同 | `EarlierWriteUnverified { verification: RemoteDestinationChanged }`（R5-4） | 不写；保持 `stored_local`、**退还**、保留恢复标记与记录的写入；事件带 `recorded_path` / `current_path`；恢复原路径配置或人工 `failed` 解除 |
| 另一分类的记录已发布于本次写入的路径，或另一条记录（同一分类的也算，R8 P1）在该路径上的写入未决（`stored_local` 或 failed-unknown；ASCII 大小写折叠后相同） | 结果 `remote_path_conflict`（R5-5 / R5-8） | 不写；保持 `stored_local`、**退还**；C 按 R6 的释放决定（新记录清空，恢复中的记录保留）；事件带 `path` / `holder_record_id`；每次运行重复检查，直到路径配置不再重叠 |
| 发送授权未通过：本次已不再持有记录（被其它 worker 接手）、授权时才发现的占用、候选集合已满、或授权的存储错误 | `PublishError::WriteNotConfirmed`（R6） | 不发送；租约已失 → deferred（已被接手的记录 0 行）；占用 → 同上一行；C 已满 → `remote_candidates_full`，计预算、保留 C（耗尽 → failed-unknown）；存储错误 → 按未发出处理，可重试 deferred、不可重试计预算；批量中整批不发送 |
| 带候选的记录（恢复中，或本次写入已获授权）以任何错误结束（含 429 / 409 / 422 / 5xx / 存储错误） | 原错误（R6） | 计预算与否照原规则；C 按释放决定更新（只有单报告被明确拒绝的本次 blob 会被删掉）；更新后 C 非空则持久化 kind 为 `remote_write_unverified`，事件 `error_kind` 为原错误并带 `recovery_mark_kept`；永久错误或预算耗尽 → failed-unknown |
| 未决写入，有记录的写入（failed-unknown，或带标记、lease 已过期的 `stored_local`；C 非空） | settle 只查找（B1 / R8 D1，R9 E3） | 文章在选稿、freeze 复查与发送前归属检查中继续被持有（R7 L4）；该分类下一次 freeze 选稿之前只读查找 HEAD 与 P 的前 10 个历史提交：找到（Trees 上为普通文件、blob ∈ C）→ `published_remote` 并晋升文章；没有找到 → 不变，`operator_required`（`stored_local`：`unsettled`），由运维 `publish-audit --found` / `--absent` 判定；遇限流 → 写入等待（单调）、停止本次运行对该目标的 settle 与发送（R9 Q11） |
| failed-unknown 旧行（0011 隔离的 v0.10.4 记录，P 为空） | 结果 `operator_required`（R7 L2） | 从不自动判定，文章持续被持有；运维 `publish-audit` 查看证据后 `--found <ID>`（固定提交上为普通文件、目的地无他人持有 → `published_remote`；报告在另一仓库 / 分支时加 `--target` / `--path` / `--commit`）或 `--absent <ID>`（→ `remote_write_absent`） |
| 目标给不出该报告的 blob（`remote_blob` 为 `None`） | `PublishError::InvalidPath`（R7 N5） | 任何发送之前 `failed`（候选非空时为 failed-unknown）；批量中只该成员失败 |
| 错误状态已到、响应体挂起 | 按状态分类，诊断 `response body unreadable (timeout)`（R7 S-a） | 与同状态码的完整响应相同；读取时限 min(5 s, 阶段 deadline − 250 ms)；422 不当作 non-fast-forward |
| 本地路径已被另一分类的记录占用（已提交该路径，不同日期渲染到同一文件） | 结果 `local_path_conflict`（B2 / R8 D2） | 临时文件丢弃、目标文件不动；`failed`（终态）；在路径模板中加入 `{category_key}` 后以新 render 版本重发 |
| 本地提交之后、改名之前崩溃，或改名 / 目录 fsync 失败 | 事件 `publish_local_rename_pending`（R8 D2，R9 Q5） | 记录已推进、文章已晋升、待改名标记保留；下一次运行（含当天重跑的 `publish` / `publish-all`，R9 Q6）的 maintenance 在提交一个发布 lease 之后改名就位（已被更晚提交的记录登记同一路径则丢弃，R9 Q7）；临时文件不在、目标不是提交的内容 → 保留标记、`publish_local_file_missing`，`rebuild-report --publish-id <id> --to-registered-path`（R9 Q5；R21-2） |
| 已拿到回执（远端已有报告），终态推进返回存储错误（可重试与否） | `StorageError`（R5-1；结果 `error_kind = remote_write_unverified`，事件 `cause_kind` 为存储错误） | 保持 `stored_local`、**退还**本次 claim、写 `remote_write_unverified`、文章归属保留；下一次 claim 的恢复比对命中即记回执、不写 |
| 2xx 但超过 16 MiB / 缺必需字段 | `ResponseTooLarge` / `GitHubApiError { status: 502 }` | 前者 `failed`；后者按 5xx 计预算 |
| 目标漂移：record 的 `remote_target`（init 时写入的 `owner/repo:branch`）≠ 当前配置目标 | `PublishError::RemoteTargetMismatch`（`PublishRemoteStatus::TargetMismatch { stored, current }`） | 发请求前拦截，不重试，state='failed'，`last_error` 含两个目标；恢复配置或 `--force` 由运维决定 |

**本地落盘成功 + GitHub 失败**：可重试错误时 record 保持 `stored_local`，同日再跑 `publish` / `publish-all` 续跑远端阶段；
永久错误（或预算耗尽）时转 `failed`，本地文件保留，同 `(category, date, version)` 再跑报 `PublishConflict`，需 `--force`
（新 render version）重发。候选集合未清空时它是 failed-unknown：文章在 settle 判定之前继续被持有，判定为缺失后才进入之后的报告
（R6，ADR 0012 §3）。

## 8. 当前实现入口

| 内容 | 路径 |
|---|---|
| Publish Flow | [`crates/runtime/src/flows/publish/mod.rs`](../../crates/runtime/src/flows/publish/mod.rs) |
| 发布规则版本登记（render / selection_policy，publish 与 publish-all 共用） | [`crates/runtime/src/flows/publish/rule_versions.rs`](../../crates/runtime/src/flows/publish/rule_versions.rs) |
| publish_all CLI（atomic batch） | [`crates/cli/src/commands/publish_all.rs`](../../crates/cli/src/commands/publish_all.rs) |
| PublishTarget trait | [`crates/publish/src/target.rs`](../../crates/publish/src/target.rs) |
| LocalFsTarget | [`crates/publish/src/local.rs`](../../crates/publish/src/local.rs) |
| GithubTarget + 422 retry | [`crates/publish/src/github.rs`](../../crates/publish/src/github.rs) |
| Markdown renderer | [`crates/report/src/`](../../crates/report/src/) |
| PublishItemRepository | [`crates/storage/src/repo/publish_item.rs`](../../crates/storage/src/repo/publish_item.rs) |
| rebuild-report 入口 | [`crates/runtime/src/flows/rebuild_report.rs`](../../crates/runtime/src/flows/rebuild_report.rs) |
| 集成测试 | [`crates/runtime/tests/publish_freeze_tests.rs`](../../crates/runtime/tests/publish_freeze_tests.rs) + [`crates/runtime/tests/rebuild_report_tests.rs`](../../crates/runtime/tests/rebuild_report_tests.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。

## 远端发布资源边界（2026-09-10）

remote 使用 claim 返回的记录元信息，只加载一次 frozen items，同时用于渲染与 article id 推进，
不回读当前文章/AI正文，不破坏冻结快照不可变性。批量报告和推进元信息分开持有，不再复制整批 Markdown。
从 claim 前起计算共享 deadline = publish lease 的80%；准备阶段（started事件与快照读取）和远端调用均受此限制，
超时按 retryable 释放，预留20%用于数据库收尾。claim与收尾写入沿用数据库自身的失败/恢复机制，
不因deadline主动取消；数据库不可用时仍须依赖lease回收，不能保证整个函数必在lease内返回。
同步渲染不能被 Tokio 抢占；preparation 完成后重新检查 deadline，超时返回 retryable timeout。
单条/批量调用远端前也各自检查 deadline，已超预算不发起远端调用。
网络取消不能撤销服务端已经完成的提交，仍依靠既有幂等发布与重试恢复。
Octocrab connect/read/write timeout 为5/30/30秒，所有 GitHub 响应最多16 MiB（含 base64 Contents 响应）。
发布客户端关闭 Octocrab 的透明重试（`RetryConfig::None`；0.54 默认 `Simple(3)` 会在传输错误、5xx、429 后立即重发，
R3F-B1）：每个请求只发一次。已落地写入的重发会被拒（文件已存在而 PUT 不带 `sha` → 422；ref 已移动），从而掩盖首次写入，
使歧义写入核对（ADR 0012 §3）无从发生；429 的重发会在本次 claim 内消耗限流窗口。重试只由发布阶段负责（阶段预算、
`next_attempt_at`、写前 HEAD 幂等比对）。代价：读请求的瞬时 5xx / 传输错误也直接计为本阶段的一次失败尝试。
成功响应超限不可重试；429/5xx 错误页超限仍保留对应 retry 分类。
GitHub错误消息先解析JSON，再只输出固定词表摘要（见 §4.2，R1-P-B6，取代此前"遮蔽 token + 8 KiB 截断"的做法），
因此 JSON 转义、回显的报告片段与凭据都不会进入诊断；422 的 fast-forward 冲突分类信号来自完整文本。
合法 JSON 缺少字符串 `message` 时仅输出状态说明，不回显未知结构中的键或嵌套值。
JSON 解析失败（含深度超限、截断及纯文本）时同样只输出固定词表摘要，避免未解码转义泄漏凭据。

## 旧快照自动终结

按 [ADR 0014](../adr/0014-stale-snapshots.md)，在应用 `[publish]` 中显式设置 `stale_snapshot_hours = 72` 可开启，72 是示例。省略即关闭，0 无效。闲置期越长，越有机会精确续跑，文章也越可能在释放前已经离开候选窗口。

默认日期的普通 `publish` 和 `publish-all`（包括组合命令调用的相同路径）在选稿前处理本分类。显式日期、force、按记录重跑及精确续跑均不触发。`publish-maintenance` 独立执行并在有变化时返回 `retired_snapshot_ids`。每次每分类按报告日期和 ID 最多 100 条，条件在同一写语句复核。PG16 以 `FOR UPDATE SKIP LOCKED` 避开在写的行。

1. 分类和时区匹配，日期有效且早于该时区今天。普通发布还要求早于预检选定的报告日，跨午夜也不终结本次待发布的报告。状态为 `snapshot_frozen` 或 `rendered`。冻结、最后变更及已有渲染时间都严格早于时限。
2. 租约两列都为空，无未到期重试。SQLite 将检查时刻向下取整到毫秒，与向上取整的重试截止时间配对，防止提前放行。维护刚回收租约的记录仍须重新满足闲置期。
3. 无本地路径、落盘时间、待改名、提交回执、远端发布时间、不确定写入标记、候选或授权时间。任何 `stored_local`、远端错误或交付疑点均保留。

过期后写 `failed / stale_snapshot` 和 `stale_snapshots_retired` 事件，记录 ID。保存原 `publish_items` 和渲染产物。文章不被标记为已发布。释放归属后，普通选稿按当时规则判断能否重新入选。原记录进入终态，关闭开关不能恢复它。
