# AC-P-02: 正文提取流水线

## 功能描述

从 `FeedEntry` 抓详情页 HTML，经 `ContentStrategy` 策略链（Readability → SummaryFallback）
抽取正文，写入 `articles`；命中**第三层 content_hash 去重**则跳过；写入前 HTML 原文按
retention policy 留档为 `raw_artifacts.kind='html_payload'`。

面向场景：`ingest` 之后的 `extract` 阶段，或 `run` 子命令的第二段。

## 验收标准

### 命中条件（success path）

- 抓取成功 + Readability 抽出正文 → 写 `articles`，state=`Persisted`
- 非 UTF-8 页面（BOM / `Content-Type` charset / `<meta>` 声明）先解码再提取；未声明且非 UTF-8 → `ParseFailed`
- 同 content_hash 已存在 → 跳过插入，FeedEntry → `DedupSkipped`（第三层去重）；若该 article 源自本条目
  （上次尝试在 release 前中断），FeedEntry → `Persisted`，不算去重
- article 写入与 entry 推进同一事务提交；lease 落空时回滚，不留孤儿 article
- Readability 失败但 summary 非空 → SummaryFallback 兜底写入，state=`FallbackPersisted`
- 抓取**永久失败**（4xx/too_large/invalid_url）但 summary 非空 → SummaryFallback
  兜底写入（无 html artifact），state=`FallbackPersisted`（W18，[../../plan/17-extract-fetch-fallback.md](../../plan/17-extract-fetch-fallback.md)）
- HTML 留档在策略调用**之前**完成（保证 replay-html 可重放真实输入）
- `--max-batches N` 限批生效；`--max-batches 0` 等于不限直到队列消尽
- 两条可领取记录、每批一条且上限一批时，首次提取后数据库仍有一条 pending，第二次恰好完成最后一条。两次 JSON 都报告领取 1、处理 1 批、触及预算；pretty 提示剩余量未知。再次执行才观察到领取 0 且未触及预算。显式 `--skip-fetch` 单独报告跳过。
- 429 的冷却已写回时，这一轮报告 `retries_deferred=1`；冷却内再次运行仍有 `pending_fetch`，但领取及新推迟的数目均为 0，无重复请求。

### 失败条件（failure path）

- 5xx / 429 / 超时且重试预算未尽 → 状态保持 `PendingFetch`，lease 释放、写入 `next_attempt_at`
  冷却；冷却截止前不被 claim，之后的 run 可重试（**即使 summary 可用也不提前降级**，W18）
- 5xx / 超时发生在预算内最后一次尝试（`attempt_count == max_attempts`）→ 直接转 `Failed`
- retryable 失败不终止本 run：同 run 内继续领取其他可领取行，直到队列为空或达到
  `max_batches`；本 run 失败过的行不会被本 run 再次领取（含 lease 被并发 run reclaim 导致
  release 落空的情形），而 run 期间才到期、本 run 未尝试过的行可以被领取
- 只剩冷却中的行 → claim 为空，run 立即结束（不空转）
- 4xx 且 summary 为空 → state=`Failed`，不计入下一轮 claim
- article 写入或摘要回读遇到可重试存储错误 → 走 retryable 冷却 release（预算内回 `PendingFetch`，
  最后一次尝试折叠 `Failed`），`last_error_kind` 为真实存储错误；不可重试存储错误 → `Failed`
- 策略链 + fallback 都失败 → state=`Failed`，artifact 仍保留（按 policy）
- content_hash 在 articles 表已存在但 link 不同 → repo 层报 `ArticleConflict`（用 `dedup_tests::articles_content_hash_duplicate_is_conflict` 兜底）

## 测试覆盖

| 测试名 | 路径 | 覆盖标准 |
|---|---|---|
| `rejects_known_oversize_without_waiting_for_body` | `crates/extractor/tests/fetcher_tests.rs` | 服务声明正文长 1,000,000 字节且暂不发正文，配置上限 1024 字节时从响应头即可报 TooLarge |
| `gzip_limit_applies_to_the_decoded_body_in_both_directions` | 同上 | 对 gzip 按解压后的正文计限额，压缩封装较大但解压为 1 字节的正文可通过，解压到 100 字节超过测试上限时拒绝 |
| `extract::extract_budget_reports_observed_work_for_ingest_and_run` | `tests/user_journeys/extract.rs` | 真实 CLI 与环回 feed，两种输出分别检查 skip、留有一条、恰好处理完、空领取，随后用只读导出核对每条记录状态 |
| `extract::extract_reports_a_deferred_retry_without_claiming_it_again` | 同上 | 两种输出检查本轮 429 成功回队、下一轮暂不可领，核对原行仍 pending 及真实 HTTP 请求次数 |
| `extract_persists_new_article_on_success` | `crates/runtime/tests/extract_tests.rs` | Readability happy |
| `extract_dedup_skipped_when_content_hash_matches_existing_article` | 同上 | 第三层去重 |
| `extract_falls_back_to_summary_when_strategy_chain_fails` | 同上 | SummaryFallback 兜底 |
| `extract_marks_failed_when_strategy_and_fallback_both_fail` | 同上 | 全失败路径 |
| `extract_releases_retryable_on_5xx` | 同上 | 5xx 可重试 |
| `extract_marks_failed_on_4xx` | 同上 | 4xx 永久失败 |
| `extract_fetch_403_with_summary_persists_fallback` | 同上 | W18 抓取失败兜底 |
| `extract_fetch_403_without_summary_fails_permanent` | 同上 | W18 无摘要仍 Failed |
| `extract_fetch_5xx_with_summary_stays_retryable` | 同上 | W18 可重试不降级 |
| `extract_fetch_429_with_summary_stays_retryable` | 同上 | 429 可重试、不降级（plan/17 §7） |
| `cross_host_redirect_sends_no_referer` | `crates/extractor/tests/fetcher_tests.rs` | R2-S11 重定向不带 Referer |
| `extract_429_cooldown_honours_retry_after` | `crates/runtime/tests/extract_tests.rs` | R2-S10 冷却 = max(释放 + 退避, retry_at) |
| `extract_429_deadline_does_not_move_with_a_delayed_release` | 同上 | R3E-S10 retry_at 收包时确定，延迟释放不平移 |
| `retry_after_seconds_on_429_are_kept` / `retry_after_http_date_on_429_is_kept_as_that_instant` / `missing_or_invalid_retry_after_on_429_is_none` | `crates/extractor/tests/fetcher_tests.rs` | 超限的 429 错误正文仍按限流处理；R2-S10 / R3E-S10 Retry-After 解析为绝对时刻 |
| `retry_after_of_48_hours_is_capped_one_day_after_receipt` | 同上 | R3E-S10 上限 = 收包时刻 + 1 天 |
| `status_classification_retries_429_and_5xx_only` | `crates/extractor/src/error.rs`、`crates/feed/src/error.rs`（单元测试） | 仅 429 / 5xx 可重试；403/404/408 不变 |
| `transient_article_insert_failure_is_retried_with_cooldown` | `crates/runtime/tests/extract_storage_failure_tests.rs` | 瞬时写入失败回队 + 冷却 |
| `transient_article_insert_failure_on_last_attempt_folds_to_failed` | 同上 | 最后一次尝试折叠 failed |
| `non_retryable_article_insert_failure_is_permanent` | 同上 | 不可重试存储错误终态 |
| `transient_summary_read_failure_after_403_is_not_terminal` | 同上 | 摘要回读瞬时失败不终态（抓取 403） |
| `transient_summary_read_failure_after_parse_failure_is_not_terminal` | 同上 | 摘要回读瞬时失败不终态（解析失败） |
| `permanent_release_that_misses_reports_lease_lost_without_event` | `crates/runtime/tests/extract_tests.rs` | 永久 release 落空报 LeaseLost、无事件 |
| `success_release_that_misses_reports_lease_lost` | 同上 | 成功 release 落空不报 Persisted |
| `failed_permanent_release_reports_release_failed` | `crates/runtime/tests/extract_storage_failure_tests.rs` | release 报错为 ReleaseFailed + storage_failed |
| `extract_storage_failures_fail_the_run_but_lost_leases_do_not` | `crates/cli/src/commands/ingest.rs`（单元测试） | extract 存储失败进入退出码 |
| `category_scoped_extract_leaves_other_category_backlog_untouched` | `crates/runtime/tests/extract_tests.rs` | `ingest -C` 不碰其他分类积压 |
| `claim_is_scoped_to_category_and_active_sources` | `crates/storage/tests/feed_entry_claim_scope_tests.rs` | 分类 + active 源过滤（SQLite） |
| `unscoped_claim_method_keeps_its_contract` | 同上 | 无分类 claim 仍排除归档源 |
| `pg_claim_is_scoped_to_category_and_active_sources` | `crates/storage/tests/feed_entry_pg_tests.rs` | 同上（PG，需 docker） |
| `extract_batch_over_the_lease_is_shrunk_not_rejected` | `crates/cli/tests/ingest_cmd_tests.rs` | 批次可能超出 lease → 本次缩到能放进 lease 的整波数并 WARN，不拒绝启动 |
| `the_shrunk_extract_batch_is_the_one_claimed` | `crates/cli/tests/ingest_cmd_tests.rs` | R2-S9 实际按缩小后的批领取 |
| `extract_is_skipped_with_an_error_when_no_wave_fits_the_lease` | 同上 | R2-S9 一波都放不下 → 跳过 extract 并退出 1 |
| `over_budget_batches_shrink_to_whole_waves_that_fit_the_lease` | `crates/runtime/src/flows/extract.rs` | 缩批算术：300 s lease + 默认 50/5/30 → 40；一波都放不下 → 一波 |
| `lease_budget_counts_waves_times_timeout_plus_margin` | `crates/runtime/src/flows/extract.rs`（单元测试） | 预算公式 |
| `retry_that_finds_its_own_article_is_persisted_not_dedup` | `crates/runtime/tests/extract_tests.rs` | 自命中记 persisted |
| `new_article_and_entry_advance_commit_together` | `crates/storage/tests/article_entry_persist_tests.rs` | 同事务提交（SQLite） |
| `lost_lease_rolls_back_the_article_insert` | 同上 | lease 落空回滚 article |
| `own_article_from_an_earlier_attempt_counts_as_persisted_not_dedup` | 同上 | 自命中 |
| `retry_with_a_changed_body_reuses_the_article_the_entry_owns` | `crates/storage/tests/article_entry_persist_tests.rs` | R2-S6 复用已拥有 article |
| `recovery_takes_the_entry_state_from_the_stored_article` | 同上 | R2-S6 状态按已存 article |
| `an_entry_owning_several_articles_is_reported_not_guessed` | 同上 | R2-S6 歧义显式报告 |
| `another_entrys_article_is_a_dedup` | 同上 | 他人 article 仍去重 |
| `fallback_flag_selects_fallback_persisted` | 同上 | fallback 终态 |
| `recovered_fallback_article_is_reported_as_fallback_persisted` / `recovered_full_article_is_reported_as_persisted` | `crates/runtime/tests/extract_tests.rs` | R3E-S6 运行摘要按实际落库状态计数（两个方向） |
| `pg_persist_for_entry_is_atomic_and_recognises_own_article` | `crates/storage/tests/article_pg_tests.rs` | 同上（PG，需 docker） |
| `both_write_paths_stamp_the_assembled_extractor_version` | `crates/runtime/tests/extract_tests.rs` | 两条写入路径写装配的 extractor 版本 |
| `extractor_version_resolves_to_an_extractor_kind_row` | `crates/cli/tests/context_factory_tests.rs` | 装配期解析 `kind='extractor'` 行，幂等 |
| `extract_writes_html_artifact_before_strategy` | 同上 | artifact 顺序 |
| `max_batches_caps_loop_and_reports_reached_flag` | 同上 | 限批生效 |
| `max_batches_zero_means_unlimited_until_queue_drained` | 同上 | 0 = 不限 |
| `timeout_on_first_entry_does_not_block_later_healthy_entry` | 同上 | 超时不阻断后续条目；同 run 不重领 |
| `extract_refills_idle_slot_within_lease_without_exceeding_batch_cap` | `crates/runtime/tests/extract_tests.rs` | 两槽、每批两条、两批上限，租约恰好够两波。首条由信号阻塞，第二批在空槽里相继处理两条同正文记录。释放首条后共两条写入、两条去重。首条引用由第二批先写入的文章，第五条仍待抓 |
| `a_new_batch_waits_if_an_extra_wave_would_exceed_the_lease` | `crates/runtime/tests/extract_storage_failure_tests.rs` | 19 秒租约放不下两波各 10 秒的工作，后批等前批完成。三条成功，未发生提前领取 |
| `empty_or_failed_overlap_claim_drains_inflight_success` | `crates/runtime/tests/extract_storage_failure_tests.rs` | 早领为空与注入领取存储错误分别执行；之前领取的一条都完成并持久化。仅存储错误分支报告 claim_error |
| `cooling_entry_is_skipped_until_deadline_then_retried_by_later_run` | `crates/runtime/tests/extract_tests.rs` | 截止前跳过、之后重试 |
| `queue_of_only_cooling_entries_exits_without_spinning` | 同上 | 只剩冷却行不空转 |
| `max_batches_still_caps_a_run_with_retryable_failures` | 同上 | 限批在 retryable 下仍生效 |
| `oldest_first_backlog_still_starves_fresh_entries_under_cap` | 同上 | 已知限制：旧积压可挤占新条目 |
| `entry_whose_lease_was_reclaimed_is_not_claimed_again_in_the_same_run` | `crates/runtime/tests/extract_tests.rs` | release 落空也不同 run 重领 |
| `entry_due_mid_run_is_claimed_but_entry_failed_this_run_is_not` | 同上 | 到期按每次 claim 判断；失败行同 run 排除 |
| `cooldown_is_measured_from_the_release_not_from_the_fetch` | 同上 | 冷却从 release 起算 |
| `release_deadline_is_never_early_and_always_parseable` | `crates/storage/tests/feed_entry_retry_cooldown_tests.rs` | 亚毫秒与 `+15:00` 偏移 |
| `retryable_release_sets_deadline_and_claim_honours_it` | `crates/storage/tests/feed_entry_retry_cooldown_tests.rs` | cutoff 规则（SQLite） |
| `cooldown_compares_instants_not_text` | 同上 | 亚秒 / 时区偏移按时刻比较 |
| `excluded_ids_are_not_claimed` | 同上 | 本 run 已领取 id 排除 |
| `pg_retry_cooldown_is_honoured_by_claim` | `crates/storage/tests/feed_entry_pg_tests.rs` | cutoff 规则（PG，需 docker） |
| `readability_extracts_simple_article` | `crates/extractor/tests/strategy_tests.rs` | 策略层 happy |
| `readability_returns_content_too_short_for_short_article` | 同上 | 太短拒收 |
| `readability_returns_parse_failed_for_no_content` | 同上 | 无正文 |
| `gbk_page_declared_by_header_is_decoded_before_readability` | `crates/runtime/tests/extract_tests.rs` | 先解码再提取，artifact 保留原始字节 |
| `gbk_page_declared_only_by_the_content_type_header_decodes` | `crates/extractor/tests/charset_tests.rs` | 仅响应头声明 GBK |
| `gbk_page_declared_only_by_meta_decodes` | 同上 | 仅 `<meta>` 声明 |
| `http_equiv_big5_and_shift_jis_pages_decode` | 同上 | Big5 / Shift_JIS |
| `undeclared_invalid_utf8_still_fails_without_guessing` | 同上 | 未声明的非 UTF-8 仍 `ParseFailed` |
| `declared_charset_with_malformed_bytes_is_rejected_not_replaced` | 同上 | 严格解码，不插替换字符 |
| `readability_grades_a_2340_char_chinese_article_high` | 同上 | 中文长文按 CJK 计词为 High |
| `content_too_short_reports_characters_not_bytes` | 同上 | `ContentTooShort.chars` 为字符数 |
| `summary_fallback_counts_cjk_words` | 同上 | fallback 字数同一规则 |
| `cjk_boundaries_around_medium_and_high` | `crates/extractor/src/strategy.rs`（单元测试） | 199/200、599/600 汉字边界 |
| `mixed_text_counts_latin_runs_and_halves_cjk` | 同上 | 中英混排、假名、谚文 |
| `non_cjk_text_counts_like_split_whitespace` | 同上 | 非 CJK 文本计数不变 |
| `summary_fallback_uses_summary_raw_when_present` | 同上 | fallback 策略 |
| `summary_fallback_returns_none_when_summary_empty_or_only_html_tags` | 同上 | fallback 边界 |
| `articles_content_hash_duplicate_is_conflict` | `crates/storage/tests/dedup_tests.rs` | repo 层冲突 |

从真实 CLI 观测尚未完成的领取，核对一轮内的成功成文和限流冷却，以及下一轮仍未到期的行。观测点与可执行测试见[用户旅程 J-36](../../operations/user-journeys.md)。

## 当前状态

`passing`

## 相关文档

- 设计：[../../plan/02-extract.md](../../plan/02-extract.md)
- 状态机：[../../plan/08-state-machines.md](../../plan/08-state-machines.md)（FeedEntryState / ArticleState）
- 回放：[../../plan/10-replay-and-backfill.md](../../plan/10-replay-and-backfill.md) §replay-html
- 留档：[../../plan/05-storage.md](../../plan/05-storage.md) §raw_artifacts
