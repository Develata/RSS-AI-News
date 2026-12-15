# 用户操作与自动化验收

从第一次启动开始，按用户要完成的任务验收。每行点名可观察的结果、允许或禁止的状态变化，以及 CI 必须实际跑过的 Rust 测试。更细的输入组合、租约竞争、重试和双方言断言见[能力用例索引](../acceptance-cases/README.md)。

```sh
cargo acceptance --format json run --lane workspace > journeys.json
jq '.lanes[].steps[] | select(.id | startswith("J-")) | {id,status,command,error}' journeys.json
```

“全部”和“Unix”行从 `workspace-test` 取证。“SQLite”行在 `sqlite` 通道内按测试全名独立运行，无需监听端口。“PostgreSQL”行由 `postgres-journey-tests` 验证实际 CLI，“PostgreSQL 存储”行由 `postgres-storage-tests` 验证迁移。每行只认指定进程的结果。该进程成功退出、输出完整且每个测试名恰有一次通过才算通过。过滤、忽略或同名歧义均不能通过。进程失败时保留诊断，关联旅程记为跳过。Unix 专属断言在其他系统记为跳过。Clap 命令树与第二列双向校验，末尾参数表与公开选项双向核对。完整运行使用 `--profile full`。[矩阵运行说明](./acceptance-matrix.md)

## 首次安装、配置与排障

| ID | 命令 | 平台 | 用户操作及前置 | 用户可见反馈与副作用 | 必须通过的测试 |
|---|---|---|---|---|---|
| J-01 | validate-config | 全部 | 按帮助寻找入口，试未知命令，再校验示例配置 | 帮助可列出命令，未知命令退出 2，有效配置返回成功 | `args_parsing_help_lists_all_top_level_subcommands`, `args_parsing_unknown_subcommand_fails_with_exit_code_2`, `validate_config_cmd_valid_config_returns_success` |
| J-02 | validate-config | 全部 | 启用 AI 后漏配凭据，根据错误更正，再校验 | 同一配置目录可恢复，凭据缺失显示配置错误，校验期间无数据库文件 | `configuration_failure_then_correction_has_actionable_feedback` |
| J-03 | validate-config | 全部 | 升级旧配置、保留已无效果的选项 | 兼容配置能加载并显示 warning，无需转换旧文件或建立数据库 | `v0_7_1_config_fixture_loads_without_conversion_or_database_writes`, `validate_config_warns_for_inert_fields_without_rejecting_old_config` |
| J-04 | migrate run | 全部 | 初始化 SQLite；已有活动 reindex 时升级，再按提示 abort 并重试 | 活动作业阻止待迁移写入，用户可以解除阻塞，随后迁移生效 | `pending_migrations_wait_for_an_active_reindex_job_and_abort_unblocks_them`, `commands::migrate::tests::pending_reindex_job_blocks_migrate_run` |
| J-05 | migrate check | 全部 | 检查版本完全一致、落后或历史已被修改的库 | 一致时成功，待迁移版本只列一次，有校验和或历史错误时优先报漂移 | `commands::migrate::tests::check_passes_on_the_exact_embedded_history`, `commands::migrate::tests::check_lists_each_pending_version_once`, `commands::migrate::tests::check_reports_drift_before_pending` |
| J-06 | database-identity | Unix | 在迁移前核对 SQLite 文件，试缺失路径和旧 schema | 标记中的设备号和 inode 对应选定文件，缺失时拒绝创建，旧 schema 保留 | `the_sqlite_token_is_the_configured_files_identity`, `a_missing_database_is_refused_and_not_created`, `an_older_schema_is_reported_and_left_unchanged` |
| J-07 | doctor | 全部 | 无远端 token 时做普通检查，再指向缺失的 SQLite 文件 | 可选凭据的警告与数据库不可用能区分，失败探测不建库，pretty 与 JSON 均带检查结果 | `doctor_cmd_missing_github_token_is_not_failure`, `doctor_missing_database_never_creates_file`, `doctor_summary_pretty_snapshot_contains_status_lines`, `doctor_summary_json_snapshot_has_command_status_and_checks` |
| J-08 | doctor | 全部 | 对健康库和包含发布不变量违规的库执行 deep check | 健康库通过，违规库返回失败并指明具体检查项，连接拒绝写入 | `doctor_cmd_deep_happy_path_returns_success`, `doctor_cmd_deep_i6_violation_returns_doctor_failed`, `doctor_pool_rejects_writes` |

## 抓取、分析、筛选与交付

| ID | 命令 | 平台 | 用户操作及前置 | 用户可见反馈与副作用 | 必须通过的测试 |
|---|---|---|---|---|---|
| J-09 | ingest | 全部 | 初次抓取可用 feed；再次请求时服务返回 304，另一个源返回 500 | 新记录入库，304 保留验证器且不重复插入，失败源计入 sources_failed 且不增加插入数 | `ingest_cmd_with_mock_feed_succeeds`, `not_modified_without_validators_keeps_them_for_the_next_request`, `ingest_cmd_with_failing_feed_records_error` |
| J-38 | ingest | 全部 | 首次抓取后用同一来源连续返回 HTTP 200；分别送入少量和大量混合的 UID、链接重复项。再在部分成功入库后触发存储故障 | 有命中的每轮仅发一条去重事件，完整数组或截断预览与预期逐字节相等，准确计入脱敏后的原长度。JSON 回执与数据库中的新增数一致；失败退出 1 并指出存储错误，保留报错前的新条目和两类去重计数，后续条目未处理。积累一万次命中时缓冲区容量稳定 | `ingest_dedup::repeated_feeds_preserve_audit_bytes_counts_and_partial_failure`, `events::context::tests::accumulating_duplicate_evidence_keeps_bounded_storage_and_exact_redacted_length`, `events::context::tests::event_context_preserves_exact_cutoffs_and_split_unicode` |
| J-39 | ingest | 全部 | SQLite 来源从 v1 更新到 v2。80 条同源重复和 1 条换 UID 的链接重复后，审计触发器在写一篇新文章时碰到唯一约束。修复触发器，重新运行 ingest | 首次退出 1，报 `ingest_storage_failed`，只提交失败前的新增条目。两类重复数为 80 和 1，ETag 停在 v1。重试携带 v1，补入遗漏的两篇文章，四次正文请求均成功，导出四篇已成文，来源清除错误并推进到 v2。长 feed 对数据库连接做有限次复用 | `ingest_dedup::failed_feed_write_keeps_its_validator_and_retry_drains_the_backlog`, `source_writer_amortizes_checkouts_and_yields_large_feeds`, `repeated_http_200_amortizes_pool_checkouts_through_the_ingest_flow` |
| J-40 | ingest | PostgreSQL | 在独立 PostgreSQL 16 上运行同一抓取与恢复流程。额外的标题唯一索引造成中途失败，随后移除该索引并重跑 | 真实 CLI 和数据库均核对退出码、错误类型、已提交前缀、UID 与链接计数和 ETag。第二次取回两篇漏项，四篇逐一成文。此行需要 PostgreSQL 通道中成功执行的具名用例 | `ingest_dedup::pg_failed_feed_write_keeps_its_validator_and_retry_drains_the_backlog` |
| J-41 | publish | 全部 | 一个源同时返回 2000 年发布的旧稿和未注明日期的新稿。关闭 AI，抓取后先按默认配置发布，再允许未评分文章；最后把选稿窗口从 48 小时改为 0 补发历史稿 | 抓取回执和导出均显示两篇已成文。未允许未评分稿时收到空快照回执。允许后，首份日报只含新稿链接；关闭窗口后，第二份只含旧稿链接，两份回执各为一篇 | `extract::old_source_articles_enter_extraction_and_remain_available_for_a_later_report` |
| J-42 | ingest | 全部 | 从随附的 7 天配置抓取一篇旧稿和一篇无日期稿，连续重启并适度放宽，再设为 0。来源先对无条件请求误回 304，随后返回完整正文；最后缩窄到 1 天 | 首轮发现 2、跳过 1、入库 1。适度放宽仍可返回 304；无条件补抓误回 304 时来源失败且仍可重试。补回旧稿后两条都可见，后续条件头恢复，缩窄不删旧行。覆盖纳秒边界、输入取值、日志与升级降级 | `ingest_window::widening_discovery_recovers_history_without_losing_conditional_requests`, `flows::ingest::window::tests::discovery_includes_the_exact_boundary_and_refetches_ambiguous_seconds`, `stale_config_sync_preserves_the_latest_representation_and_upgrade_keeps_history_retryable`, `ingest_window::discovery_window_diagnostics_and_invalid_values_are_actionable` |
| J-43 | ingest | PostgreSQL | 用独立 PostgreSQL 16 库执行与 J-42 相同的七轮真实 CLI 请求，逐轮检查 ETag 和 Last-Modified | 放宽后失败的请求保留补抓机会，成功后只新增旧稿，来源再次返回 304，旧稿仍可查询 | `ingest_window::pg_widening_discovery_recovers_history_without_losing_conditional_requests` |
| J-44 | run | 全部 | 启动真实 metrics 端点，主 AI 模型失败，备用模型暂缓返回，作业期间抓取指标，放行后检查日报。在 CLI 分派入口重复执行空库单分类和批量发布，另令一条 AI 租约过期且耗尽 | 主模型错误和耗时各一条，备用模型答复进入日报。两次空快照各计一次 skipped，随后命中终态记录退出 1 并计一次 failed。实际回收和耗尽各 1 行，与维护事件和终态一致 | `metrics_bind::ai_fallback_metrics_match_the_provider_calls_and_final_article`, `commands::metrics_tests::empty_publish_and_publish_all_count_each_completed_category_once`, `process_run_start_maintenance_reclaims_then_sweeps_exhausted_row` |
| J-10 | ingest | 全部 | 在允许提取的短租约下抓取，再将租约缩短到连一波都跑不完 | 有余量时实际领取缩小的批次，余量不足时停止提取并给出错误 | `the_shrunk_extract_batch_is_the_one_claimed`, `extract_is_skipped_with_an_error_when_no_wave_fits_the_lease` |
| J-11 | ai-run | 全部 | 单分类遗漏密钥，再以多个分类分析，其中一个凭据无效 | 单分类失败先于存储，多分类仍处理健康分类，调用请求包含实际标题与正文 | `single_category_ai_run_reports_missing_credentials_before_touching_storage`, `ai_run_processes_the_healthy_category_when_another_lacks_credentials`, `ai_run_without_category_prompt_sends_article_title_and_body`, `options::ai_overrides_bound_each_run_and_reach_the_provider`, `invalid_processing_limits_name_the_option_before_opening_storage` |
| J-12 | ai-run | 全部 | 提交高分、低分、过滤结果与无法解析的响应 | 高分成为发布候选，低分仅完成分析，过滤结果跳过发布，非法响应留下永久失败状态 | `process_succeeds_high_score_advances_article_to_ready_for_publish`, `process_succeeds_low_score_advances_article_to_ai_done`, `process_filtered_advances_article_to_publish_skipped`, `process_releases_permanent_on_invalid_json` |
| J-13 | run | 全部 | 首次运行，从本机 RSS、文章页、模型到日报，再运行与恢复日报 | 检查实际命令回执、导出条目、日报内容及重建字节；同一篇文章重复运行仍只有一份结果 | `first_run_to_report_and_snapshot_recovery` |
| J-14 | run | 全部 | 抓取前置校验失败、AI 缺少凭据，或整个存储不可用 | 阶段摘要区分失败与跳过；库可用时已有候选仍发布，库不可用时各阶段均跳过 | `ingest_preflight_failure_still_runs_publish`, `run_with_missing_ai_credentials_still_ingests_and_publishes`, `unavailable_database_skips_every_stage` |
| J-15 | recent-entries | 全部 | 指定分类和时间范围导出，再开启 dry-run、越界 limit 或使用迁移历史漂移的库 | 导出不改业务数据，源健康清单有界，非法 limit 在参数层拒绝，存储失败使用本命令 JSON envelope | `recent_entries_read_path_does_not_mutate_database`, `recent_entries_source_health_is_bounded_and_truncated`, `args_parsing_rejects_recent_entries_limit_out_of_range`, `recent_entries_dry_run_is_read_only_noop`, `recent_entries_db_error_uses_recent_entries_json_envelope`, `recent_entries_uses_inclusive_optional_published_after` |
| J-16 | decision-run | 全部 | 开启影子判断后对测试提供方运行，尝试不同的时间窗与预算、未启用配置或限流 | 窄窗口零请求，放宽窗口后调用一次并存下答案，无效配置在开库前退出 78，限流退还本行并停止，退出 0 | `an_enabled_run_records_the_answer`, `a_missing_or_disabled_section_exits_78_without_storage`, `a_budget_below_the_first_round_exits_78_unless_one_category_is_selected`, `rate_limits_stop_the_run_but_exit_zero`, `invalid_processing_limits_name_the_option_before_opening_storage`, `the_request_budget_caps_calls`, `generation_is_scoped_by_window_category_state_and_identity` |
| J-17 | publish | 全部 | 单分类本地发布，覆盖空窗、含偏移或亚毫秒的边界、稍后来稿及落盘失败 | 按来源时刻的闭区间选稿，空快照可等同日新稿再发布，不领取其他分类的记录，落盘错误反映在失败结果中 | `freeze_after_empty_snapshot_publishes_articles_that_arrive_later`, `publish_category_never_claims_another_categorys_pending_record`, `publish_store_local_failure_is_reported_as_failure`, `sqlite_publish_window_compares_source_instants_at_stored_precision` |
| J-18 | publish | 全部 | 对已知记录使用 from-record，或冲突地另给 category/date；同日 force 重发 | 按原记录分类和日期运行，冲突调用先于日志文件拒绝，force 版本不取代 active 渲染规则 | `publish_from_record_publishes_the_records_own_category_and_date`, `publish_from_record_conflict_is_refused_before_the_log_file`, `publish_force_creates_unique_non_active_render_versions_on_a_fresh_db` |
| J-19 | publish-all | 全部 | 多分类同日报告，分别制造路径碰撞、单分类冲突和正常远端批次 | 路径碰撞在写库前拒绝；分类冲突保留其他分类结果；正常批次只产生一次远端提交 | `publish_all_collision_check_runs_before_any_database_write`, `publish_all_records_a_category_conflict_and_keeps_other_categories`, `publish_remote_batch_succeeds_with_one_commit_for_multiple_records`, `options::forced_local_publish_all_reports_the_new_render_version` |
| J-20 | publish | 全部 | 远端限流、认证失败、最后一次写超时但 HEAD 已含日报 | 遵守远端等待期限，不透支最后一试；认证失败不提升文章状态；可核实已写入时记录成功 | `publish_remote_rate_limit_with_a_wait_does_not_spend_the_last_attempt`, `publish_remote_auth_failed_is_terminal_without_promoting_articles`, `publish_remote_timeout_on_last_attempt_records_success_when_head_holds_the_report` |

## 查错、修复与恢复

| ID | 命令 | 平台 | 用户操作及前置 | 用户可见反馈与副作用 | 必须通过的测试 |
|---|---|---|---|---|---|
| J-21 | publish-audit | 全部 | 列出结果未知的记录、核对分类以及远端证据，然后确认 found 或 absent | 单纯列举不写数据；显式确认处理对应记录，确认 absent 后可强制重发释放的文章 | `publish_audit_listing_writes_nothing`, `publish_audit_binds_the_category_and_shows_the_evidence_first`, `audit_absent_then_forced_publish_puts_the_released_article_in_the_new_report`, `an_explicit_target_equal_to_the_configured_one_reuses_the_pinned_head`, `found_on_a_recorded_write_is_bound_to_its_recorded_path`, `found_with_a_commit_beyond_the_history_on_the_recorded_path`, `args_parsing_parses_publish_audit` |
| J-22 | publish-maintenance | 全部 | 本地文件改名中断后执行维护；再模拟目标仍无法就位 | 恢复后报告可见，未就位则退出 1 并逐条列出待修记录，尚无提交时刻的行不提前改名 | `publish_maintenance_lists_every_pending_rename`, `publish_maintenance_exits_1_while_a_report_is_not_in_place`, `publish_maintenance_does_not_rename_a_store_without_a_commit_time` |
| J-23 | rebuild-report | 全部 | 用冻结快照恢复已登记的文件路径，或尝试一个无法写入的目标 | 重建到登记位置，成功后解除待改名状态，无法写入则返回错误 | `rebuild_report_to_the_registered_path_writes_exactly_there`, `a_missing_report_rebuilt_in_place_clears_its_pending_rename`, `rebuild_report_to_the_registered_path_refuses_what_it_cannot_write`, `first_run_to_report_and_snapshot_recovery` |
| J-24 | replay | 全部 | 按 id/key 回放 feed、HTML，开启 HTML diff，或遗漏 selector | feed 按留档字符集解码，HTML 使用配置策略，差异关联原文章，缺 selector 在开库前给出原因 | `flows::replay::tests::feed_replay_decodes_by_the_recorded_transport_charset`, `html_replay_follows_the_configured_strategy_order`, `flows::replay::tests::html_diff_finds_the_article_through_the_feed_entry`, `missing_selector_is_reported_before_the_database_is_opened` |
| J-25 | backfill | 全部 | 仅重提取某分类指定时间窗的失败条目，选择是否恢复旧 discovered | 只重置符合条件的条目，保留已完成和其他分类记录，旧状态需要显式选择 | `extract_backfill_with_a_category_resets_only_that_category`, `backfill_extract_resets_failed_entries_in_window`, `backfill_extract_recovers_legacy_discovered_entries_only_when_asked` |
| J-26 | backfill | 全部 | 以新 prompt 补跑 AI、重复补跑，或仅修复已跳过的文章 | 新版本可并存，无效分类在开库前拒绝，相同任务去重，修复按分类阈值且不插任务，混用 target 参数先于开库退出 2 | `backfill_ai_creates_new_prompt_version_row`, `backfill_ai_skips_already_existing_tuple`, `repair_publish_skipped_uses_the_categorys_effective_threshold_and_inserts_no_task`, `a_flag_of_the_other_target_exits_2_before_opening_the_database`, `an_invalid_backfill_category_leaves_storage_unopened`, `commands::backfill::tests::ai_options_use_args_overrides_when_present`, `backfill_ai_pagination_covers_all_articles` |
| J-45 | backfill | 全部 | SQLite 有一条失败记录和一条可恢复的 discovered。令第二次写入违反唯一约束，移除约束后原样重跑两次 | 首次退出 1，错误指出唯一约束。两行的状态、错误、次数和冷却均保留。重启后退出 0，重置 2 行，其中旧行 1 条。再跑为 0，另一分类原样保留 | `backfill::extract_failure_rolls_back_both_resets_before_restart` |
| J-46 | backfill | PostgreSQL | 在独立 PG16 上重复 J-45 的故障、修复和重跑 | 错误退出 1 后无半次重置。恢复与再次执行均退出 0，数据库和回执一致 | `backfill::pg_extract_failure_rolls_back_both_resets_before_restart` |
| J-47 | backfill | 全部 | SQLite 以 +08:00 和 −05:00 跨越同一 UTC 日的两个午夜，分别提取重置、恢复旧条目、修复跳过状态和逐条入队 AI | 全程退出 0。核对确切 ID 为 2、3。修复后达标 1 篇，无分数 1 篇，复跑检查数为 0。入队两次分别新增 2 和 0 条，同标签命中 2 个冲突 | `backfill::backfill_uses_the_same_utc_day_for_extract_ai_and_repair` |
| J-48 | backfill | PostgreSQL | 在独立 PG16 对同一批带偏移时间戳运行 J-47 | 原生时刻比较选择相同两篇。核对退出码、回执、文章状态和逐行任务归属 | `backfill::pg_backfill_uses_the_same_utc_day_for_extract_ai_and_repair` |
| J-49 | backfill | 全部 | 已有正常 active 模板。显式标签和模型逐篇入队，在第二篇注入写入错误，解除故障后两次重启 | 退出 1，第一篇和任务一起提交，后两篇未动。重跑退出 0，新建和冲突各 1，再跑零新增。保留前缀 ID、模板 SHA-256、版本、模型、active 规则和另一分类 | `backfill::ai_enqueue_failure_preserves_the_committed_prefix_and_retry_reuses_its_identity` |
| J-50 | backfill | PostgreSQL | 在独立 PG16 复现 J-49 的部分失败 | 核对退出码 1、0、0 和各次计数，任务无重插，另一分类和全局 active 规则保留 | `backfill::pg_ai_enqueue_failure_preserves_the_committed_prefix_and_retry_reuses_its_identity` |
| J-51 | backfill | SQLite | 指定实验标签，分别换模板、换首选模型，再恢复配置重跑。另试无效标签和服务地址 | 首次使用分类模型。定义变化退出 1，原任务与新文章不变。恢复后新增 1，再跑新增 0。保留标签、空白标签和无效地址均在开库前拒绝，无密钥可入队 | `backfill::ai_backfill_rejects_tag_drift_before_enqueue`, `backfill::invalid_experiment_labels_leave_storage_unopened`, `backfill::ai_backfill_requires_a_route_before_opening_storage_but_not_a_key` |
| J-52 | backfill | PostgreSQL | 在 PG16 重跑标签定义冲突与恢复 | 模板和模型变化分别拒绝。无新增任务，输入及摘要不变，复原后只补新文章 | `backfill::pg_ai_backfill_rejects_tag_drift_before_enqueue` |
| J-53 | ai-run | SQLite | 先验证自动迁移和未确认的显式升级都停在 0013，再确认总数升级。分别重启只有模板指纹的旧任务、丢失原文的新任务。用进程内模型替身核对误标普通任务的情形 | CLI 连续两次退出 1，错误包含分类、任务 ID 和恢复方式。计数不变，租约清空。仍有实验定义时不得改用现场输入，暂停的固定输入任务也不得按旧任务终结 | `backfill::ai_run_blocks_missing_backfill_evidence_across_restarts`, `missing_input_cannot_turn_an_experiment_into_a_live_call` |
| J-54 | ai-run | PostgreSQL | 在 PG16 复现 J-53 的升级阻断和两类缺失输入并再次启动 CLI | 零成功、零重试消耗、零尝试记录，错误信息不含正文或密钥 | `backfill::pg_ai_run_blocks_missing_backfill_evidence_across_restarts` |
| J-55 | ai-run | SQLite | 入队后改变原文、配置和门槛，模拟超时、失败、回退成功。分别令发送前登记、发送后回执落库失败，另在等写锁期间让租约到期 | 两轮请求正文摘要相同，实际成功模型保留。登记失败没有调用，丢失回执留为 unknown，租约到期后才再次尝试。等锁跨期不能发出备用请求 | `pinned_attempts_reconstruct_the_same_requests_and_apply_the_current_threshold`, `failed_attempt_journal_distinguishes_no_send_from_lost_response_receipt`, `expiry_while_waiting_for_the_sqlite_writer_cancels_registration` |
| J-56 | ai-run | SQLite | 旧实验占用 active，旧普通任务与实验共存。批量为 1 时依次更正服务地址、租约预算和损坏的输入 | 普通任务使用独立版本并继续执行，历史规则保留。阻断未消耗正常批次，复核通过后按原输入完成 | `an_old_active_experiment_cannot_supply_live_task_identity`, `only_the_builtin_legacy_prompt_runs_alongside_hash_only_experiments`, `held_backfill_yields_to_live_tasks_then_recovers_after_route_budget_and_input_repair` |
| J-57 | migrate run | SQLite | 自 0013 升级，分别尝试在待执行、执行中及已暂停时撤回 0014，然后验证允许降级并再升级。再验证 0015 空表可降级、非空表拒绝降级。0016 旧记录不臆造原因，有分项原因后禁止降级，空库完整迁移逐一核对表名 | 受保护的降级失败后版本和证据保留。允许降级时明确丢失输入及尝试明细，旧结果仍在，再升级不推测历史输入 | `sqlite_0014_guards_incomplete_backfills_and_preserves_results`, `sqlite_0015_preserves_first_screen_evidence_on_downgrade`, `sqlite_migrations_create_exact_table_set` |
| J-58 | migrate run | PostgreSQL 存储 | PG16 执行与 J-57 相同的升级、拒绝降级和再次升级。在公共和隔离 schema 分别核对完整表名 | 版本、列、表、记录和历史结果均逐项核对 | `pg_0014_guards_incomplete_backfills_and_preserves_results`, `pg_0015_preserves_first_screen_evidence_on_downgrade`, `postgres_migrations_apply_idempotent_and_undo_clean_on_pg16`, `pg_fixture_creates_isolated_schema_with_full_migrations` |
| J-59 | doctor | SQLite | 历史任务尝试次数达到当前上限，先暂停再解除暂停 | 深度检查 I9.ai 只在解除暂停后报告该行，计数从 0 变为 1 | `i9_ai_excludes_held_inputs_until_they_can_be_claimed_again` |
| J-60 | ai-run | SQLite | 打开 Jev 强制筛稿。让两篇低分、一篇处于阈值间。另试来源重复、缺 Jev 凭据、在途与失联的判断 | 三篇均未被 LLM 领取。新进程普通回填仍无任务。显式放行只处理未发布的两篇，二次放行新增 0。在途暂缓，过期有预算可接管。重复来源和在线强制缺密钥在开库前拒绝 | `screening::enforced_skips_do_not_call_llm_and_only_explicit_backfill_reopens_them`, `screening::invalid_routes_fail_before_opening_storage`, `screening::missing_jev_credentials_block_online_enforcement_before_storage`, `screening::running_jev_defers_without_spending_the_batch_and_reclaims_expired_work` |
| J-61 | backfill | SQLite | 同一来源低分在前、高分在后，配额为 1。另一个进程再投高分，待窗口过期后重试 | 第一轮只选后者，后一轮记录 below_quota，过期后可使用新名额。并发竞争只发一篇，配额结果和评分证据分别保留 | `screening::quota_ranks_before_enqueue_and_survives_restarts`, `screening::concurrent_routing_cannot_double_spend_the_last_slot` |
| J-62 | backfill | SQLite | 观察模式在文章推进时注入异常，再重启。另试模型未获批准、损坏的答案和不确定放行 | 首次全部回滚。重跑只有一个任务与配对结论。未批准模型只观察，损坏答案无分数 | `screening::observe_rolls_back_outcome_task_and_article_then_retries_once`, `screening::approval_drift_observes_and_corrupt_answers_never_rank` |
| J-63 | ai-run | SQLite | 用进程内 Jev 与 LLM 替身验证定向请求、预算和 429 退还 | 两篇被拦，未配置路由的新闻仍送 LLM。限流后不重打，判断行无残留租约 | `screening::directed_jev_shares_the_decision_lease_and_preserves_unrouted_news` |
| J-64 | doctor | SQLite | 构造缺少凭据的筛稿跳过，再补入有效结论 | I10 数量由 1 变 0 | `i10_publish_skip_needs_ai_or_enforced_screening_evidence` |
| J-65 | publish-maintenance | SQLite | 跨进程验证过期配置关闭、开启、重复运行 | 19 条中仅过期的冻结和渲染记录转 failed，其余 17 条不变，重跑无新增。模拟真实 force 中断，下一次普通选稿只交付一份且原历史仍在 | `screening::stale_snapshots_only_retire_before_delivery_without_an_active_retry`, `screening::scheduled_retirement_keeps_history_and_allows_exactly_one_new_delivery` |
| J-66 | backfill | PostgreSQL | PG16 下用相同的来源规则和显式恢复步骤 | 拦截后无 AI 行，已发布文章不改动。在途判断不落账，离线不接管 | `screening::pg_enforced_skips_require_explicit_backfill` |
| J-67 | backfill | PostgreSQL | 在 PG16 验证同一来源组跨进程配额 | 未过期不重复派发，过期后重新可用，双进程不能重复消耗名额 | `screening::pg_quota_ranks_before_enqueue_and_survives_restarts`, `screening::pg_concurrent_routing_cannot_double_spend_the_last_slot` |
| J-68 | publish-maintenance | PostgreSQL | 在 PG16 重跑 19 条过期资格反例 | 返回精确的两个 ID，再次执行不重复 | `screening::pg_stale_snapshots_only_retire_before_delivery` |
| J-69 | migrate retire-legacy | SQLite | 核对旧任务后逐条确认终结，另试误选分类、错误版本、无确认、尚未暂停及已有租约 | 只有匹配且无租约的旧暂停任务可终结。原始 503 错误和尝试次数保留。再执行退出 1，后续 ai-run 不再报告旧阻断 | `backfill::legacy_retirement_checks_identity_and_preserves_history` |
| J-70 | migrate retire-legacy | PostgreSQL | 在 PG16 运行相同升级及处置流程 | 任务终结一次，原文章状态保留。遇到错误目标或租约时不改行 | `backfill::pg_legacy_retirement_checks_identity_and_preserves_history` |
| J-71 | ai-run | 全部 | SQLite 缺 Jev 凭据，先离线回填，再对活跃判断、过期判断和未判稿运行两轮在线观察 | 离线暂缓两条。在线仅暂缓活跃判断，两篇通过环回 HTTP 送达，重跑不重发。过期租约释放且原尝试次数保留 | `screening::observe_without_jev_delivers_after_expiry_but_waits_for_a_live_owner` |
| J-72 | ai-run | PostgreSQL | 在 PG16 重跑 J-71 的离线与在线 CLI | 过期判断有观察记录，活跃判断保持原持有者。两轮 LLM 总计实收两次 | `screening::pg_observe_without_jev_delivers_after_expiry_but_waits_for_a_live_owner` |
| J-73 | ai-run | 全部 | SQLite 在线强制零补判，先预取再入库，预取又遇 503，恢复后再跑两遍。对照 dispatch 和离线回填 | 缺行与待重试均暂缓，不写首判。发布提示 ScreeningPending。预取恢复后只发送一次 LLM，同日只有一个条目。显式放行和离线拦截仍生效 | `screening::zero_budget_waits_for_new_and_retryable_decisions` |
| J-74 | ai-run | PostgreSQL | 在 PG16 重跑 J-73 的独立进程与实际环回请求 | 可重试行与待判新稿均保留。有效答案后只写一次首判、任务与日报条目 | `screening::pg_zero_budget_waits_for_new_and_retryable_decisions` |
| J-75 | run | 全部 | SQLite 观察模式下延迟真实预取响应，并行运行两个分类。预取完成后和 LLM 响应前另开进程发布。另试直送、窗外及已发布记录 | 仅受影响的分类保留 pending，无租约、无扣次、无文件。退出 1。重跑原日报交付两篇，另一分类交付一篇。再跑无重复投递、文件不变 | `screening::delivery::daily_freeze_waits_for_overlapping_prefetch` |
| J-76 | run | PostgreSQL | 在 PG16 重跑 J-75，按 HTTP 实收顺序控制预取及生成响应 | 独立 publish 也能看见等待状态。恢复后复用同一记录，日报和条目均无重复 | `screening::delivery::pg_daily_freeze_waits_for_overlapping_prefetch` |
| J-27 | reindex | 全部 | 先 dry-run 预估 link_hash、content_hash、categories，再实际执行 | 预估不改库，碰撞链与实际运行保持相同计数，分类预览给出将归档的数量 | `dry_run_link_hash_matches_real_run_numbers_and_writes_nothing`, `dry_run_content_hash_simulates_prior_moves_and_new_collisions`, `dry_run_categories_counts_would_archive_without_writing`, `reindex_link_hash_batch_size_one_processes_all_rows_and_checkpoints_last_id` |
| J-28 | reindex | 全部 | 中断后用相同或不同规则恢复，或按作业 ID 终止，再重复终止 | 只在规则兼容时恢复；终止保留数据，已终止时无额外改动，找不到 ID 给出 not-found | `categories_reindex_resumes_only_under_the_same_rule_fingerprint`, `abort_running_job_transitions_to_aborted_and_preserves_data`, `abort_already_terminal_job_is_idempotent_noop`, `abort_missing_job_returns_not_found_outcome` |
| J-29 | replay | 全部 | 在完整流水线产出留档后，分别用 feed、html 和 ai 的 key 重放并索要 diff，再试不存在的 key | HTML 内容哈希可比对；feed 与 AI 明示暂不支持 diff；缺件给出特定错误，日报和数据库主文件字节不变 | `first_run_to_report_and_snapshot_recovery` |
| J-30 | doctor | 全部 | 带 UTC 偏移的租约、历史累计次数很高但当前阶段仍有额度、大量违规的库 | 活租约与尚有预算的阶段可继续，51 条违规给出总数 51 并最多展示 50 个样本 | `sqlite_deep_scan_compares_lease_instants_across_utc_offsets`, `i9_publish_violation_exhausted_stage_state`, `deep_scan_reports_all_violations_and_at_most_fifty_samples` |
| J-31 | reindex | 全部 | 使用全局或子命令 dry-run 预览会改变状态的 abort | 退出 2 并指出冲突，拒绝先于配置、日志与存储初始化 | `reindex_abort_with_dry_run_is_rejected_before_opening_storage`, `configuration_failure_then_correction_has_actionable_feedback` |
| J-32 | publish | 全部 | 变更发布时区后省略日期，或输入无效时区；恢复时重新检查冻结文章的源时间 | 根据有效时区生成报告日期，未知时区拒绝；settle 与新选稿按同一闭区间判断 | `publish_default_date_uses_the_effective_timezone_and_rejects_unknown_zones`, `settle_uses_the_exact_source_instant_of_the_frozen_article` |
| J-33 | ingest | 全部 | 同一批次上限下分别制造确有余项、恰好耗尽、显式跳过与可重试故障，亦通过 run 调用 | 摘要区分领取量、实际批次、触及上限与推迟重试；数据库状态验证是否有余项 | `extract::extract_budget_reports_observed_work_for_ingest_and_run`, `extract::extract_reports_a_deferred_retry_without_claiming_it_again` |
| J-34 | ingest | 全部 | 两批中各有慢文章，其他槽空闲；另给本轮批次上限 | 租约有余量时后批文章能在慢请求完成前开工，并发、领取总数和批数仍受限，未领取条目可在下一轮处理 | `extract_refills_idle_slot_within_lease_without_exceeding_batch_cap`, `a_new_batch_waits_if_an_extra_wave_would_exceed_the_lease`, `empty_or_failed_overlap_claim_drains_inflight_success` |
| J-35 | ingest | 全部 | 服务器只发超限响应头，或传输压缩后的文章 | 已知过大的正文无须等到请求超时；gzip 以解码后的大小为限，恰好达到限值的正文保留 | `rejects_known_oversize_without_waiting_for_body`, `gzip_limit_applies_to_the_decoded_body_in_both_directions`, `body_at_limit_is_preserved_exactly` |
| J-36 | migrate run | 全部 | 指定配置、数据库和日志格式；在监听地址无效或已占用时迁移。先 ingest，再用同库 run 重读旧条目、发现新条目，在慢请求进行中抓取指标 | stdout 保持单份成功 JSON，stderr 指出不可用地址，指定库完成迁移；可从日志取得实际端口，未知路径返回 404。发现、入库、去重、领取、已完成和冷却逐项对照当轮回执与持久状态，两次命令分别计数 | `operator_flags_keep_the_migration_receipt_separate_from_logs`, `metrics_bind::metrics_bind_reports_ephemeral_listener_and_serves_until_ingest_exits`, `metrics_bind::occupied_metrics_address_reports_the_address_and_preserves_migration`, `metrics_bind::ingest_and_run_report_live_feed_and_extract_progress` |
| J-37 | publish | 全部 | 同日留下一份普通记录与一份强制记录。在后者冻结后中断，改板块显示名、报告模板及路径，再按 ID 续跑；写文件前再中断一次。对缺历史凭据的记录、互斥参数和已完成记录重复操作 | 错误回执点名失败阶段；恢复使用原 ID、规则版本、路径和冻结字节，文章完成发布，同日普通记录保持待处理。按 ID 重建输出与磁盘逐字节相等，取走文件后重复续跑仍只返回历史回执。原路径已被后来的日报占用时，指出占用记录，较新文件及旧记录预算保留。旧行给出带 ID 的拒绝原因，保留文章归属；远端只读核对固定提交与路径历史，有凭据时补回执，缺失或歧义不重发；冲突参数退出 2 且不创建库 | `resume_publish::exact_resume_keeps_the_forced_snapshot_bytes_path_and_receipt`, `resume_publish::exact_resume_rejects_conflicting_options_before_opening_storage`, `resume::exact_resume_accepts_only_the_pinned_head_or_history_and_never_writes`, `resume::exact_resume_refuses_unproven_remote_writes_without_spending_or_releasing_articles`, `exact_resume_delivers_the_sealed_remote_report_once_and_returns_its_receipt_on_repeat`, `ambiguity_appearing_after_exact_preflight_prevents_the_remote_send` |

## 系统边界与单跑入口

| 用户行为 | 重跑入口 | 观察点 |
|---|---|---|
| 使用发版二进制查看版本，初始化库、执行只读导出、触发部分失败 | `cargo acceptance run --lane sqlite --lane release` | 在独立工作目录运行 release binary，断言退出码与 stdout。发布版本、镜像默认版本和 release notes 由独立步骤检查。 |
| PostgreSQL 部署、升级与故障恢复 | 对一次性数据库执行 `cargo acceptance run --lane postgres` | 在 PG16 重跑存储合约、并发事务、回滚及保留行为，再用同一 release CLI 做 migrate run/check。 |
| 容器计划任务 | `cargo acceptance run --lane docker` | runtime/debug 可启动，真实 supercronic 执行命令，错误输出可在日志中定位。详细的文件模式、Compose 与环境变量验收见[调度用例](../acceptance-cases/commands/scheduler.md)。 |
| 发布镜像和 Release，或重试已存在的版本 | `cargo acceptance run --lane static --lane release` | 使用假 registry 和假 GitHub 校验创建、重试和别名提升。本地业务旅程的 feed、模型和 GitHub 替身均不提供生产服务可用性的证明。 |

基本回归以 SQLite、临时目录和环回服务运行。线上提供方凭据、用户实际的定时配置、发行版部署和生产流量由相应环境采证。PG、Docker 或 release lane 未执行时，其结果不能由 J 行推断。

## 命令与公开参数对应的旅程

根命令参数写在子命令之前。其余参数写在表中的命令之后，例如 `-n reindex --target categories` 和 `reindex --target categories --dry-run` 分别读取根命令和 reindex 的开关。CI 分位置核对正式长短选项与帮助中可见的别名，自动生成的 help、version 及隐藏兼容名除外。没有本地选项的命令仍受上方命令清单约束。

| 参数位置 | 公开拼写 | 对应旅程 | 已核验行为和边界 |
|---|---|---|---|
| 根命令 | `-c` `--config-dir` `--db-path` | J-36, J-06 | 非默认配置目录和数据库文件可用于迁移，默认路径不产生数据库；Unix 可对照文件身份。 |
| 根命令 | `-o` `--output-format` | J-36, J-13 | 日志与单文档 JSON 分流，pretty 重建输出可直接用作 Markdown。 |
| 根命令 | `--log-level` `--log-format` `--log-file` | J-36, J-31 | 逐条解析轮转文件中的 JSON；相同迁移在 debug 级别有 DEBUG 事件，error 级别过滤掉它；错误调用在建日志前退出。 |
| 根命令 | `--metrics-bind` | J-36 | 在运行中的进程查询发现、入库、领取和结局计数；临时端口可访问，未知路径返回 404，地址无效或已占用时仍可完成迁移。 |
| 根命令 | `-n` `--dry-run` | J-15, J-31 | 只读导出可运行，与 abort 混用时给出参数错误。 |
| 根命令 | `-C` `--category` | J-15, J-21, J-26 | 分类限定导出、审计、修复；无效分类不能开库。 |
| 根命令 | `--timezone` | J-32 | 有效时区决定当日日期；无效值拒绝。 |
| migrate run | `--accept-legacy-holds` | J-53, J-54, J-57, J-58 | 升级前核对全库风险数，数量不匹配时不执行迁移。 |
| migrate retire-legacy | `--task-id` `--prompt-version` `--confirm` | J-69, J-70 | 限定任务和版本，未确认或证据不符时拒绝。 |
| ingest | `--skip-fetch` `--batch-size` `--max-batches` | J-33 | 临时库实测跳过和单批上限，对照实际余项与两种格式。 |
| ai-run | `--model` `--batch-size` `--max-batches` | J-11, J-53, J-54, J-55, J-56 | 两篇文章、每轮一批一条，前两轮各完成一条，第三轮零条；替身仅接受用户指定模型。非法批量在开库前指出错误。 |
| run | `--ingest-batch-size` `--max-batches` | J-13, J-33 | 整条命令执行提取时，JSON 与 pretty 给出实际有效的一批一条预算。 |
| run | `--ai-batch-size` `--publish-date` | J-13, J-11 | 显式单条 AI 批量可完成分析，越界大小被拒绝；显式日期进入发布回执并可据此重建。 |
| decision-run | `--max-requests` `--window-hours` | J-16 | 越界覆盖值在开库前退出 2 并指出参数；对同一篇两小时前文章，命令行的 1 小时窗口没有请求和记录，改为 3 小时后发出一次请求并存下一条答案，回执采用显式请求预算。 |
| publish | `--date` `--local-only` | J-17, J-18 | 本地日报的选稿时间与文件错误可见，显式日期与按记录发布冲突。 |
| publish | `--force` `--from-record` | J-18 | 强制新版本保留原规则；按记录取日期与分类，互斥组合拒绝。 |
| publish | `--resume-record` | J-37 | 按原 ID 续跑；已完成时回显原回执，旧行缺证据时保留文章归属，不能在续跑时切换日期、分类、时区、发布模式或规则版本。 |
| publish-all | `--date` `--local-only` `--force` | J-19 | 本地全分类发布返回指定日期；再次强制发布得到更大的渲染版本，无远端提交。 |
| publish-audit | `--found` `--absent` | J-21 | 列出证据后按显式确认处理，确认缺失后恢复可重发状态。 |
| publish-audit | `--path` `--target` `--commit` | J-21 | CLI 校验组合；受控远端分别验证登记路径、显式目标及指定历史提交。 |
| doctor | `--deep` | J-08, J-30, J-59 | 扫描健康与异常库，列出违反的约束、总数及有限样本。 |
| replay | `--kind` `--key` `--id` `--diff` | J-24, J-29 | 按类型和标识复查留档；HTML 可比对，其他两种明确提示，缺失时给出原因。 |
| backfill | `--target` `--date-from` `--date-to` `--include-legacy-discovered` | J-25, J-26, J-45, J-46, J-47, J-48 | 在指定日期窗内找出该分类失败或合格旧条目，跨 target 参数冲突明确拒绝。 |
| backfill | `--batch-size` `--prompt-version-tag` `--prompt-version-description` `--model` | J-26, J-49, J-50, J-51, J-52 | AI 分页覆盖所有文章，覆盖值传入运行时选项，补跑产生新版本、重复补跑去重。 |
| backfill | `--rescreened-only` | J-60, J-66 | 只放行仍有强制拦截记录且没有 AI 任务的未发布文章。 |
| backfill | `--repair-publish-skipped` | J-26, J-47, J-48 | 按当前分类阈值修复，核对任务数不增加。 |
| rebuild-report | `--date` `--output` | J-23 | 按分类和日期选择已有快照，实际写出指定副本，核对字节且原件仍待恢复。 |
| rebuild-report | `--publish-id` `--to-registered-path` | J-23 | 按 ID 预览或写回原登记位置，写回失败给出错误。 |
| reindex | `--target` `--batch-size` `--dry-run` | J-27, J-31 | 三种预演不改库；单条索引批量能逐页处理所有行并保存最后检查点。 |
| reindex | `--abort` | J-28, J-31 | 中止、重复中止与查无作业的反馈有别，禁止使用 dry-run 中止。 |
| recent-entries | `--discovered-after` `--published-after` `--limit` | J-15 | 只读筛选发现时间，发布时间可选且含边界；越界条数被拒绝，导出保留行数限制。 |
