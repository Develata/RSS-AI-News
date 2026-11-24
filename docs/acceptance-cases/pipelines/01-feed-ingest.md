# AC-P-01: Feed Ingest 流水线

## 功能描述

按 `categories/*.toml` 配置的 `[[sources]]` 抓取 RSS / Atom / JSON Feed / RSSHub feed，
经条件请求（`If-Modified-Since` / `If-None-Match`）后解析为 `FeedEntry`，
经数据库原子 UID / canonical `link_hash` 去重后入库；失败 / 5xx 进入重试预算。

面向场景：定时（外挂 cron）触发 `ingest` 子命令，或 `run` 子命令的第一段。

## 验收标准

### 命中条件（success path）

- 单 source 200 + 全新 entries → 全量插入 `feed_entries`，state=`PendingFetch`
- 单 source 304 Not Modified → 不插入任何 entry，feed_source `last_etag` / `last_modified` 不变
- link_hash 在同 source 内 / 跨 source 命中已存在 entry → 去重跳过，发 `entry_dedup_skipped` 事件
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
- ingest 整体永不静默吞错；任何业务表写入失败必须进入显式 source failure / `RuntimeError` 路径（详见 [../../plan/11-error-and-recovery.md](../../plan/11-error-and-recovery.md)）

## 测试覆盖

| 测试名 | 路径 | 覆盖标准 |
|---|---|---|
| `single_source_200_inserts_all_entries` | `crates/runtime/tests/ingest_tests.rs` | 200 happy path |
| `single_source_304_marks_not_modified_no_entries` | 同上 | 304 短路 |
| `existing_source_is_synced_from_current_config_before_fetch` | 同上 | source 配置同步 |
| `single_source_5xx_marks_failed_writes_event` | 同上 | 5xx 失败路径 |
| `link_hash_dup_skipped_aggregated_event` | 同上 | 一层 link 去重 |
| `uid_dup_skipped_aggregated_event` | 同上 | 二层 uid 去重 |
| `parse_failure_keeps_artifact_marks_failed` | 同上 | 解析失败 + artifact |
| `not_modified_without_validators_keeps_them_for_the_next_request` | `crates/runtime/tests/ingest_tests.rs` | 304 无验证器保留旧值，下次仍条件请求 |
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

## 当前状态

`passing`

## 相关文档

- 设计：[../../plan/01-feed.md](../../plan/01-feed.md)
- 状态机：[../../plan/08-state-machines.md](../../plan/08-state-machines.md)（FeedEntryState）
- 配置：[../../plan/06-config.md](../../plan/06-config.md)（`[[sources]]` schema）
- 决策：`../../adr/0007-rsshub-secret-runtime-expansion.md`
