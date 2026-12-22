# Context, Memory & Auto-Split Hub (`context-monitor`)

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/Engine-Rust-orange.svg)](rust/Cargo.toml)

**100% 离线、纯 Rust 单二进制驱动**的 Google Antigravity 上下文监控、性能剖析、超长会话无损自动压缩拆分、SQLite FTS5 本地长期记忆库与多级持久化缓存中枢。

> **Zero external network requests** — all trajectory inspection, SQLite FTS5 indexing, and Web UI serving run strictly on loopback `127.0.0.1`.

## 核心特性 (Features)

- **实时上下文与生成性能面板 (Auxiliary Sidecar Web UI)**：
  - 精确统计当前窗口占用（Token 占比 / 剩余预算）、Prompt 缓存命中率、估算费用、TTFT、流式速度（tok/s）、思考占比与 Top 12 上下文消耗审计。
  - 原生 Rust Loopback HTTP/1.1 Sidecar 服务，常驻内存仅 **~8 MB**，支持 ETag 增量零扫描刷新。
- **超长会话无损压缩与安全拆分 (Auto-Split Session Rollover)**：
  - `PreInvocation` 原生 Rust 热路径监控（**~7–13 ms**），自动识别 `/compact` 压缩基线、子代理/Swarm Worker 防误拆锁与活跃子代理保护。
  - 支持在侧边栏面板或 CLI 一键生成交接胶囊并无缝创建延续会话。
- **SQLite FTS5 本地长期记忆库 (`memory.db`)**：
  - 支持中英文混合（CJK 二元组 + 代码符号）BM25 检索、工作区隔离、置顶管理与 `SessionStart` 自动召回注入、`Stop` 自动里程碑提炼。
- **多级本地缓存 (`local_cache.db`)**：
  - SQLite WAL 持久化缓存 + TTL / 命中率与节省耗时实时统计。

## 安装方式 (Installation)

### 方式 1：通过 Antigravity CLI 从 GitHub 安装
```bash
agy plugin install https://github.com/FLYEMOON/context-monitor
```

### 方式 2：在 Antigravity App 中手动安装
1. 克隆本仓库到 `~/.gemini/config/plugins/context-monitor`（Windows 路径为 `%USERPROFILE%\.gemini\config\plugins\context-monitor`）。
2. Windows x64 开箱即用（已附带 `scripts/context-monitor.exe`）；macOS / Linux 用户可从 [Releases](https://github.com/FLYEMOON/context-monitor/releases) 下载对应平台二进制，或在本地执行源码编译：
   ```bash
   cd rust && cargo build --release
   cp target/release/context-monitor ../scripts/
   ```
3. 打开侧边栏面板：`[上下文监控](sidecar://context-monitor/monitor/)`。

## 快速使用 (Starter Prompts & CLI)

- 打开面板查看实时指标与记忆库：
  - `打开上下文监控面板查看窗口占用、自动拆分水位与本地记忆缓存状态`
  - `整理当前进度并安全压缩拆分交接到新的延续会话`
  - `检索当前项目的本地历史记忆并审计 Top 12 上下文消耗`
- 离线终端 CLI：
  ```powershell
  $cm = "$HOME/.gemini/config/plugins/context-monitor/scripts/context-monitor.exe"
  & $cm --cli
  & $cm memory search "关键词"
  & $cm memory add --title "架构决策" --content "关键结论" --kind decision --pin
  & $cm compact --preview
  & $cm cache stats
  ```

## 目录结构

```text
context-monitor/
├── plugin.json                 # Antigravity 插件清单
├── hooks.json                  # SessionStart / PreInvocation / Stop 生命周期钩子
├── assets/logo.svg             # 1:1 矢量图标
├── scripts/context-monitor.exe # Windows x64 原生单二进制（支持 Win/macOS/Linux CI 发布）
├── sidecars/monitor/           # Sidecar Web UI 配置与静态资源
├── skills/context-monitor/     # 按需加载技能指令
└── rust/                       # 完整独立可编译 Rust 源码 (Cargo.toml + src/)
```

## License

[MIT](LICENSE)
