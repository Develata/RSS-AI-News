# 本地性能基线

使用已有 Rust 测试依赖和 Python 3.11+ 标准库及 Linux GNU time；不访问互联网或真实 AI API。

```sh
cargo build --release --locked --bin rss-ai-news
python3 tools/perf/run.py --output /tmp/rss-perf.json
```

默认每个场景运行三次独立测试进程，报告中位数及原始样本。Rust 内部计时排除 fixture 建立；GNU time 的 peak RSS 包括 fixture 建立和测试 runtime。不同 ingest 条目数共用一进程，因此其 RSS 相同，不能解释为某个条目数单独消耗。保持同机器、工具链、构建 profile 比较，避免同时编译其他任务。

场景包括 feed parse、10/100/1000 条 SQLite ingest 与重复去重、1000 个源配置、30 条报告渲染、Readability HTML fixture、100 个 mock AI 任务。PG 性能必须另备真实数据库，当前脚本不伪造 PG 数字。

`--executable` 可指定预先复制的 baseline 测试二进制，`--binary` 指定与之对应的 CLI binary（大小与 SHA-256），`--repeat 1..20` 调整采样数。报告保留 Git HEAD、dirty 状态、rustc、平台和 release binary 大小；不做时间阈值 gate。GitHub maintenance workflow 手动触发时上传数据。

SQLite 查询计划可运行 `python3 tools/perf/query_plans.py`；使用当前 migration 与生产 SQL，在内存数据库建10k行、执行 ANALYZE，不修改用户数据库。

发布选稿分别用 `python3 -B tools/perf/publish_selection.py`（SQLite）与 `python3 -B tools/perf/publish_selection_pg.py`（临时 Docker PG16）复现。两个脚本分别比较 1 万篇文章中 30 篇和全部可发布时的选稿，核对两版返回的文章及胜出结果；PG 额外输出每节点的实际行数和执行次数。

若系统未安装GNU time，先安装发行版的 `time` 包，或用 `--time-command /path/to/time` 指定已解包的可执行文件。不用Python fork的resourceusage代替，否则其解释器RSS会污染小进程测量下限。

### 链接哈希预演的进程峰值内存

`python3 tools/perf/reindex.py /path/to/baseline /path/to/candidate` 在 macOS 或 Linux 上运行两个同 profile 的 CLI。每个工作负载使用同一临时 SQLite 数据库，先预热一次，再交错运行各三个独立进程。每个进程通过正常 CLI 执行 `reindex --target link_hash --dry-run --batch-size 100`。脚本逐次核对退出码、JSON 状态和六项计数，并输出原始样本及中位数。

两个工作负载均为 30,000 行，每个 URL 含额外 1,024 个 ASCII 路径字符。一个工作负载的目标 URL 全部互异，另一个只有 3,000 个互异目标。峰值 RSS 和耗时只包含 CLI 进程及其启动，排除建库和 fixture 写入。单传一个二进制也可重复该测量。较短 URL、真实库与 PostgreSQL 的收益需要另行测量。

### Prometheus 计数器热路径

`python3 -B tools/perf/metrics_alloc.py > /tmp/metrics-alloc.json` 通过 Cargo 取得当前 CLI 的 release 库，链接并执行独立 Rust 探针。比较版本时可依次传入两份同 profile 的 `librss_ai_news_observability-*.rlib` 的确切路径。保留各库所在的 `release/deps` 目录及其依赖，并使用构建库时的同一 Rust 工具链。

探针分别预热带 0、1、2 个固定标签的真实业务计数器，各更新 1,000 次。随后交替运行七轮。每个样本先统计 10,000 次更新的堆分配次数和请求字节数，再关闭统计，单独计时另外 10,000 次更新。探针最后核对每个计数器均为 141,000。JSON 包含库与探针的 SHA-256、工具链、逐轮原始数据及中位数。编译、注册指标、首次创建时间序列和文本渲染都在测量区间之外。这项工作负载测量固定标签的重复更新；进程峰值内存和真实抓取吞吐需要独立测量。

### 比较重复抓取与首次写入的资源开销

要度量发现窗口对归档来源的影响，可运行 `python3 -B tools/perf/discovery_window.py target/release/rss-ai-news --rows 2000 --rounds 5`。同一 release 二进制先预热，再交替用 0 天和 7 天配置抓取相同旧稿。每个样本从独立数据库副本启动，同时核对发现、跳过、入库计数及待抽取行。输出包括各轮耗时、CPU、进程峰值 RSS 和 SQLite 页占用。保留全历史的配置会存入更多稿件，两项测量对应不同的用户选择。

```sh
python3 -B tools/perf/ingest_dedup.py /path/to/baseline /path/to/candidate --workload repeat fresh --rows 2 1000 8000 12000 --repeat 5
```

用同一编译 profile 的两个 CLI，在 macOS 或 Linux 测量。脚本启动一个环回 RSS 源，用真实 `ingest --skip-fetch` 建立只有一条记录的种子库。夹具先采用示例配置的 feed 响应上限，只有单个 feed 超过该值时才将上限设为其字节数；每个样本列出实际使用的上限。每个样本从种子库的独立副本启动，重复项交替命中同源 UID 和规范化链接。每个二进制预热一轮，随后交替顺序采样。产出包括进程峰值 RSS（KiB）、墙钟、用户态和内核态 CPU 时间，以及二进制与事件 SHA-256。检查覆盖两类计数、持久条目数、每轮事件条数及按夹具独立算出的完整 JSON 或截断预览。测量范围包含 CLI 启动、HTTP、解析、SQLite 及事件写入，不含正文下载或 AI。

`--workload fresh` 使本轮所有 UID 与链接均为首次出现。每个样本核对 SQLite 中全部条目的待抽取状态、CLI 新增计数，以及零重复、零去重事件。单独记录这组数据可以看出加速是否也惠及首次入库。

### 抽取批尾的并发利用率

`python3 tools/perf/extraction_slots.py /path/to/baseline /path/to/candidate` 比较两个同一构建 profile 的 CLI。脚本仅需 Python 3.11+ 标准库。它在环回地址模拟一个 RSS 源和八篇正文，第 1、5 篇分别延迟 1.2 秒，其余六篇延迟 55 毫秒。每个进程从独立临时 SQLite 库运行 `ingest --batch-size 4 --max-batches 0`，并发配置为 4。默认交错运行三对，`--repeat 1` 可跑单对。

输出 JSON 包含两个二进制的 SHA-256、逐篇请求起止时刻、实际并发数、CLI 回执、各次总耗时和 HTTP 活跃跨度及中位数。计时从启动 CLI 至进程退出，包含首次迁移及写入。脚本核对八篇全部持久化、每条只尝试一次、每篇只请求一次、峰值并发恰为四。这个工作负载用于检查慢文章拖住同批快文章时的行为；生产积压还取决于真实来源速率和时延分布。

### 同输出的历史 AI 结果修复

`python3 -B tools/perf/backfill_repair.py /path/to/baseline /path/to/candidate --repeat 9` 对照两个相同构建配置的 CLI。一个分类 40,000 篇成功保留结果，分别有 40 篇或全部文章处于 `publish_skipped`。分数循环为阈值 30、29、NULL 和 88。两个程序各预热一次，随后交替顺序，每次从同一 SQLite 种子库的独立副本启动。逐篇检查最终状态、任务总数、模型、成功和回执计数。无在线请求。

共用 `cli_measure.py` 的 CLI 测量通过 `wait4` 收取该次子进程的峰值 RSS（Darwin 字节换算为 KiB，Linux 已为 KiB）及 CPU 时间。墙钟包括 CLI 启动、查询和持久化，不含拷贝、造数和事后核对。旧报告使用系统 time，跨测量方法不直接比较。
