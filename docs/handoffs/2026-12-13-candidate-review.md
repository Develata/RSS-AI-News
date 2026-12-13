# 本地候选复审与回归

2026-12-13 · Codex · `codex/pinned-ai-jev-stale-snapshots` · 本地验证，未发布。承接[首轮交付与升级说明](./2026-12-13-pinned-delivery.md)。原受验提交为 `c59540507f9796c5d8febdc2fe5c448b9b4333c6`。下面三个反例在首轮验收中没有覆盖，原回执仅适用于原提交。

## 修复与复验

| 本地提交 | 修复前观察 | 修复后的断言 |
| --- | --- | --- |
| `d093ebd` | 首选返回 503 后，单独破坏单篇输入、定义、主模型名或租约，均实收首选和备用两次请求。若只剩尝试记录，误标 live 的任务还会以当前模板重发。 | 每一跳在登记时核对原始字节、分类、任务身份、历史同序号摘要和有效租约。四个场景均只收到首选，保留其 `http_status`。仅存尝试记录时暂停，领取和再次复核都不发。 |
| `54b03af` | 在线 `top_k=1`、批量 5，前四篇同路由分数依次为 0.1、0.2、1.0、1.8。全部新稿或仅第 5 篇积压时，原实现提前给第 3 篇名额。 | 预读积压页，确定本批窗口内的可用份额后再排序。两种情况下 LLM 都收到 4、5。若 4、5 都是积压稿，则收到 3、5，跨侧不抢占。观察时仍收到全部 5 篇。 |
| `eae1989` | 模拟预检完成后跨过目标时区午夜，维护将本次选定日期的冻结记录写成 failed。 | 普通发布同时受本次报告日和维护当日约束。选定日期仍冻结，下个报告日才可写入 `failed / stale_snapshot`。独立维护仅按目标时区当日判断。 |

变更涉及 CLI、runtime 和 storage，已同步[回填](../plan/10-replay-and-backfill.md)、[筛稿](../plan/18-typed-decision.md)及[发布](../plan/04-publish.md)契约。沿用 ADR 0012 至 0014，没有修改迁移、默认开关或现有策略。备用登记时发生证据冲突记为 `ai_release_failed`，租约失效看 `process_lease_lost`。后者可能退出 0。已有发送记录不会被退还为零次，后续由租约回收路径处理。登记成功后与远端之间仍可能丢失回执，不能保证恰好一次调用。

## 复现

在独立构建目录执行[六通道矩阵](../operations/acceptance-matrix.md#一次性-postgresql-全量验收)，只用一次性 Compose PostgreSQL 16、Testcontainers、临时 SQLite 和环回 HTTP。详细结果以新目录的 `run.json`、计划和完整回执为准。可另查以下明细。

```sh
cargo test --locked -p rss-ai-news-cli --lib crossing_midnight
python3 -B tools/acceptance/probes/pinned_delivery.py "$CARGO_TARGET_DIR/release/rss-ai-news"
python3 -B tools/acceptance/probes/jev_screening.py "$CARGO_TARGET_DIR/release/rss-ai-news"
```

macOS 定向验证已通过上述跨日测试、两个探针的调试版运行、两种数据库的四项 0014/0015 测试、格式及全工作区 Clippy。探针结果分别看 `faults`、`top_k`。对照积压稿时以实际收件 ID 判断筛稿，成稿另受发布时间窗口约束。没有在其它宿主系统或生产环境执行。合成分数不能用于估计实际召回或费用，正式启用仍需按[观察条件](./2026-12-13-pinned-delivery.md#同一批五篇合成文章)收集同源样本并由维护者决定不确定策略。
