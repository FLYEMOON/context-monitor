---
name: context-monitor
description: >-
  纯离线上下文性能监控、自动无损压缩拆分、SQLite FTS5 本地记忆库与缓存中枢。PreInvocation 预警/拆分通知、查询窗口占用/缓存率/TTFT/速度、拆分续接超长会话或管理记忆缓存时使用。
---

# Context, Memory & Auto-Split Hub (`context-monitor`)

100% 纯离线本地运行（零外部网络请求），由单二进制 Rust 引擎驱动。打开侧边栏面板：`[上下文监控](sidecar://context-monitor/monitor/)`。

## 1. 超长会话无损压缩与安全拆分

当 `PreInvocation` 触发拆分通知（若仅剩 1–2 个轻量收尾步骤可直接完成并提示 `/compact`）或用户要求拆分时：

1. **检查原子状态与活跃子代理**：确保编辑已落盘；若有运行中子智能体，等待其完成或用 `manage_subagents` 停止后再拆分。
2. **写入交接文档（推荐）**：在 `<Artifact Directory Path>/scratch/handoff.md` 写明目标、已完成改动/验证与下一步计划（不传 `--handoff` 亦会自动从轨迹库提炼结构化胶囊）。
3. **执行压缩续接**：
   ```powershell
   & "$HOME/.gemini/config/plugins/context-monitor/scripts/context-monitor.exe" compact --handoff "<Artifact Directory Path>/scratch/handoff.md"
   ```
   可选：`--title "标题"`、`--model <model>`、`--archive-old`、`--no-auto-start`、`--dry-run`、`--preview`、`--force`。
4. **输出跳转链接并收尾**：展示返回的 `conversationLink`（`[标题](conversation://<ID>)`），停止在本会话追加工作。

## 2. 本地记忆库与缓存 CLI

```powershell
$cm = "$HOME/.gemini/config/plugins/context-monitor/scripts/context-monitor.exe"
& $cm memory add --title "标题" --content "结论或根因" --kind decision --pin # decision|preference|bugfix|note
& $cm memory search "关键词"   # 加 --all 跨工作区，--kind auto 仅看快照
& $cm memory extract          # 提炼并归并当前会话记忆
& $cm memory prune            # 清理超期零召回快照
& $cm --cli                   # 查看上下文、性能、记忆与缓存摘要
& $cm cache stats             # 另有 cache prune / cache clear --reset
```
