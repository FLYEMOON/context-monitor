use crate::collector::{
    collect_conversation_snapshot, list_local_conversations, probe_conversation_fast_etag,
};
use crate::compactor::{
    archive_session_memory, build_compacted_capsule, execute_compacted_rollover, RolloverOptions,
};
use crate::storage::{
    clear_local_cache, delete_memory, get_local_cache_stats_with_cfg, get_memory_summary_stats,
    get_token_savings_stats_with_cfg, load_monitor_config, normalize_workspace_key, prune_memories,
    reset_token_savings, resolve_gemini_home, save_monitor_config, search_memories,
    stat_size_mtime, toggle_pin_memory, upsert_memory, url_decode_simple, UpsertMemoryInput,
};
use crate::token_saver::build_workspace_symbol_map;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8192;
const MAX_POST_BODY_BYTES: usize = 8 * 1024 * 1024;
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

static BOOT_EXE_META: OnceLock<(PathBuf, u64, u128)> = OnceLock::new();

fn capture_boot_exe_meta() {
    let _ = BOOT_EXE_META.get_or_init(|| {
        let exe = env::current_exe().unwrap_or_default();
        let (len, mtime) = stat_size_mtime(&exe).unwrap_or((0, 0));
        (exe, len, mtime)
    });
}

fn runtime_meta_json() -> Value {
    let stale_binary = if let Some((exe, boot_len, boot_mtime)) = BOOT_EXE_META.get() {
        if *boot_len > 0 && !exe.as_os_str().is_empty() {
            stat_size_mtime(exe)
                .map(|(disk_len, disk_mtime)| disk_len != *boot_len || disk_mtime != *boot_mtime)
                .unwrap_or(false)
        } else {
            false
        }
    } else {
        false
    };
    json!({
        "version": APP_VERSION,
        "staleBinary": stale_binary
    })
}

static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

struct ConnGuard;
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
    }
}

struct CachedStaticAsset {
    mtime: u128,
    len: u64,
    etag: String,
    bytes: Vec<u8>,
}

pub struct ServerContext {
    pub ui_dir: PathBuf,
    pub sidecar_mode: bool,
    pub sidecar_token: String,
    pub default_conv_id: String,
    pub preload_js: String,
    static_cache: Mutex<HashMap<String, CachedStaticAsset>>,
}

impl ServerContext {
    pub fn new(sidecar_mode: bool) -> Self {
        capture_boot_exe_meta();
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        let ui_dir = env::var("CONTEXT_MONITOR_UI_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let p1 = exe_dir.join("..").join("sidecars").join("monitor");
                if p1.join("index.html").is_file() {
                    p1
                } else {
                    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                }
            });

        let preload_path = resolve_gemini_home()
            .join("config")
            .join("node_modules")
            .join("sidecar_sdk")
            .join("preload.js");
        let preload_js = if sidecar_mode {
            fs::read_to_string(&preload_path).unwrap_or_else(|_| {
                "window.sidecar = window.sidecar || { conversationId: '' };".to_string()
            })
        } else {
            "window.sidecar = window.sidecar || { conversationId: '' };".to_string()
        };

        Self {
            ui_dir,
            sidecar_mode,
            sidecar_token: if sidecar_mode {
                env::var("ANTIGRAVITY_SIDECAR_UI_TOKEN").unwrap_or_default()
            } else {
                String::new()
            },
            default_conv_id: env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default(),
            preload_js,
            static_cache: Mutex::new(HashMap::new()),
        }
    }

    fn load_static_cached(&self, filename: &str) -> std::io::Result<(Vec<u8>, String)> {
        let p = self.ui_dir.join(filename);
        let (len, mtime) = stat_size_mtime(&p).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("missing {filename}"))
        })?;
        if let Ok(guard) = self.static_cache.lock() {
            if let Some(hit) = guard.get(filename) {
                if hit.len == len && hit.mtime == mtime {
                    return Ok((hit.bytes.clone(), hit.etag.clone()));
                }
            }
        }
        let bytes = fs::read(&p)?;
        let etag = format!("\"{len:x}-{mtime:x}\"");
        if let Ok(mut guard) = self.static_cache.lock() {
            guard.insert(
                filename.to_string(),
                CachedStaticAsset {
                    mtime,
                    len,
                    etag: etag.clone(),
                    bytes: bytes.clone(),
                },
            );
        }
        Ok((bytes, etag))
    }
}

fn exec_agentapi(args: &[String], project_id: Option<&str>) -> Result<Value, String> {
    let exe = env::var("ANTIGRAVITY_AGENTAPI_EXE").ok();
    let mut cmd = if let Some(ref e) = exe {
        let mut c = Command::new(e);
        c.arg("agentapi");
        c
    } else {
        Command::new("agentapi")
    };
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(pid) = project_id {
        if !pid.is_empty() {
            cmd.env("ANTIGRAVITY_PROJECT_ID", pid);
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("调用 agentapi 失败: {e}"))?;

    // Wait with 15-second hard timeout so a hung child never leaks worker threads
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("调用 agentapi 超时 (15s)".to_string());
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("等待 agentapi 失败: {e}")),
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("读取 agentapi 输出失败: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("agentapi 退出码 {:?}: {stderr}", out.status.code()));
    }
    if stdout.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(stdout.trim()).map_err(|e| format!("解析 agentapi JSON 失败: {e}"))
    }
}

pub fn handle_api_route(
    pathname: &str,
    method: &str,
    data: &Value,
    default_conv_id: &str,
    sidecar_mode: bool,
) -> Option<Result<Value, String>> {
    match (method, pathname) {
        ("POST", "/_sidecar/send-message") => {
            if !sidecar_mode {
                return Some(Err("仅 Sidecar 模式允许调用 /_sidecar 代理接口".to_string()));
            }
            let cid = data.get("conversationId").and_then(|v| v.as_str()).unwrap_or("");
            let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
            if cid.is_empty() || cid.starts_with('-') {
                return Some(Err("无效 conversationId".to_string()));
            }
            let mut args = vec!["send-message".to_string()];
            if let Some(t) = data.get("title").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    args.push("--title".to_string());
                    args.push(t.to_string());
                }
            }
            args.push("--".to_string());
            args.push(cid.to_string());
            args.push(msg.to_string());
            let pid = data.get("projectId").and_then(|v| v.as_str());
            Some(exec_agentapi(&args, pid))
        }
        ("POST", "/_sidecar/new-conversation") => {
            if !sidecar_mode {
                return Some(Err("仅 Sidecar 模式允许调用 /_sidecar 代理接口".to_string()));
            }
            let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let model = data.get("model").and_then(|v| v.as_str()).unwrap_or("flash");
            let mut args = vec![
                "new-conversation".to_string(),
                "--model".to_string(),
                model.to_string(),
            ];
            if let Some(t) = data.get("title").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    args.push("--title".to_string());
                    args.push(t.to_string());
                }
            }
            args.push("--".to_string());
            args.push(msg.to_string());
            let pid = data.get("projectId").and_then(|v| v.as_str());
            Some(exec_agentapi(&args, pid))
        }
        ("POST", "/_sidecar/get-conversation-metadata") => {
            if !sidecar_mode {
                return Some(Err("仅 Sidecar 模式允许调用 /_sidecar 代理接口".to_string()));
            }
            let cid = data.get("conversationId").and_then(|v| v.as_str()).unwrap_or("");
            if cid.is_empty() || cid.starts_with('-') {
                return Some(Err("无效 conversationId".to_string()));
            }
            let args = vec![
                "get-conversation-metadata".to_string(),
                "--".to_string(),
                cid.to_string(),
            ];
            Some(exec_agentapi(&args, None))
        }
        ("GET", "/api/conversations") => {
            let limit = data
                .get("limit")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or_else(|| v.as_u64().map(|n| n as usize)))
                .unwrap_or(30)
                .clamp(5, 60);
            let active_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let list = list_local_conversations(limit, active_id);
            Some(Ok(json!({
                "activeConversationId": active_id,
                "conversations": list
            })))
        }
        ("GET", "/api/snapshot") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let client_etag = data.get("etag").and_then(|v| v.as_str()).unwrap_or("");

            // Fast-path unchanged check using fs metadata probe — zero SQLite snapshot deserialization!
            if !client_etag.is_empty() {
                if let Some((resolved_id, fast_etag)) = probe_conversation_fast_etag(conv_id) {
                    if client_etag == fast_etag {
                        let cfg = load_monitor_config();
                        let ws_key = data
                            .get("workspaceKey")
                            .and_then(|v| v.as_str())
                            .map(normalize_workspace_key)
                            .unwrap_or_default();
                        return Some(Ok(json!({
                            "unchanged": true,
                            "etag": fast_etag,
                            "conversationId": resolved_id,
                            "config": cfg,
                            "runtime": runtime_meta_json(),
                            "memorySummary": get_memory_summary_stats(&ws_key),
                            "cacheStats": get_local_cache_stats_with_cfg(&cfg),
                            "tokenSavings": get_token_savings_stats_with_cfg(&cfg, &resolved_id)
                        })));
                    }
                }
            }

            let mut snap = collect_conversation_snapshot(conv_id);
            let runtime_meta = runtime_meta_json();
            if let Some(m) = snap.as_object_mut() {
                m.insert("runtime".to_string(), runtime_meta.clone());
            }
            let found = snap.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
            let snap_etag = snap.get("etag").and_then(|v| v.as_str()).unwrap_or("");
            if found && !client_etag.is_empty() && client_etag == snap_etag {
                Some(Ok(json!({
                    "unchanged": true,
                    "etag": snap_etag,
                    "conversationId": snap["conversationId"],
                    "config": snap["config"],
                    "runtime": runtime_meta,
                    "memorySummary": snap["memorySummary"],
                    "cacheStats": snap["cacheStats"],
                    "tokenSavings": snap["tokenSavings"],
                    "tokenDiagnostics": snap["tokenDiagnostics"]
                })))
            } else {
                Some(Ok(snap))
            }
        }
        ("GET", "/api/hub") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let ws_key = data.get("workspaceKey").and_then(|v| v.as_str()).unwrap_or("");
            let scope_all = data.get("scope").and_then(|v| v.as_str()) == Some("all");
            let query = data.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let kind = data.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let limit = data
                .get("limit")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or_else(|| v.as_u64().map(|n| n as usize)))
                .unwrap_or(30);
            let cfg = load_monitor_config();
            let memories = search_memories(query, if scope_all { "" } else { ws_key }, kind, limit, true);
            Some(Ok(json!({
                "config": cfg,
                "runtime": runtime_meta_json(),
                "memorySummary": get_memory_summary_stats(ws_key),
                "memories": memories,
                "cacheStats": get_local_cache_stats_with_cfg(&cfg),
                "tokenSavings": get_token_savings_stats_with_cfg(&cfg, conv_id),
                "conversationId": conv_id
            })))
        }
        ("GET", "/api/map") => {
            let dir_raw = data
                .get("dir")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    data.get("workspaceKey")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "global")
                })
                .unwrap_or("");
            let root = if !dir_raw.is_empty() {
                PathBuf::from(dir_raw)
            } else {
                env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            };
            if !root.exists() {
                return Some(Err(format!("目标工作区目录不存在: {}", root.display())));
            }
            let query = data.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let max_files = data
                .get("maxFiles")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or_else(|| v.as_u64().map(|n| n as usize)))
                .unwrap_or(24)
                .clamp(1, 80);
            let max_syms = data
                .get("maxSyms")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or_else(|| v.as_u64().map(|n| n as usize)))
                .unwrap_or(8)
                .clamp(2, 30);
            let cfg = load_monitor_config();
            let mut res = build_workspace_symbol_map(&root, query, max_files, max_syms, &cfg);
            if let Some(m) = res.as_object_mut() {
                m.insert("cacheStats".to_string(), get_local_cache_stats_with_cfg(&cfg));
            }
            Some(Ok(res))
        }
        ("POST", "/api/config") => {
            let next_cfg = save_monitor_config(data);
            Some(Ok(json!({ "ok": true, "config": next_cfg })))
        }
        ("POST", "/api/compact/preview") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            Some(build_compacted_capsule(conv_id, "").map(|cap| {
                json!({
                    "ok": true,
                    "beforeTokens": cap.digest.used_tokens,
                    "afterTokens": cap.capsule_tokens,
                    "compressionRatioPct": (cap.compression_ratio_pct * 10.0).round() / 10.0,
                    "capsulePath": cap.capsule_path,
                    "markdown": cap.markdown
                })
            }))
        }
        ("POST", "/api/compact/execute") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let opts = RolloverOptions {
                handoff_path: data.get("handoffPath").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                custom_title: data.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                custom_model: data.get("model").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                custom_project_id: data.get("projectId").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                archive_old: data.get("archiveOld").and_then(|v| v.as_bool()),
                auto_start: data.get("autoStart").and_then(|v| v.as_bool()).unwrap_or(true),
                force: data.get("force").and_then(|v| v.as_bool()).unwrap_or(false),
                mode: "ui_rollover".to_string(),
                dry_run: data.get("dryRun").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            Some(execute_compacted_rollover(conv_id, opts))
        }
        ("POST", "/api/memory/extract") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let kind = data.get("kind").and_then(|v| v.as_str()).unwrap_or("checkpoint");
            let pin = data.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
            Some(match archive_session_memory(conv_id, kind, pin) {
                Some(m) => Ok(json!({ "ok": true, "memory": m })),
                None => Err("当前会话暂无可提炼的目标或文件改动".to_string()),
            })
        }
        ("POST", "/api/memory/save") => {
            let input = UpsertMemoryInput {
                id: data.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                workspace_key: data.get("workspaceKey").and_then(|v| v.as_str()).unwrap_or("global").to_string(),
                kind: data.get("kind").and_then(|v| v.as_str()).unwrap_or("note").to_string(),
                title: data.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                content: data.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                tags: data.get("tags").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                pinned: data.get("pinned").and_then(|v| v.as_bool()),
                source_conv_id: data
                    .get("sourceConvId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_conv_id)
                    .to_string(),
            };
            Some(upsert_memory(input).map(|m| json!({ "ok": true, "memory": m })))
        }
        ("POST", "/api/memory/pin") => {
            let id = data.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let pinned = data.get("pinned").and_then(|v| v.as_bool());
            let updated = toggle_pin_memory(id, pinned);
            Some(Ok(json!({ "ok": updated.is_some(), "memory": updated })))
        }
        ("POST", "/api/memory/delete") => {
            let id = data.get("id").and_then(|v| v.as_str()).unwrap_or("");
            Some(Ok(json!({ "ok": delete_memory(id) })))
        }
        ("POST", "/api/memory/prune") => {
            let mut res = prune_memories(data);
            let ws = data.get("workspaceKey").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(m) = res.as_object_mut() {
                m.insert("ok".to_string(), json!(true));
                m.insert("memorySummary".to_string(), get_memory_summary_stats(ws));
            }
            Some(Ok(res))
        }
        ("GET", "/api/savings") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let cfg = load_monitor_config();
            Some(Ok(json!({
                "ok": true,
                "config": cfg,
                "tokenSavings": get_token_savings_stats_with_cfg(&cfg, conv_id)
            })))
        }
        ("POST", "/api/savings/reset") => {
            let conv_id = data
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_conv_id);
            let cfg = load_monitor_config();
            let mut res = reset_token_savings();
            if let Some(m) = res.as_object_mut() {
                m.insert("tokenSavings".to_string(), get_token_savings_stats_with_cfg(&cfg, conv_id));
            }
            Some(Ok(res))
        }
        ("POST", "/api/cache/clear") => {
            let mode = data.get("mode").and_then(|v| v.as_str()).unwrap_or("all");
            let cfg = load_monitor_config();
            let mut res = clear_local_cache(mode);
            if let Some(m) = res.as_object_mut() {
                m.insert("ok".to_string(), json!(true));
                m.insert("cacheStats".to_string(), get_local_cache_stats_with_cfg(&cfg));
            }
            Some(Ok(res))
        }
        _ => None,
    }
}

fn write_http_response_with_etag(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    etag: Option<&str>,
) {
    let etag_hdr = etag.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-cache\r\n\
         X-Content-Type-Options: nosniff\r\n\
         {etag_hdr}\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) {
    write_http_response_with_etag(stream, status, reason, content_type, body, None);
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let bare = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

fn is_allowed_origin(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    if o.is_empty() || o == "null" {
        return true;
    }
    // Allow Antigravity / Electron embedded WebView custom schemes
    if o.starts_with("plugin://")
        || o.starts_with("antigravity://")
        || o.starts_with("vscode-webview://")
        || o.starts_with("app://")
        || o.starts_with("file://")
    {
        return true;
    }
    let rest = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"))
        .unwrap_or("");
    let host_port = rest.split('/').next().unwrap_or("");
    is_loopback_host(host_port)
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<Option<String>, ()> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().map_err(|_| ())?;
        if avail.is_empty() {
            if total == 0 {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(());
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        } else {
            let take = avail.len();
            if total + take > max_len {
                return Err(());
            }
            buf.extend_from_slice(avail);
            total += take;
            reader.consume(take);
        }
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn parse_query_params(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(
                url_decode_simple(&k.replace('+', " ")),
                url_decode_simple(&v.replace('+', " ")),
            );
        } else {
            map.insert(url_decode_simple(&pair.replace('+', " ")), String::new());
        }
    }
    map
}

fn handle_connection(mut stream: TcpStream, ctx: Arc<ServerContext>) {
    let _guard = ConnGuard;
    let deadline = Instant::now() + Duration::from_secs(8);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(6)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let req_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(Some(l)) => l,
        Ok(None) => return,
        Err(()) => {
            write_http_response(&mut stream, 431, "Request Header Fields Too Large", "application/json", br#"{"error":"request line too long"}"#);
            return;
        }
    };
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_ascii_uppercase();
    let target = parts[1];
    let (pathname, qs) = target.split_once('?').unwrap_or((target, ""));
    let query = parse_query_params(qs);

    let mut headers: HashMap<String, String> = HashMap::new();
    for _ in 0..MAX_HEADER_LINES {
        if Instant::now() > deadline {
            write_http_response(&mut stream, 408, "Request Timeout", "application/json", br#"{"error":"header timeout"}"#);
            return;
        }
        let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(()) => {
                write_http_response(&mut stream, 431, "Request Header Fields Too Large", "application/json", br#"{"error":"header too large"}"#);
                return;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    // Handle preflight OPTIONS cleanly
    if method == "OPTIONS" {
        write_http_response(&mut stream, 204, "No Content", "text/plain", b"");
        return;
    }

    let provided_token = headers
        .get("x-sidecar-token")
        .cloned()
        .or_else(|| query.get("token").cloned())
        .unwrap_or_default();
    let has_valid_sidecar_token = !ctx.sidecar_token.is_empty() && provided_token == ctx.sidecar_token;

    // DNS Rebinding & Cross-Site protection: require loopback Host and allowed Origin
    // (requests carrying a valid X-Sidecar-Token from host WebView are always trusted)
    if !has_valid_sidecar_token {
        if let Some(host) = headers.get("host") {
            if !is_loopback_host(host) {
                write_http_response(&mut stream, 403, "Forbidden", "application/json", br#"{"error":"invalid host"}"#);
                return;
            }
        }
        if let Some(origin) = headers.get("origin") {
            if !is_allowed_origin(origin) {
                write_http_response(&mut stream, 403, "Forbidden", "application/json", br#"{"error":"forbidden origin"}"#);
                return;
            }
        }
    }

    let raw_content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if raw_content_len > MAX_POST_BODY_BYTES {
        write_http_response(&mut stream, 413, "Payload Too Large", "application/json", br#"{"error":"payload too large"}"#);
        return;
    }

    let mut body_bytes = vec![0u8; raw_content_len];
    if raw_content_len > 0 && reader.read_exact(&mut body_bytes).is_err() {
        write_http_response(&mut stream, 400, "Bad Request", "application/json", br#"{"error":"incomplete body"}"#);
        return;
    }

    // Sidecar token check for non-GET routes (exact match with sidecar_sdk)
    if method != "GET" && pathname != "/preload.js" && !ctx.sidecar_token.is_empty() && !has_valid_sidecar_token {
        write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            "application/json",
            br#"{"error":"unauthorized"}"#,
        );
        return;
    }

    // Static pages & assets with in-memory mtime cache & ETag 304
    if method == "GET" {
        let if_none_match = headers.get("if-none-match").map(|s| s.as_str()).unwrap_or("");
        match pathname {
            "/" | "/index.html" => {
                match ctx.load_static_cached("index.html") {
                    Ok((bytes, etag)) => {
                        if if_none_match == etag {
                            write_http_response_with_etag(&mut stream, 304, "Not Modified", "text/html; charset=utf-8", b"", Some(&etag));
                        } else {
                            write_http_response_with_etag(&mut stream, 200, "OK", "text/html; charset=utf-8", &bytes, Some(&etag));
                        }
                    }
                    Err(e) => write_http_response(&mut stream, 500, "Internal Server Error", "text/plain", format!("Missing index.html: {e}").as_bytes()),
                }
                return;
            }
            "/preload.js" => {
                write_http_response(&mut stream, 200, "OK", "application/javascript; charset=utf-8", ctx.preload_js.as_bytes());
                return;
            }
            "/styles.css" => {
                match ctx.load_static_cached("styles.css") {
                    Ok((bytes, etag)) => {
                        if if_none_match == etag {
                            write_http_response_with_etag(&mut stream, 304, "Not Modified", "text/css; charset=utf-8", b"", Some(&etag));
                        } else {
                            write_http_response_with_etag(&mut stream, 200, "OK", "text/css; charset=utf-8", &bytes, Some(&etag));
                        }
                    }
                    Err(_) => write_http_response(&mut stream, 404, "Not Found", "text/plain", b"Not Found"),
                }
                return;
            }
            "/app.js" => {
                match ctx.load_static_cached("app.js") {
                    Ok((bytes, etag)) => {
                        if if_none_match == etag {
                            write_http_response_with_etag(&mut stream, 304, "Not Modified", "application/javascript; charset=utf-8", b"", Some(&etag));
                        } else {
                            write_http_response_with_etag(&mut stream, 200, "OK", "application/javascript; charset=utf-8", &bytes, Some(&etag));
                        }
                    }
                    Err(_) => write_http_response(&mut stream, 404, "Not Found", "text/plain", b"Not Found"),
                }
                return;
            }
            _ => {}
        }
    }

    // Build merged data object (query params + strict JSON body validation)
    let mut data_map = Map::new();
    for (k, v) in query {
        if !k.eq_ignore_ascii_case("token") {
            data_map.insert(k, Value::String(v));
        }
    }
    if !body_bytes.is_empty() {
        match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(Value::Object(obj)) => {
                for (k, v) in obj {
                    data_map.insert(k, v);
                }
            }
            _ => {
                write_http_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "application/json",
                    br#"{"error":"invalid JSON body"}"#,
                );
                return;
            }
        }
    }
    let data = Value::Object(data_map);

    match handle_api_route(pathname, &method, &data, &ctx.default_conv_id, ctx.sidecar_mode) {
        Some(Ok(val)) => {
            let body = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
            write_http_response(&mut stream, 200, "OK", "application/json; charset=utf-8", &body);
        }
        Some(Err(err_msg)) => {
            let body = serde_json::to_vec(&json!({ "error": err_msg })).unwrap_or_default();
            write_http_response(&mut stream, 500, "Internal Server Error", "application/json; charset=utf-8", &body);
        }
        None => {
            write_http_response(&mut stream, 404, "Not Found", "application/json", br#"{"error":"Not Found"}"#);
        }
    }
}

pub fn run_http_server(port: u16, sidecar_mode: bool) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let actual_port = listener.local_addr()?.port();
    if sidecar_mode {
        println!("[sidecar] listening on 127.0.0.1:{actual_port}");
    } else {
        println!("[context-monitor] standalone loopback server on http://127.0.0.1:{actual_port}");
    }
    let _ = std::io::stdout().flush();

    let ctx = Arc::new(ServerContext::new(sidecar_mode));

    // Gentle non-blocking background warmer for top 4 conversations (avoids startup CPU spike)
    thread::spawn(|| {
        thread::sleep(Duration::from_millis(600));
        let list = list_local_conversations(4, "");
        for item in list {
            let _ = collect_conversation_snapshot(&item.conversation_id);
            thread::sleep(Duration::from_millis(50));
        }
    });

    for mut stream in listener.incoming().flatten() {
        let prev = ACTIVE_CONNS.fetch_add(1, Ordering::Relaxed);
        if prev >= MAX_CONCURRENT_CONNS {
            ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
            write_http_response(
                &mut stream,
                503,
                "Service Unavailable",
                "application/json",
                br#"{"error":"too many concurrent requests"}"#,
            );
            continue;
        }
        let c = Arc::clone(&ctx);
        thread::spawn(move || handle_connection(stream, c));
    }
    Ok(())
}
