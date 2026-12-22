# Context, Memory & Auto-Split Hub (`context-monitor` v3.3)

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/Engine-Rust-orange.svg)](rust/Cargo.toml)
[![Version](https://img.shields.io/badge/Version-3.3.0-brightgreen.svg)](plugin.json)

**100% 纯离线、纯 Rust 单二进制驱动**的 Google Antigravity **Gemini Token 节流引擎**、上下文与生成性能监控、无损压缩与安全拆分、SQLite FTS5 本地长期记忆库、大纲索引缓存与工作区符号地图中枢。

> **Zero external network requests** — all trajectory inspection, Token Saver hooks, SQLite FTS5 indexing, outline caching, and Web UI serving run strictly locally on loopback `127.0.0.1`.

## 核心能力 (Features)

1. **Gemini Token 节流引擎（零额外进程原生钩子）**：
   - **原生 `PostToolUse` 语义压缩**：直接读取宿主原始输出并按需折叠 `cargo` 编译过程、`git diff`/`git log`、MCP 围栏 JSON、DOM/场景树快照、超长目录列表、搜索命中与重复日志，100% 保留报错堆栈与退出码，并附原文路径按需查验。
   - **大文件首屏限行 + 重复读取零损耗去重**：无界大文件自动首屏限行（均衡 350 行 / 极限 220 行）并附带未读区间大纲锚点；同会话同压缩周期内重复读取未修改行段自动折叠回执，修改或压缩即失效。
   - **精准记忆门控 & KV-Cache 友好提示**：拦截跨项目无关陈旧快照，首轮一次性注入固定 ~60 tok 静态省流规则，最大化 Gemini Prompt Cache 命中率。
   - **可视化节流账本 & 浪费诊断**：SQLite 持久化记录每笔省流事件与估算复利收益，并自动诊断固定扩展税、200K 阶梯涨价红线、低缓存命中率与高思考占比。
2. **大纲索引缓存 & 工作区符号地图（SQLite WAL 批量事务）**：
   - 支持 Rust / TS / JS / Python / Go / C# / Java / Kotlin / C / C++ / PowerShell / Vue / Svelte / SQL / Markdown / TOML / JSON 符号提取，通过规范化路径键与 `size-mtime` ETag 缓存复用（支持 CLI `outline` / `map` 与侧边栏面板直查）。
3. **高精度上下文与生成性能监控 (Auxiliary Sidecar Web UI)**：
   - 只读解析 `<appDataDir>/conversations/<id>.db`，实时核算窗口占用环、Prompt 缓存命中率、正文流式速度 (`tok/s`)、首字延迟 `TTFT`、思考 Token 占比、固定系统开销与 Top 12 上下文消耗审计。
   - 原生 Rust Loopback HTTP/1.1 Sidecar 服务，常驻低内存开销，支持 ETag 增量零扫描刷新。
4. **高保真无损压缩与安全拆分（默认 `agent_handoff`）**：
   - 均衡档默认 `300K`（预警 `225K`）兼顾长任务连贯性与成本，极限档 `180K`（预警 `140K`）压在 Gemini `200K` 计费红线内；默认「智能体精细交接 + `Stop`/冷却双重自动兜底」，并自动去套娃、附带最近进展与命令摘要。
5. **本地长期记忆库与持久化缓存（SQLite WAL + FTS5）**：
   - 统一收敛至 `~/.gemini/cache/context-monitor/`（`memory.db` + `local_cache.db` + `settings.json`），支持中文二元分词 + 代码符号 BM25 混合重排检索、自动合并同主题 `Part N` 阶段快照并清理超期陈旧条目。

## 安装方式 (Installation)

### 方式 1：通过 Antigravity CLI 从 GitHub 安装
```bash
agy plugin install https://github.com/FLYEMOON/context-monitor
```

### 方式 2：在 Antigravity App 中手动安装
1. 克隆本仓库到 `~/.gemini/config/plugins/context-monitor`（Windows 路径为 `%USERPROFILE%\.gemini\config\plugins\context-monitor`）。
2. Windows x64 开箱即用（已附带 `bin/context-monitor.exe`）；macOS / Linux 用户可从 [Releases](https://github.com/FLYEMOON/context-monitor/releases) 下载对应平台二进制，或在本地执行源码编译：
   ```bash
   cd rust && cargo build --release
   mkdir -p ../bin && cp target/release/context-monitor ../bin/
   ```
3. 打开侧边栏面板：`[上下文监控](sidecar://context-monitor/monitor/)`。

## 快速使用 (Starter Prompts & CLI)

- 侧边栏面板与常用对话指令：
  - `打开上下文监控面板查看 Gemini Token 节流统计、窗口占用与本地记忆缓存状态`
  - `切换 Token 节流档位（均衡省流 / 极限省流）并诊断当前会话 Token 浪费点`
  - `整理当前进度并安全压缩拆分交接到新的延续会话`
- 离线终端 CLI：
  ```powershell
  $cm = "$HOME/.gemini/config/plugins/context-monitor/bin/context-monitor.exe"
  & $cm --cli                       # 上下文、性能、节流、记忆与缓存总览
  & $cm saver status                # 查看节流配置与累计省流统计
  & $cm saver balanced              # 切换均衡省流（推荐，300K 拆分水位）
  & $cm saver aggressive            # 切换极限省流（180K 拆分水位）
  & $cm savings                     # 查看详细节流账本
  & $cm outline <file>              # 查看单文件带行号符号大纲（命中本地缓存）
  & $cm map [dir] --query <kw>      # 生成工作区紧凑符号地图
  & $cm memory search "关键词"      # 检索本地长期记忆库
  & $cm memory add --title "架构决策" --content "关键结论" --kind decision --pin
  & $cm compact --preview           # 预览无损压缩交接胶囊
  & $cm cache stats                 # 查看多级持久化缓存统计
  ```

## 目录结构

```text
context-monitor/
├── plugin.json                  # Antigravity 插件清单 (v3.3.0)
├── hooks.json                   # SessionStart / PreInvocation / PreToolUse / PostToolUse / Stop 生命周期钩子
├── assets/logo.svg              # 1:1 矢量图标
├── bin/context-monitor.exe      # Windows x64 原生单二进制（支持 Win/macOS/Linux CI 发布）
├── sidecars/monitor/            # Sidecar Web UI 配置与静态资源
├── skills/context-monitor/      # 按需加载技能指令
└── rust/                        # 完整独立可编译 Rust 源码 (Cargo.toml + src/)
```

## License

[MIT](LICENSE)
