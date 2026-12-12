# AC-P-01: Feed Ingest 流水线

## 功能描述

按 `categories/*.toml` 配置的 `[[sources]]` 抓取 RSS / Atom / JSON Feed / RSSHub feed，
经条件请求（`If-Modified-Since` / `If-None-Match`）后解析为 `FeedEntry`，
经数据库原子 UID / canonical `link_hash` 去重后入库；失败 / 5xx 进入重试预算。

面向场景：定时（外挂 cron）触发 `ingest` 子命令，或 `run` 子命令的第一段。

## 验收标准

### 命中条件（success path）

- 单 source 200 返回全新条目时，发现窗口内、恰在下界和未知发布时间的条目进入 `feed_entries`，初态为 `PendingFetch`。窗口为 0 或省略时历史稿同样入库。
- 启用窗口后逐轮核对发现数、跳过数、入库数、数据库行和实际 HTTP 请求头。适度放宽且旧稿仍在窗外时复用 304。放宽到可以补稿时，来源错误返回 304 会记失败；重试成功后补回旧稿，下一轮恢复条件请求。缩窄窗口后原有行继续可查。
- 单 source 304 Not Modified → 不插入任何 entry，feed_source `last_etag` / `last_modified` 不变
- link_hash 在同 source 内 / 跨 source 命中已存在 entry → 去重跳过，发 `entry_dedup_skipped` 事件
- 同一源多次返回 200，混合 UID 与链接重复时，本轮只记一条聚合事件。完整 JSON 和截断预览均按脱敏后的字节核对。条目写入中途报错时，数据库与回执保留错误前的新增、去重和发现计数。
- uid 命中已存在 entry → 同上
- 多 source 并发受 `[http].concurrent_feeds` 限制
- `feed_sources` 行在 ingest 起手会从当前 config 同步 enabled / kind / priority（已存在 source 也会被更新）
- bootstrap：首次 ingest 会把 active `config` kind rule_version_id 写入 `feed_sources.config_rule_version_id`
- 字符集按 RFC 7303 §3.2：BOM → 响应 `Content-Type` 的 `charset` → XML 声明 → UTF-8；无 BOM、无声明、只由 header 声明 GBK 的源
  标题与摘要解码正确，`feed_payload` artifact 的 `content_encoding` 记 `charset=GBK`（DR-S5）
- 误标例外：header 为 ISO-8859-1 / windows-1252 / US-ASCII、声明为 UTF-8、正文为含非 ASCII 的合法 UTF-8 时按 UTF-8 读；
  任一条件不满足仍按 header（DR-S5）
- JSON Feed 不受 header charset 影响，一律按 UTF-8 解析（DR-S5b）：误标 Latin-1 的非 ASCII 标题仍正确

### 失败条件（failure path）

- 单 source 5xx → state=`Failed`，发 `source_fetch_failed` 事件，受 `[retry].feed_entry_max_attempts` 限制
- 解析失败 → artifact 保留（按 retention policy），entry / source 标记失败
- ingest 任一 entry 持久化失败 → source 标记 `Failed`、发 `source_persist_failed`；不得继续写 `last_success_at`
- SQLite 触发器或 PostgreSQL 附加索引发生唯一约束冲突时，保留旧 ETag，停止该源后续写入并返回存储失败。修复约束后重跑，应以旧 ETag 重取该响应，补齐遗漏文章，再推进 ETag。
- ingest 整体永不静默吞错；任何业务表写入失败必须进入显式 source failure / `RuntimeError` 路径（详见 [../../plan/11-error-and-recovery.md](../../plan/11-error-and-recovery.md)）

## 测试覆盖

| 测试名 | 路径 | 覆盖标准 |
|---|---|---|
| `single_source_200_inserts_all_entries` | `crates/runtime/tests/ingest_tests.rs` | 200 happy path |
| `single_source_304_marks_not_modified_no_entries` | 同上 | 304 短路 |
| `existing_source_is_synced_from_current_config_before_fetch` | 同上 | source 配置同步 |
| `single_source_5xx_marks_failed_writes_event` | 同上 | 5xx 失败路径 |
| `link_hash_dup_skipped_aggregated_event` | 同上 | 第二层 link 去重 |
| `uid_dup_skipped_aggregated_event` | 同上 | 第一层 UID 去重 |
| `failed_feed_write_keeps_its_validator_and_retry_drains_the_backlog`、`pg_failed_feed_write_keeps_its_validator_and_retry_drains_the_backlog` | `tests/user_journeys/ingest_dedup.rs` | J-39 和 J-40 分别启动 SQLite 与 PostgreSQL 的真实 CLI，三次抓取核对持久化前缀、条件请求、四篇正文和故障恢复回执 |
| `source_writer_amortizes_checkouts_and_yields_large_feeds` | `crates/storage/tests/feed_entry_dedup_atomicity_tests.rs` | SQLite 单连接池统计 193 次写入的实际领取次数，同时约束逐条领取和长期占用 |
| `repeated_http_200_amortizes_pool_checkouts_through_the_ingest_flow` | `crates/runtime/tests/ingest_tests.rs` | 真实 ingest 编排、来源更新和事件共用单连接。已知来源从 1 条增至 193 条重复时检查领取次数增量，能拦住运行时绕开写入器 |
| `old_source_articles_enter_extraction_and_remain_available_for_a_later_report` | `tests/user_journeys/extract.rs` | J-41 验证历史稿消耗抽取名额，核对日报时间窗与关闭时间窗后的补发内容 |
| `ingest_dedup::repeated_feeds_preserve_audit_bytes_counts_and_partial_failure` | `tests/user_journeys/ingest_dedup.rs` | J-38 从真实 CLI 连续抓取，检查退出码、错误类型、运行事件、可见预览和已持久化的条目 |
| `accumulating_duplicate_evidence_keeps_bounded_storage_and_exact_redacted_length`、`event_context_preserves_exact_cutoffs_and_split_unicode` | `crates/runtime/src/events/context.rs` | 累积一万条证据，前缀容量固定、总长度准确，4096 字节上下的完整 JSON 或 UTF-8 预览逐字节等价 |
| `parse_failure_keeps_artifact_marks_failed` | 同上 | 解析失败 + artifact |
| `not_modified_without_validators_keeps_them_for_the_next_request` | `crates/runtime/tests/ingest_tests.rs` | 304 无验证器保留旧值，下次仍条件请求 |
| `widening_discovery_recovers_history_without_losing_conditional_requests`、`pg_widening_discovery_recovers_history_without_losing_conditional_requests` | `tests/user_journeys/ingest_window.rs` | 真实 SQLite、PG16 和环回 feed，七轮请求核对重启后的回执、条件头和实际可见条目 |
| `stale_config_sync_preserves_the_latest_representation_and_upgrade_keeps_history_retryable` | `crates/storage/tests/feed_source_update_tests.rs` | 旧配置快照与新抓取证据交错、端点变更、迁移降级再升级 |
| `a_response_for_a_moved_endpoint_is_stale_not_recorded` | 同上 | R2-S12 端点变更后的旧响应记为过期 |
| `a_failure_for_a_moved_endpoint_is_stale_not_recorded` | 同上 | R3E-S12 端点变更后旧端点的失败也记为过期 |
| `write_backs_for_a_moved_endpoint_match_no_row` | `crates/storage/tests/feed_source_update_tests.rs` | R2-S12 三种写回按端点保护 |
| `not_modified_update_keeps_validators_the_304_omits` | `crates/storage/tests/feed_source_update_tests.rs` | COALESCE 写回（SQLite）；200 仍替换 |
| `pg_not_modified_update_keeps_validators_the_304_omits` | `crates/storage/tests/feed_source_pg_tests.rs` | 同上（PG，需 docker） |
| `source_success_writeback_matching_no_row_is_a_storage_failure` | `crates/runtime/tests/ingest_tests.rs` | 成功 / 304 写回 0 行 = 存储失败 |
| `source_failure_writeback_matching_no_row_is_a_storage_failure` | 同上 | 失败记录写回 0 行 = 存储失败 |
| `unreadable_upserted_source_fails_that_source_without_panicking` | 同上 | upsert 后回读不到行不 panic |
| `atom_prefers_alternate_link_over_self_and_enclosure` | `crates/feed/src/parser.rs`（单元测试） | Atom 取 alternate 文章链接 |
| `cross_host_redirect_does_not_leak_rsshub_key_via_referer` | `crates/feed/tests/fetcher_tests.rs` | 跨主机重定向不经 Referer 泄漏 RSSHub key |
| `multi_source_concurrent_within_limit` | 同上 | 并发上限 |
| `ingest_bootstrap_writes_config_kind_id_into_feed_sources_config_version` | 同上 | bootstrap rule 绑定 |
| `ingest_cmd_with_mock_feed_succeeds` | `crates/cli/tests/ingest_cmd_tests.rs` | CLI 入口 e2e |
| `ingest_cmd_with_failing_feed_records_error` | 同上 | CLI 失败路径 |
| `feed_entry_persist_error_marks_source_failed` | `crates/runtime/tests/ingest_tests.rs` | entry DB error 显式 source failure，不伪报 success |
| `concurrent_cross_source_link_insert_has_one_canonical_winner` | `crates/storage/tests/feed_entry_dedup_atomicity_tests.rs` | SQLite 跨源并发只产生一个 canonical winner |
| `insert_deduplicated_propagates_non_unique_errors` | 同上 | 非 unique error 不误分类为 link duplicate |
| `migration_0004_preserves_duplicates_and_marks_deterministic_shadow` | 同上 | 存量重复行保留 + deterministic shadow backfill |
| `pg_concurrent_cross_source_link_insert_has_one_canonical_winner` | `crates/storage/tests/feed_entry_pg_tests.rs` | PostgreSQL unique constraint 并发裁决 |
| `chained_link_hash_moves_promote_remaining_shadow` | `crates/storage/tests/w9c_storage_tests.rs` | collision chain 后 old/new groups 各恰一 canonical |
| `feed_entry_uid_unique_duplicate_returns_none` | `crates/storage/tests/dedup_tests.rs` | repo 兼容层 uid 唯一 |
| `feed_entry_link_hash_lookup_distinguishes_hit_and_miss` | 同上 | repo 层 link_hash |
| `gbk_feed_without_bom_or_declaration_decodes_by_the_header_charset`、`utf8_feed_mislabelled_latin1_with_a_utf8_declaration_reads_as_utf8`、`near_miss_*` 等 11 项 | `crates/feed/tests/charset_tests.rs` | DR-S5 header charset、与 BOM / 声明的先后、严格解码回退、wiremock 端到端 |
| `gbk_feed_decodes_by_the_response_charset_and_records_it` | `crates/runtime/tests/ingest_tests.rs` | DR-S5 ingest 解码并在 artifact 记 charset |
| `json_feed_title_stays_utf8_under_a_mislabelled_latin1_header` | 同上 | DR-S5b ingest：JSON 不转码 |
| `json_feed_stays_utf8_under_a_mislabelled_latin1_header` / `json_feed_with_a_utf8_bom_parses_and_ignores_the_header` / `detect_feed_kind_tells_json_from_xml` | `crates/feed/tests/charset_tests.rs` | DR-S5b feed 层 |

从真实 CLI 抓取 `/metrics`：同一临时库两次处理同一来源，核对发现、成功插入和去重三个不同计数。观测点与可执行测试见[用户旅程 J-36](../../operations/user-journeys.md)。

## 当前状态

`passing`

## 相关文档

- 设计：[../../plan/01-feed.md](../../plan/01-feed.md)
- 状态机：[../../plan/08-state-machines.md](../../plan/08-state-machines.md)（FeedEntryState）
- 配置：[../../plan/06-config.md](../../plan/06-config.md)（`[[sources]]` schema）
- 决策：`../../adr/0007-rsshub-secret-runtime-expansion.md`
