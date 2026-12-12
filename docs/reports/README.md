# reports/ — 时间戳快照

本目录保存**时间戳事实记录**，非真相源。包括：

- `releases/`：每次 release 的完成态快照（如 v0.1.0 / v0.2.0 / v0.3.0）
- 后续可新增：`audits/`（code review / security audit）/ `incidents/`（故障复盘）等

## 子目录

| 子目录 | 内容 | 当前文件 |
|---|---|---|
| [releases/](./releases/) | 每个 stable release tag 一份快照（github-release job 合入前的 patch tag 可能没有） | [v0.1.0](./releases/v0.1.0.md) / [v0.2.0](./releases/v0.2.0.md) / [v0.3.0](./releases/v0.3.0.md) / [v0.4.0](./releases/v0.4.0.md) / [v0.5.0](./releases/v0.5.0.md) / [v0.6.0](./releases/v0.6.0.md) / [v0.7.0](./releases/v0.7.0.md) / [v0.7.1](./releases/v0.7.1.md) / [v0.8.0](./releases/v0.8.0.md) |

## 顶层文件

| 文件 | 内容 |
|---|---|
| [固定输入、Jev 与旧快照交接](../handoffs/2026-12-13-pinned-delivery.md) | 2026-12-13，本地候选、[六通道复验](../operations/acceptance-matrix.md)、[只读观察查询](../../tools/acceptance/probes/jev-observe.sql)及启用边界 |
| [历史 AI 回填取证](./ai-backfill-2026-12-12.md) | 2026-12-12，迁移 0014 前的双分类反例 |
| [legacy-lessons.md](./legacy-lessons.md) | 旧 Python 版 `rss-ai-news-py` 的事实现状、痛点与 Rust 版骨架反推（从 `docs-backup/design/python-legacy-lessons.md` 迁移） |

## release 快照固定结构

```markdown
# Release vX.Y.Z

- tag：vX.Y.Z
- 日期：YYYY-MM-DD
- 范围：上一个 tag .. vX.Y.Z

<!-- release-notes:start -->
## 核心交付
- ...

## 升级与行为变更
- ...
<!-- release-notes:end -->

## 文档同步
- 更新了 plan/0X-...md（具体差异）
- 新增 ADR-NNNN
- 新增 / 更新 acceptance-case AC-...

## CI / 镜像
- GHCR 镜像：`ghcr.io/<owner>/rss-ai-news:X.Y.Z`
- workflow：`.github/workflows/release.yml`

## 后续 follow-up
- 未结清的小修：链接到 handoffs/ 或下个版本的 plan 章节
```

两行 `release-notes` 标记之间是 GitHub Release 的正文（各恰好一次、独占一行；release lane 的 `release-notes` 步骤与
release workflow 的 github-release job 用同一个抽取，见
[../operations/ci-and-release.md](../operations/ci-and-release.md)）。只放面向使用者的内容；验收与发布证据放在标记之外。
标记段内的链接用绝对 `https` URL（或 `#锚点`）：相对路径在 Release 页面会失效。这一条靠作者遵守，抽取不检查链接。两行标记是
保留字，代码块里的同样两行也会被识别（上面的模板本身放在代码块中，复制时去掉围栏）。

## 与其它目录的关系

- **不改写 [../plan/](../plan/) 或 [../adr/](../adr/)** — 这里是事后记录，不是真相源
- 与 [../handoffs/](../handoffs/) 的区别：handoffs 是每次工作交接（高频，append-only），
  reports 是 release / 重大事件维度（低频，每件一份）
