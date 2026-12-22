use crate::collector::{collect_conversation_snapshot, list_local_conversations};
use crate::compactor::{
    archive_session_memory, build_compacted_capsule, execute_compacted_rollover, RolloverOptions,
};
use crate::storage::{
    clear_local_cache, delete_memory, get_local_cache_stats, get_memory_summary_stats,
    load_monitor_config, prune_memories, resolve_gemini_home, save_monitor_config, search_memories,
    toggle_pin_memory, upsert_memory, url_decode_simple, UpsertMemoryInput,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct ServerContext {
    pub ui_dir: PathBuf,
    pub sidecar_token: String,
    pub default_conv_id: String,
    pub preload_js: String,
}

impl ServerContext {
    pub fn new(sidecar_mode: bool) -> Self {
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
            sidecar_token: if sidecar_mode {
                env::var("ANTIGRAVITY_SIDECAR_UI_TOKEN").unwrap_or_default()
            } else {
                String::new()
            },
            default_conv_id: env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default(),
            preload_js,
        }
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

    let out = cmd
        .output()
        .map_err(|e| format!("调用 agentapi 失败: {e}"))?;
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
) -> Option<Result<Value, String>> {
    match (method, pathname) {
        ("POST", "/_sidecar/send-message") => {
            let cid = data.get("conversationId").and_then(|v| v.as_str()).unwrap_or("");
            let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let mut args = vec!["send-message".to_string()];
            if let Some(t) = data.get("title").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    args.push("--title".to_string());
                    args.push(t.to_string());
                }
            }
            args.push(cid.to_string());
            args.push(msg.to_string());
            let pid = data.get("projectId").and_then(|v| v.as_str());
            Some(exec_agentapi(&args, pid))
        }
        ("POST", "/_sidecar/new-conversation") => {
            let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let model = data.get("model").and_then(|v| v.as_str()).unwrap_or("flash");
            let args = vec![
                "new-conversation".to_string(),
                "--model".to_string(),
                model.to_string(),
                msg.to_string(),
            ];
            let pid = data.get("projectId").and_then(|v| v.as_str());
            Some(exec_agentapi(&args, pid))
        }
        ("POST", "/_sidecar/get-conversation-metadata") => {
            let cid = data.get("conversationId").and_then(|v| v.as_str()).unwrap_or("");
            let args = vec!["get-conversation-metadata".to_string(), cid.to_string()];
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
            let snap = collect_conversation_snapshot(conv_id);
            let found = snap.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
            let snap_etag = snap.get("etag").and_then(|v| v.as_str()).unwrap_or("");
            if found && !client_etag.is_empty() && client_etag == snap_etag {
                Some(Ok(json!({
                    "unchanged": true,
                    "etag": snap_etag,
                    "conversationId": snap["conversationId"],
                    "config": snap["config"],
                    "memorySummary": snap["memorySummary"],
                    "cacheStats": snap["cacheStats"]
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
            let memories = search_memories(query, if scope_all { "" } else { ws_key }, kind, limit, true);
            Some(Ok(json!({
                "config": load_monitor_config(),
                "memorySummary": get_memory_summary_stats(ws_key),
                "memories": memories,
                "cacheStats": get_local_cache_stats(),
                "conversationId": conv_id
            })))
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
        ("POST", "/api/cache/clear") => {
            let mode = data.get("mode").and_then(|v| v.as_str()).unwrap_or("all");
            let mut res = clear_local_cache(mode);
            if let Some(m) = res.as_object_mut() {
                m.insert("ok".to_string(), json!(true));
                m.insert("cacheStats".to_string(), get_local_cache_stats());
            }
            Some(Ok(res))
        }
        _ => None,
    }
}

fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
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
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_ascii_uppercase();
    let target = parts[1];
    let (pathname, qs) = target.split_once('?').unwrap_or((target, ""));
    let query = parse_query_params(qs);

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
        .min(8 * 1024 * 1024);

    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body_bytes).is_err() {
        write_http_response(&mut stream, 400, "Bad Request", "application/json", br#"{"error":"incomplete body"}"#);
        return;
    }

    // Sidecar token check for non-GET routes (exact match with sidecar_sdk)
    if method != "GET" && pathname != "/preload.js" && !ctx.sidecar_token.is_empty() {
        let provided = headers
            .get("x-sidecar-token")
            .cloned()
            .or_else(|| query.get("token").cloned())
            .unwrap_or_default();
        if provided != ctx.sidecar_token {
            write_http_response(
                &mut stream,
                401,
                "Unauthorized",
                "application/json",
                br#"{"error":"unauthorized"}"#,
            );
            return;
        }
    }

    // Static pages & assets
    if method == "GET" {
        match pathname {
            "/" | "/index.html" => {
                match fs::read(ctx.ui_dir.join("index.html")) {
                    Ok(bytes) => write_http_response(&mut stream, 200, "OK", "text/html; charset=utf-8", &bytes),
                    Err(e) => write_http_response(&mut stream, 500, "Internal Server Error", "text/plain", format!("Missing index.html: {e}").as_bytes()),
                }
                return;
            }
            "/preload.js" => {
                write_http_response(&mut stream, 200, "OK", "application/javascript; charset=utf-8", ctx.preload_js.as_bytes());
                return;
            }
            "/styles.css" => {
                match fs::read(ctx.ui_dir.join("styles.css")) {
                    Ok(bytes) => write_http_response(&mut stream, 200, "OK", "text/css; charset=utf-8", &bytes),
                    Err(_) => write_http_response(&mut stream, 404, "Not Found", "text/plain", b"Not Found"),
                }
                return;
            }
            "/app.js" => {
                match fs::read(ctx.ui_dir.join("app.js")) {
                    Ok(bytes) => write_http_response(&mut stream, 200, "OK", "application/javascript; charset=utf-8", &bytes),
                    Err(_) => write_http_response(&mut stream, 404, "Not Found", "text/plain", b"Not Found"),
                }
                return;
            }
            _ => {}
        }
    }

    // Build merged data object (query params + JSON body)
    let mut data_map = Map::new();
    for (k, v) in query {
        if !k.eq_ignore_ascii_case("token") {
            data_map.insert(k, Value::String(v));
        }
    }
    if !body_bytes.is_empty() {
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&body_bytes) {
            for (k, v) in obj {
                data_map.insert(k, v);
            }
        }
    }
    let data = Value::Object(data_map);

    match handle_api_route(pathname, &method, &data, &ctx.default_conv_id) {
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

    // Non-blocking background warmer for top conversations
    thread::spawn(|| {
        thread::sleep(Duration::from_millis(250));
        let list = list_local_conversations(8, "");
        for item in list {
            let _ = collect_conversation_snapshot(&item.conversation_id);
            thread::sleep(Duration::from_millis(20));
        }
    });

    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            let c = Arc::clone(&ctx);
            thread::spawn(move || handle_connection(stream, c));
        }
    }
    Ok(())
}
