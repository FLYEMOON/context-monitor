---
name: context-monitor
description: >-
  纯离线 Gemini Token 节流引擎、上下文性能监控、自动无损压缩拆分、SQLite FTS5 本地记忆库与缓存中枢。PreInvocation 预警/拆分通知、查询窗口占用/缓存率/TTFT/速度/节流账本、切换省流档位、拆分续接超长会话或管理记忆缓存时使用。
---

# Context, Memory & Auto-Split Hub (`context-monitor` v3.3)

100% 纯离线本地运行（零外部网络请求）。打开侧边栏面板：`[上下文监控](sidecar://context-monitor/monitor/)`。

## 1. Gemini Token 节流引擎（默认开启均衡省流）

通过原生 `PreToolUse` (`read_file`) / `PostToolUse` / `SessionStart` 钩子自动降低 Gemini Token 消耗：

- **命令与工具输出语义压缩**：原生 `PostToolUse` 零额外进程折叠 `cargo` 编译过程、冗长 `git diff`、目录表格、搜索命中与重复日志，完整保留报错堆栈与断言 diff，并指向宿主原始输出文件供按需 `read_file`。
- **重复文件读取零损耗去重**：同会话同一压缩周期内重复读取未修改文件的相同行段自动折叠回执；一旦写入/编辑或发生压缩立即失效。
- **无界大文件首屏限行**：未指定行范围读取大文件时自动限制首屏行数（均衡 350 行 / 极限 220 行），杜绝单次灌入 46KB 引发 $O(N^2)$ 滚雪球。
- **精准记忆门控 & KV-Cache 友好提示**：拦截无关跨项目陈旧快照，首轮一次性注入 ~60 tok 静态行为约束，最大化 Gemini Prompt Cache 命中率。

```powershell
$cm = "$HOME/.gemini/config/plugins/context-monitor/bin/context-monitor.exe"
& $cm saver status       # 查看节流配置与累计省流统计
& $cm saver balanced     # 切换均衡省流（推荐，300K 拆分水位，兼顾长任务连贯性与成本）
& $cm saver aggressive   # 切换极限省流（180K 拆分水位压在 200K 红线内、220 行首屏限行、2.2K 输出上限）
& $cm saver off          # 关闭主动节流（仅保留纯监控）
& $cm savings            # 查看详细节流账本（加 --reset 清空）
```

## 2. 超长会话无损压缩与安全拆分

当 `PreInvocation` 触发拆分通知（若仅剩 1–2 个轻量收尾步骤可直接完成并提示 `/compact`）或用户要求拆分时：

1. **检查原子状态与活跃子代理**：确保编辑已落盘；若有运行中子智能体，等待其完成或用 `manage_subagents` 停止后再拆分。
2. **写入交接文档（推荐）**：在 `<Artifact Directory Path>/scratch/handoff.md` 写明目标、已完成改动/验证与下一步计划（不传 `--handoff` 亦会自动从轨迹库提炼结构化胶囊）。
3. **执行压缩续接**：
   ```powershell
   & "$HOME/.gemini/config/plugins/context-monitor/bin/context-monitor.exe" compact --handoff "<Artifact Directory Path>/scratch/handoff.md"
   ```
   可选：`--title "标题"`、`--model <model>`、`--archive-old`、`--no-auto-start`、`--dry-run`、`--preview`、`--force`。
4. **输出跳转链接并收尾**：展示返回的 `conversationLink`（`[标题](conversation://<ID>)`），停止在本会话追加工作。

## 3. 本地记忆库与缓存 CLI

```powershell
$cm = "$HOME/.gemini/config/plugins/context-monitor/bin/context-monitor.exe"
& $cm memory add --title "标题" --content "结论或根因" --kind decision --pin # decision|preference|bugfix|note
& $cm memory search "关键词"   # 加 --all 跨工作区，--kind auto 仅看快照
& $cm memory extract          # 提炼并归并当前会话记忆
& $cm memory prune            # 清理超期零召回快照
& $cm --cli                   # 查看上下文、性能、节流、记忆与缓存摘要
& $cm outline <file>          # 读取单文件带行号符号大纲（命中 SQLite outline_rs 缓存，先定位再切片读）
& $cm map [dir] --query <kw>  # 生成工作区紧凑符号地图（复用缓存，自动跳过 target/node_modules/.git）
& $cm cache stats             # 另有 cache prune / cache clear --reset
```
