# 01 — Feed 抓取段

本章详解主链路第一段：从 `FeedSource` 到 `FeedEntry` 入库。

```text
FeedSource → HTTP fetch → FeedResponse → parser → FeedEntryMeta → 三层去重 → INSERT feed_entries
                                                                ↓
                                                            生成 ArticleFetchTask（移交 02 章）
```

## 1. 边界

本章覆盖：
- feed 源配置（FeedSource）
- HTTP 抓取（含条件请求）
- RSS / Atom / JSON Feed / RSSHub 解析
- 一层（UID）+ 二层（link_hash）去重
- `feed_entries` INSERT 与状态推进到 `Discovered → PendingFetch`

**不覆盖**：
- 详情页 HTML 抓取与正文提取 → [./02-extract.md](./02-extract.md)
- 第三层（content_hash）去重 → [./02-extract.md](./02-extract.md)
- AI 任务生成 → [./03-ai.md](./03-ai.md)

## 2. FeedSource 配置

`FeedSource` 来自 `categories/<key>.toml` 的 `[[sources]]` 数组。每个分类下可配置多个源。

```toml
[[sources]]
key = "openai-blog"                   # category 内唯一
display_name = "OpenAI Blog"
feed_url = "https://openai.com/blog/rss.xml"
feed_kind = "rss"                      # rss | atom | json_feed | rsshub
priority = 10                          # 排序与显示优先级
enabled = true
```

加载后写入 `feed_sources` 表，作为状态机的真相源。配置详见 [./06-config.md](./06-config.md)。

### 2.1 RSSHub 占位符

`feed_url` 可包含 `{RSSHUB}` 或 `{RSSHUB_BASE_URL}` 占位符；运行时由 `.env` 中
`RSSHUB_BASE_URL` 替换。`RSSHUB_ACCESS_KEY` 自动加为 `?key=...` 查询参数。

占位符约束：
- 配置 schema **不**接受裸 URL 中的密钥（避免持久化泄露）
- 占位符展开仅在运行时进行，**不**写回 `feed_sources.feed_url`
- feed HTTP client 关闭 `Referer`（`reqwest` 默认在重定向时把带 `?key=` 的上一跳 URL 作为 Referer 发给新主机）；
  测试 `cross_host_redirect_does_not_leak_rsshub_key_via_referer`（2026-11-21）
- 详见 [../adr/0007-rsshub-secret-runtime-expansion.md](../adr/0007-rsshub-secret-runtime-expansion.md)

## 3. HTTP 抓取

`FeedFetcher` trait 在 [`crates/feed/src/fetcher.rs`](../../crates/feed/src/fetcher.rs) 定义。
唯一生产实现是 `reqwest`-based HttpFeedFetcher，单进程共享一个 Client。

### 3.1 条件请求

若上次成功响应的覆盖范围满足本轮发现窗口，抓取会发送该响应留下的条件头。

- `If-None-Match: <etag>`
- `If-Modified-Since: <last_modified>`

条件请求返回 304 时，条目状态不变。响应带来的 `ETag` 或 `Last-Modified` 替换对应请求值，省略的头沿用本次请求发送的值。
抓取将两者与该请求的覆盖范围一起写回。即使另一个进程已经抓到新版本，这次写回的验证器与覆盖范围也来自同一份响应。
200 完整处理成功后，用新响应的验证器和覆盖范围替换整组值。放宽窗口需要补抓时省略两个条件头，处理方式见 §4.3。

端点保护（R2-S12）：200 / 304 / 失败三种写回都带上**请求发出时**的端点 `(feed_url, feed_kind)` 作为条件
（`FeedEndpoint`）。请求在途时配置把同一 source 改到另一端点（并清空验证器），旧响应的写回命中 0 行，不会把 A 的 ETag
交给 B，也不会把 B 记为抓取成功；ingest 再读一次该行，端点确实已变则记为过期响应（`error_kind = endpoint_changed`，
source 计 failed，不计存储故障）；行不存在或端点未变却未命中仍按存储完整性故障上报。三种抓取侧失败（请求出错、
非 304 无正文、解析失败）的失败写回同样按此归为 `endpoint_changed`，不报原错误类别（R3E-S12）；条目写库失败的分支
仍按存储故障上报（那是本库的错误）。**已知限制（R3E-S12，未修）**：端点核对发生在条目写入**之后**——旧端点 A 的 200
响应被判为过期前，其 entries 已按同一 `source_id` 入库，开启留档时也已覆盖同键的 `feed_payload`；B 的验证器不受影响，
但 B 之后同 UID 的条目可能被当成重复。要让“过期响应完全不落库”成立，需把端点核对与条目、留档、来源状态的提交放进同一事务。

### 3.2 超时与重试

- 单请求超时：`runtime.http_timeout_seconds`（默认 30s）
- 连接超时：5s
- TCP keep-alive：开
- 失败分类：见 [./11-error-and-recovery.md](./11-error-and-recovery.md) `FeedError`

retryable 错误：超时、5xx、429（限流，`error_kind = http_429`）、连接失败 → 状态保持，下轮重试
非 retryable：其余 4xx（含 408）、过大、解析失败 → 本次跳过（见 §8；source 不转 paused）

（2026-11-21：此前本节写"除 408 / 429"而 §8 与代码把全部 4xx 判为不可重试，二者矛盾；现统一为
仅 429 可重试，408 维持不可重试。）

### 3.3 代理与 TLS

代理由 `app.toml` 全局 `[http].proxy` 配置；TLS 通过 system CA bundle 验证（镜像内
`ca-certificates` 包必须存在，见 [./12-deployment.md](./12-deployment.md)）。

## 4. Parser

`FeedParser` trait 在 [`crates/feed/src/parser.rs`](../../crates/feed/src/parser.rs) 定义。
按 `FeedKind` 派遣到具体实现。

### 4.1 各 kind 的实现

| FeedKind | 库 | 备注 |
|---|---|---|
| `Rss` | `rss` crate | 支持 RSS 2.0 |
| `Atom` | `atom_syndication` | Atom 1.0 |
| `JsonFeed` | 自实现 `serde_json` parser | jsonfeed.org 1.1 |
| `RssHub` | 走 RSS 分支 | RSSHub 输出始终是 RSS 2.0 |

（实现现为 `feed-rs` 统一解析；上表为历史设计，漂移未改。）

文章链接选取（2026-11-21）：Atom entry 可在文章链接前列出 `self` / `enclosure` / `related`。
`parse_feed` 优先 `rel="alternate"`（缺省 `rel` 即 alternate；等价的注册关系 IRI
`http://www.iana.org/assignments/relation/alternate` 同样算 alternate，scheme / host 不分大小写，R2-S13；RFC 4287 §4.2.7.2），其中优先
`text/html` / `application/xhtml+xml`；无 alternate 时取第一个 HTML 链接，再退回第一个链接。
测试 `atom_prefers_alternate_link_over_self_and_enclosure`、`atom_alternate_rel_iri_counts_as_alternate`。

### 4.1a 字符集（DR-S5，2026-11-24）

fetcher 把响应 `Content-Type` 原样放进 `RawFeedFetch.content_type`；ingest 与 `FeedFetcher::fetch` 调
`parse_feed_with_charset(bytes, kind, raw.transport_charset())`。文档编码按 RFC 7303 §3.2 的先后：
**BOM → `Content-Type` 的 `charset` → XML 声明 `<?xml … encoding="…"?>` → UTF-8**。feed-rs / quick-xml 只认 BOM 与声明
（且让声明覆盖 BOM），所以 `crates/feed/src/charset.rs` 先自己处理前两项：按 BOM、否则按 header charset 把整篇严格解码成
UTF-8，并把声明里写的其它编码改写成 `UTF-8`（否则 quick-xml 会把已转好的文本按声明再解一次）；后两项照旧交给 quick-xml。

- **只对 XML 生效**（DR-S5b）：JSON 按 RFC 8259 §8.1 与 JSON Feed 1.1 一律是 UTF-8，也没有声明，所以 JSON Feed 原样以 UTF-8
  字节交给解析器（只去掉 UTF-8 BOM，否则 JSON 解析器会拒绝），无论 header 写什么 charset。JSON 还是 XML 按内容判断，与 feed-rs
  的判断完全一致（`detect_feed_kind`：第一个 `<` 或 `{` 字节），不看配置里的 `feed_kind`——配置可能写错，replay 也不知道它。
- header charset 由 `TransportCharset::from_content_type` 解析（与 HTML 共用 `rss_ai_news_domain::media_type::charset_param`），
  只认 encoding_rs 知道的标签，WHATWG "replacement" 编码不用；未知标签忽略。
- 严格解码：BOM 或 header 指定的编码解不干净（有非法序列）时原字节交给 parser，由声明 / UTF-8 决定。所以服务器默认的
  `charset=utf-8` 盖在一篇声明了 `encoding="GBK"` 的 GBK 正文上时仍按声明解析，与此前相同。
- header charset 能完整解码正文时以它为准，即使声明写的是别的编码——**唯一例外**是常见的服务器默认误标（Develata 2026-11-24
  决定）：header charset 为 ISO-8859-1、windows-1252 或 US-ASCII（及其 WHATWG 别名，如 `latin1`、`cp1252`、`ascii`，在
  encoding_rs 中都解析为 windows-1252，它能解码任何字节，严格解码拦不住），**且** XML 声明写 UTF-8，**且** 正文是合法 UTF-8
  并含非 ASCII 字节——三者同时成立时按 UTF-8 读。缺任何一条（没有声明、声明是别的编码、正文不是合法 UTF-8、纯 ASCII）都仍按
  RFC 7303 先后，由 header 解码。
- replay：ingest 写 `feed_payload` artifact 时把识别出的 charset 记在 `raw_artifacts.content_encoding`
  （`charset=<规范名>`，例如 `charset=GBK`；没有可用 header charset 时仍写旧值 `utf-8`），`replay --kind feed` 读回后同样解码，
  见 [./10-replay-and-backfill.md](./10-replay-and-backfill.md) §4。旧 artifact 的 `utf-8` 不当作 charset。

测试：`crates/feed/tests/charset_tests.rs`（GBK fixture `fixtures/rss_2.0_gbk_no_declaration.xml` 由 `iconv` 生成，无 BOM、无声明；
header 胜过冲突声明、BOM 胜过 header、header 解不开时退回声明、wiremock 端到端；误标例外
`utf8_feed_mislabelled_latin1_with_a_utf8_declaration_reads_as_utf8` 与三个 `near_miss_*`：windows-1252 header 配 GBK 声明、
ISO-8859-1 header 无声明、纯 ASCII；JSON Feed 在误标 Latin-1 header 下保持 UTF-8、带 BOM 的 JSON、`detect_feed_kind`）、
`charset::tests::mislabelled_utf8_needs_every_condition`、`ingest_tests::json_feed_title_stays_utf8_under_a_mislabelled_latin1_header`、
`flows::replay::tests::json_feed_replay_ignores_a_recorded_latin1_charset`、
`crates/runtime/tests/ingest_tests.rs::gbk_feed_decodes_by_the_response_charset_and_records_it`、
`flows::replay::tests::feed_replay_decodes_by_the_recorded_transport_charset`。

### 4.2 FeedEntryMeta 规范化

所有 parser 输出统一的 `FeedEntryMeta` DTO（见 `crates/domain/src/dto/`）：

```rust
struct FeedEntryMeta {
    feed_entry_uid: String,        // 源 ID（GUID / link / 哈希）
    title: String,
    link: Option<String>,
    summary_raw: Option<String>,
    published_at: Option<OffsetDateTime>,
    raw_categories: Vec<String>,
}
```

关键：`link` **规范化**（小写 host、去 fragment、按 query 白名单过滤跟踪参数），结果存
`feed_entries.normalized_link`，用作第二层去重。`link_hash = sha256_hex(normalized_link)`（现行
权威算法，实装见 `crates/domain/src/link_normalizer.rs`；早期草案曾写 blake3，已对齐为 SHA-256。
变更哈希算法属破坏性改动，需走版本化数据迁移而非直接替换）。

### 4.3 published_at 时间窗口过滤

`[publish].candidate_window_days` 控制发现时允许入库的稿龄。旧配置省略或显式设为 0 时保留历史稿。随附的新安装示例显式设为 7。已有配置若曾手写正数，升级后会按该数值过滤。设为 7 时，来源发布时间早于本次抓取开始前 7×24 小时的条目在链接规范化、哈希和数据库写入前跳过。恰在下界、时间未知或标为未来的条目继续走常规去重。调窄窗口只影响后续发现，已入库的条目可继续抽取和发布。

`ingest` 和 `run` 的回执中，`entries_discovered` 包含本次检查过的旧稿，`entries_out_of_window` 单列其中因稿龄跳过的数量。开启 debug 日志可看到 `entry_out_of_window` 和来源发布时间。每日选稿仍由 `candidate_window_hours` 单独控制，默认 48 小时。补发时若历史稿尚未入库，先放宽发现窗口重新抓取，再调整选稿窗口。[发布选稿](./04-publish.md) · [用户验收 J-41 至 J-43](../operations/user-journeys.md)

HTTP 200 的条目全部处理成功后，来源库将 ETag、Last-Modified 与本次跳过条目中最新的 UTC 秒一起保存。下次窗口仍排除这些条目时沿用条件请求。窗口可能覆盖其中任一条时，无条件拉取正文；秒级边界重合也拉取。来源在无条件补抓时误回 304，本次记为来源失败，保留原证据，下轮继续补抓。已从上游 feed 移出的历史稿需要另有原文或上游归档。[发现规则](../../crates/runtime/src/flows/ingest/window.rs) · [存储写回](../../crates/storage/src/repo/feed_source_sql.rs)

## 5. 三层去重

详细规则在 [./08-state-machines.md](./08-state-machines.md) §3.2。本章只列 ingest 阶段覆盖的两层：

### 5.1 第一层：UID

`UNIQUE(source_id, feed_entry_uid)` SQL 约束在 INSERT 时拦截重复 GUID。命中**不产生新行**，
runtime 聚合一条 `entry_dedup_skipped` event。

来源重复返回 HTTP 200 时，UID 与链接命中仍分别计数。每个来源只保留两组脱敏 JSON 的字节数与前缀；解析与留档判定完成后即释放原始响应体。后续条目写库失败时，已观察到的重复项仍进入本轮事件，已提交的条目计入入库数。[事件格式与上限](./07-observability.md#52-截断) · [混合重复和部分失败验收](../operations/user-journeys.md)

### 5.2 第二层：normalized_link

INSERT 直接写入 `feed_entries`：数据库以 `(source_id, feed_entry_uid)` 唯一键判定同源 UID 重复，
并以 `link_hash` canonical partial unique index 判定跨源 normalized-link 重复。两种 conflict 都由
同一条 `INSERT .. ON CONFLICT DO NOTHING` 原子裁决，repository 返回 typed UID/link outcome；命中
**不产生新行**，聚合到同一条 dedup event。迁移保留存量重复行并将非最小 id 标为
`link_dedup_shadow`，避免删除历史 audit/state/article 关系。

第三层 `content_hash` 在正文入库时判定，详见 [./02-extract.md](./02-extract.md)。

## 6. Ingest Flow

由 `IngestFlow` 在 [`crates/runtime/src/flows/ingest.rs`](../../crates/runtime/src/flows/ingest.rs) 编排：

```text
1. 加载 active feed_sources（过滤 --category）
2. 并发抓取（http.concurrent_feeds）
3. 每个源：
   a. HTTP fetch with conditional request
   b. parse → FeedEntryMeta 列表
   c. 顺序处理每个有效链接：一次 INSERT 裁决 UID 与 canonical link_hash，新增行直接进入 pending_fetch。
      其他存储错误停止该源。报错前已提交的行保留，etag 和 last_modified 等待下次成功抓取再推进。
4. 聚合 run_events，更新 feed_sources.last_fetched_at / etag / last_modified
5. （可选）继续到 extract 阶段（默认开启，--skip-fetch 关闭）
```

### 6.1 并发与批次

- feed 抓取使用滚动 JoinSet，存活任务数由 `http.concurrent_feeds` 控制
- 每个 source 内串行处理 entry（避免对同源批量并发）
- SQLite 与 PostgreSQL 的写入器在首条有效记录时领取连接，每提交或裁决 64 条即交还连接池，失败或该源写完也会归还。每条 INSERT 独立提交。运行时只接收新增、UID 重复、链接重复或存储错误。[写入实现](../../crates/storage/src/repo/feed_entry_insert.rs)
- `IngestSummary` 增量统计所有源，只保留最先收集的 32 条失败样例 `failure_samples`；不再提供全量 `per_source`。panic/cancel 单列 `tasks_panicked`，不丢失失败计数。
- ingest **不**进入 extract 的 batch 循环；extract 由 `--max-batches` 控制（见 [./02-extract.md](./02-extract.md)）

## 7. RawArtifact 留档

依据 `config.artifact.retention_policy`：

| policy | feed payload 行为 |
|---|---|
| `off` | 不写 |
| `on_failure` | 解析后决定：仅解析失败时写入 |
| `always` | 解析前写入并保留 |
| `sampled` | 解析前按 `sample_rate` 抽样写入 |
| `debug_only` | 未实现，不写（validate-config 告警） |

写入路径：`crates/runtime/src/artifact.rs::ArtifactWriter`。详见 [./10-replay-and-backfill.md](./10-replay-and-backfill.md)。

## 8. 失败路径速查

| 失败点 | 错误变体 | retryable | 处理 |
|---|---|---|---|
| HTTP 超时 | `FeedError::HttpTimeout` | true | source 跳过，下次再试 |
| 429 | `FeedError::HttpStatus { 429 }`（`http_429`） | true | 同超时。**已知限制（R2-S10，延后）**：feed 侧不保存 `Retry-After`，下一轮 run 可能在服务器要求的等待期内再次请求；跨 run 生效需要 `feed_sources` 新列，留作后续迁移。extract 侧已按 Retry-After 冷却（[02-extract](./02-extract.md)） |
| 其余 4xx | `FeedError::HttpStatus { 4xx }` | false | source 仍 active，但本次跳过 |
| 5xx | `FeedError::HttpStatus { 5xx }` | true | 同超时 |
| 过大 (`> max_payload_bytes`) | `FeedError::TooLarge` | false | source 跳过 |
| 解析失败 | `FeedError::ParseFailed` | false | source 跳过 |

**注意**：feed 抓取失败**不**导致 source 转 paused / archived；source 状态由人工管理。
失败信息写 `feed_sources.last_error*`，可被 `doctor` 看到。

## 9. 当前实现入口

| 内容 | 路径 |
|---|---|
| Flow 编排 | [`crates/runtime/src/flows/ingest.rs`](../../crates/runtime/src/flows/ingest.rs) |
| FeedFetcher trait + 实现 | [`crates/feed/src/fetcher.rs`](../../crates/feed/src/fetcher.rs) |
| FeedParser trait + 实现 | [`crates/feed/src/parser.rs`](../../crates/feed/src/parser.rs) |
| FeedError | [`crates/feed/src/error.rs`](../../crates/feed/src/error.rs) |
| FeedEntryRepository | [`crates/storage/src/repo/feed_entry.rs`](../../crates/storage/src/repo/feed_entry.rs) |
| 集成测试 | [`crates/runtime/tests/ingest_tests.rs`](../../crates/runtime/tests/ingest_tests.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。
