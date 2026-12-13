# AC-C-02: backfill 子命令

## 功能描述

按时间窗 + 目标段重做线上业务：
- `--target extract`：把窗内（UTC 日历日，`--date-from` 与 `--date-to` 当天都含）`Failed` 的 `FeedEntry` 重置回 `PendingFetch`（`FallbackPersisted` 不重置），
  等待下一次 ingest / extract 重做；给了全局 `--category` 时只处理该分类（条目所属 source 的分类），不给时全部分类（DR-S7b）
- `--target ai`：登记或复用 `rule_versions(kind='prompt')` 及实验定义，始终保持 `pending`，
  对窗内**所选分类**（全局 `--category`，单分类时可省略）的非 retired article 批量插入新 prompt_version 的
  `Pending` ai_result（不动旧 ai_result），仍为 `Persisted` 的 article 同事务推进到 `AiPending`；文章按来源条目的
  source 归属分类（DR-S7）。模型依次取命令行、分类和全局配置。详见 [plan/10 §5.2](../../plan/10-replay-and-backfill.md)

与 `reindex` 的边界：`backfill` 重做业务，**不**算法升级；`reindex` 升级算法 → 重算字段。

面向场景：模型/prompt 升级要做平行实验、Bug 修复后回补失败窗口。

## 验收标准

### 命中条件（success path）

- `--target extract` + 时间窗 → 重置窗内 Failed entry；不动 Persisted / FallbackPersisted 行
- `--target extract` + 无时间窗 → 重置全部 Failed
- `--category A backfill --target extract` → 只重置 / 计数 / 恢复 A 的条目，B 不动；未配置的分类报错；不给 `--category` 覆盖全部分类
- `--target extract --include-legacy-discovered` 同时恢复窗内 v0.5.2 及更早版本留下的 `discovered` 行：只有 canonical、无文章、
  无 lease、同链接无文章的行回到 `PendingFetch` 并可被 extract 领取；shadow / 已有文章 / 持有 lease / 同链接已入库的保留原状并计入
  `discovered_skipped`；窗外的不动（DR-S4，两方言）
- 不带 `--include-legacy-discovered` 的例行 `--target extract` 不改任何 `discovered` 行，只计数
- examined 计数与窗内实际命中数一致
- `--target ai` → 写入 / 复用 `kind='prompt'` 的 `rule_versions` 行；窗内非 retired article 各自插入新 prompt_version 的 Pending ai_result；
  仍为 `Persisted` 的 article 推进到 `AiPending`（新插入或冲突行 pending/running），其它状态（`AiDone`、`Published` 等）不改
- `(article_id, prompt_version, output_schema_version, model_id)` 唯一冲突 → 不重复插入，conflict 计数累计
- 分页（按 article id）覆盖所选分类的所有窗内 article；其它分类的文章（含被本分类条目 dedup 到的它类文章）不入队
- `--prompt-version-tag` 未指定时 fallback 为 `backfill-<unix-ts>`
- `--target ai --repair-publish-skipped` → 只修复所选分类、窗内已有保留结果的 `publish_skipped` 文章（按分类有效门槛改为
  `ReadyForPublish` / `AiDone`），不入队任务、不建 prompt 版本；`Published` / `Retired`、无保留结果的行不动（DR-S6b，两方言）。
  保留结果都没有分数的改为 `AiDone`，门槛为 0 也是；修复后的 `ReadyForPublish` 都能被选稿选中（DR-R8-3，两方言）
- summary（pretty/JSON）输出 prompt_version_id / tag / model_id / inserted / conflict 计数

新实验保留原始模板、标题、截断正文和完整请求链。无原始输入或实验来源矛盾时不得采用现场模板。重复执行时保留任务和输入，定义变化时拒绝同标签复用。对应[旅程 J-51 至 J-58](../../operations/user-journeys.md)。

### 失败条件（failure path）

- 回填实验缺少有效服务地址、显式标签为空白或使用保留值 `default` 时，退出 1 且不打开写库。入队无需 API 密钥。
- AI 多分类未选择目标、提取指定未知分类时，在创建 SQLite 文件或执行迁移前报告分类错误。

- DB 写失败透传为 `RuntimeError::Storage`，exit 1
- `--target extract --repair-publish-skipped` / `--target ai --include-legacy-discovered` → exit 2，
  `backfill_flag_requires_target`，在读配置、打开数据库之前（数据库文件不会被创建、不迁移、不写）（DR-R8-2）
- 无候选时仍返回成功（examined=reset=0），exit 0
- 与 `--target ai` 同时使用错的 `--model` 不被 args 阻拦（args 仅解析；模型名不做校验，错误在后续 ai-run 调用时暴露）

## 测试覆盖

| 测试名 | 路径 | 覆盖标准 |
|---|---|---|
| `parse_date_to_is_the_next_midnight_so_the_named_day_is_included` | `crates/cli/tests/w9c_cli_tests.rs` | `--date-to` 含当天（上界为次日 00:00 UTC） |
| `args_parsing_parses_backfill_with_target_extract` | `crates/cli/tests/args_parsing_tests.rs` | flag 解析 |
| `args_parsing_backfill_accepts_version_override_fields` | 同上 | prompt 覆盖字段 |
| `args_parsing_backfill_version_override_fields_default_to_none` | 同上 | 默认值 |
| `backfill_extract_resets_failed_entries_in_window` | `crates/runtime/tests/backfill_tests.rs` | extract 窗内重置 |
| `backfill_extract_does_not_touch_persisted_entries` | 同上 | persisted 不动 |
| `backfill_extract_with_no_window_resets_all_failed` | 同上 | 无窗口 |
| `backfill_extract_examined_counts_window_intersection` | 同上 | 计数正确 |
| `backfill_ai_creates_new_prompt_version_row` | 同上 | 新 prompt_version |
| `backfill_ai_inserts_pending_and_advances_persisted_article` | 同上 | persisted → ai_pending |
| `backfill_ai_conflict_with_pending_row_advances_persisted_article` | 同上 | 冲突 pending 行对账 |
| `backfill_ai_keeps_published_article_state` | 同上 | 已发布不回退 |
| `backfilled_persisted_article_becomes_publishable_after_ai_success` | `crates/runtime/tests/ai_run_tests.rs` | backfill → ai-run 成功可发布 |
| `pg_insert_conflict_reconciles_persisted_article_with_existing_row` | `crates/storage/tests/article_ai_result_pg_tests.rs` | PG 冲突对账 + backfill 推进 |
| `backfill_ai_inserts_pending_for_ai_done_without_state_change` | 同上 | ai_done 平行任务 |
| `backfill_ai_skips_already_existing_tuple` | 同上 | tuple 唯一 |
| `backfill_ai_pagination_covers_all_articles` | 同上 | 分页全覆盖 |
| `reset_failed_resets_all_failed` | `crates/storage/tests/w9c_storage_tests.rs` | repo 层重置 |
| `reset_failed_honors_window` | 同上 | repo 窗口 |
| `reset_failed_ignores_non_failed` | 同上 | repo 不动其它状态 |
| `sqlite_legacy_discovered_rows_are_recovered_only_when_safe` / `pg_…` | `crates/storage/tests/feed_entry_legacy_discovered_tests.rs` | DR-S4 遗留 discovered 带守卫恢复、可领取、幂等 |
| `sqlite_a_routine_extract_backfill_leaves_legacy_rows_alone` / `pg_…` | 同上 | DR-S4 不带 flag 不动遗留行 |
| `sqlite_a_sibling_that_is_only_an_articles_origin_still_holds_the_link` / `pg_…` | 同上 | DR-S4b 同链接兄弟只作为文章 origin 时仍占用链接 |
| `sqlite_a_sibling_that_only_references_an_article_still_holds_the_link` / `pg_…` | 同上 | DR-S4b 同链接兄弟只引用他处文章时仍占用链接 |
| `backfill_extract_recovers_legacy_discovered_entries_only_when_asked` | `crates/runtime/tests/backfill_tests.rs` | DR-S4 flag 经 flow 传到存储 |
| `args_parsing_backfill_include_legacy_discovered_flag` | `crates/cli/tests/args_parsing_tests.rs` | DR-S4 flag 解析，默认关闭 |
| `sqlite_extract_backfill_honours_the_category` / `pg_…` | `crates/storage/tests/feed_entry_backfill_category_tests.rs` | DR-S7b 两方言按分类重置、计数、恢复；无分类覆盖全部 |
| `extract_backfill_with_a_category_resets_only_that_category` / `extract_backfill_without_a_category_covers_every_category` | `crates/cli/tests/backfill_cmd_tests.rs` | DR-S7b 真实 CLI：`--category`、未知分类报错、全分类 |
| `sqlite_repair_rederives_only_provable_rows` / `pg_…` | `crates/storage/tests/article_publish_skipped_repair_tests.rs` | DR-S6b 两方言：门槛边界、分类与时间窗、不动已发布 / retired / 无保留结果、幂等 |
| `sqlite_a_missing_score_never_makes_an_article_ready` / `pg_…` | 同上 | DR-R8-3 两方言：门槛 0 时缺分的保留结果 → `ai_done` |
| `sqlite_null_scores_never_become_ready_and_selection_agrees` / `pg_…` | `crates/storage/tests/article_null_score_tests.rs` | DR-R8-3 两方言：成功 release、R2-S3 对账、修复都不把缺分升为 ready；修复后 ready 集合 = 选稿结果 |
| `repair_publish_skipped_uses_the_categorys_effective_threshold_and_inserts_no_task` | `crates/cli/tests/backfill_cmd_tests.rs` | DR-S6b 真实 CLI：分类有效门槛、不入队任务 |
| `a_flag_of_the_other_target_exits_2_before_opening_the_database` / `each_flag_with_its_own_target_is_accepted` | 同上 | DR-R8-2：另一 target 的 flag → exit 2，配置与数据库都未触及；匹配的组合放行 |
| `args_parsing_backfill_repair_publish_skipped_flag` | `crates/cli/tests/args_parsing_tests.rs` | DR-S6b flag 解析，默认关闭 |
| `sqlite_window_bounds_legacy_rows` / `pg_…` | 同上 | DR-S4 窗口外不动 |
| `summary_pretty_reports_legacy_discovered_rows` / `summary_pretty_points_at_the_flag_when_legacy_rows_were_left_alone` | `crates/cli/src/commands/backfill.rs` | DR-S4 summary 显示恢复 / 保留数与 flag 提示 |
| `article_backfill_lists_all_non_retired` | 同上 | repo article 列表 |
| `article_backfill_honors_date_from` / `_date_to_and_after_id` | 同上 | repo 分页 |
| `backfill_ai_only_schedules_the_selected_categorys_articles` | `crates/runtime/tests/backfill_tests.rs` | DR-S7 只给所选分类入队 |
| `sqlite_backfill_candidates_are_the_selected_categorys_articles` / `pg_…` | `crates/storage/tests/article_backfill_category_tests.rs` | DR-S7 两方言按来源条目归属分类 |
| `backfill_summary_pretty_renders` | `crates/cli/tests/w9c_cli_tests.rs` | summary pretty |
| `backfill_summary_serializes_inserted_count` | 同上 | summary JSON |

真实 CLI 用例 `an_invalid_backfill_category_leaves_storage_unopened`（`tests/user_journeys.rs`）同时检查错误反馈和数据库文件。

### 跨进程恢复和日期边界

[用户旅程 J-45 至 J-50](../../operations/user-journeys.md) 分别在 SQLite 和独立 PG16 环境执行 [真实 CLI 用例](../../../tests/user_journeys/backfill.rs)。注入第二次写入失败，检查提取操作的完整回滚和 AI 操作按篇提交的前缀。另用正、负偏移构造与目标日相交的四个时刻，除回执计数外核对入队 ID、跳过修复结果、另一个分类以及重复执行的增量。

[双分类探针](../../../tools/acceptance/probes/ai_backfill.py)记录服务实际收到的模型与消息，校对版本指纹、当前模板、回退、重试和旧任务。它对实际收到的请求字节与入队、尝试摘要逐一比对。[离线阻断探针](../../../tools/acceptance/probes/ai_backfill_blocked.py)另验地址变化、误标普通任务、重启和输入损坏。

## 当前状态

`partial`

[发送探针](../../../tools/acceptance/probes/pinned_delivery.py)按实际 HTTP 收件路径、任务状态及尝试表区分未发送、回执未知和重定向。首选返回 503 后分别破坏输入、定义、模型身份或租约，服务端应只收到首选的一次请求。若仅剩历史尝试日志，下一轮领取和再次复核都不得发出请求。SQLite 和 PG16 的迁移测试还核对到期边界、持有者、同序号摘要和恢复后正常登记。服务商侧是否恰好执行一次仍无法确认。固定输入契约与旧数据处置见 [plan/10 §5.2](../../plan/10-replay-and-backfill.md)。

## 相关文档

- 设计：[../../plan/10-replay-and-backfill.md](../../plan/10-replay-and-backfill.md) §backfill
- 状态机：[../../plan/08-state-machines.md](../../plan/08-state-machines.md)
- AI prompt versioning：[../../plan/03-ai.md](../../plan/03-ai.md)

## 重新放行

[J-60、J-66](../../operations/user-journeys.md) 使用 `--rescreened-only`。分类与日期条件在选择时生效，强制拦截、未发布及不存在 AI 行在写事务内复核。第二次调用扫描 0 篇，不改已发布文稿。
