use crate::collector::{clean_snippet, collect_conversation_snapshot, locate_conversation_files};
use crate::proto::{decode_proto_lenient, extract_user_input, parse_step132_head_fast};
use crate::storage::{
    estimate_tokens_simple, get_store_dir, load_monitor_config, normalize_workspace_key,
    record_compaction_event, upsert_memory, MemoryRecord, UpsertMemoryInput,
};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HookState {
    pub warned_at_step: i64,
    pub split_prompted_at_step: i64,
    pub compacted_at_step: u64,
    pub compacted_at_bytes: u64,
    pub compacted_at_full_bytes: u64,
    pub compaction_count_seen: u64,
    pub peak_tokens: u64,
    pub last_known_tokens: u64,
    pub last_checked_step: i64,
    pub last_stop_step: i64,
    pub last_db_sig: String,
    pub is_main_session: Option<bool>,
    pub split_to_conversation_id: Option<String>,
    pub split_to_title: Option<String>,
    pub split_at: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for HookState {
    fn default() -> Self {
        Self {
            warned_at_step: -1,
            split_prompted_at_step: -1,
            compacted_at_step: 0,
            compacted_at_bytes: 0,
            compacted_at_full_bytes: 0,
            compaction_count_seen: 0,
            peak_tokens: 0,
            last_known_tokens: 0,
            last_checked_step: -1,
            last_stop_step: -1,
            last_db_sig: String::new(),
            is_main_session: None,
            split_to_conversation_id: None,
            split_to_title: None,
            split_at: None,
            extra: serde_json::Map::new(),
        }
    }
}

pub fn load_hook_state(conv_id: &str) -> HookState {
    if conv_id.is_empty() {
        return HookState::default();
    }
    let p = get_store_dir().join(format!("hook_state_{conv_id}.json"));
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_hook_state(conv_id: &str, state: &HookState) {
    if conv_id.is_empty() {
        return;
    }
    let dir = get_store_dir();
    let p = dir.join(format!("hook_state_{conv_id}.json"));
    let tmp = dir.join(format!("hook_state_{conv_id}.json.tmp.{}", std::process::id()));
    if let Ok(body) = serde_json::to_string_pretty(state) {
        if fs::write(&tmp, body).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

pub fn format_conversation_link(title: &str, id: &str) -> String {
    let safe_title = title.replace(['[', ']'], "");
    format!("[{safe_title}](conversation://{id})")
}

pub fn next_part_title(raw_title: &str) -> String {
    let t = raw_title.trim();
    if let Some(pos) = t.rfind("(Part ") {
        if t.ends_with(')') {
            let num_str = &t[pos + 6..t.len() - 1];
            if let Ok(n) = num_str.trim().parse::<u32>() {
                return format!("{}(Part {})", &t[..pos], n + 1);
            }
        }
    }
    format!("{t} (Part 2)")
}

pub fn resolve_model_alias(model_id: &str, model_label: &str, fallback: &str) -> String {
    let combined = format!("{model_id} {model_label}").to_ascii_lowercase();
    if combined.contains("flash-lite") || combined.contains("flash_lite") {
        "flash_lite".to_string()
    } else if combined.contains("flash") {
        "flash".to_string()
    } else if !model_label.trim().is_empty() && model_label != "Unknown Model" {
        model_label.trim().to_string()
    } else if !fallback.trim().is_empty() {
        fallback.trim().to_string()
    } else {
        "pro".to_string()
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SessionDigest {
    pub conversation_id: String,
    pub title: String,
    pub project_id: String,
    pub workspace_key: String,
    pub model_id: String,
    pub model_label: String,
    pub is_subagent: bool,
    pub used_tokens: u64,
    pub turn_count: u64,
    pub total_steps: i64,
    pub transcript_bytes: u64,
    pub full_transcript_bytes: u64,
    pub default_handoff_path: String,
    pub user_goals: Vec<String>,
    pub edited_files: Vec<String>,
}

pub fn extract_structured_digest(conv_id: &str) -> Option<SessionDigest> {
    let snap = collect_conversation_snapshot(conv_id);
    if snap.get("found").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let cid = snap.get("conversationId").and_then(|v| v.as_str())?.to_string();
    let files = locate_conversation_files(&cid)?;

    let mut user_goals = Vec::new();
    let mut edited_files = Vec::new();
    let mut edited_seen = HashSet::new();
    let mut total_steps = 0i64;

    if files.db_path.is_file() {
        if let Ok(conn) = Connection::open_with_flags(
            &files.db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = conn.busy_timeout(Duration::from_millis(300));
            total_steps = conn
                .query_row("SELECT COUNT(*) FROM steps", [], |r| r.get::<_, i64>(0))
                .unwrap_or(0);

            if let Ok(mut stmt) = conn.prepare(
                "SELECT step_type, SUBSTR(step_payload, 1, 4096) FROM steps WHERE step_type IN (14, 132) ORDER BY idx ASC",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
                }) {
                    for row in rows.flatten() {
                        let (st, blob_opt) = row;
                        let blob = blob_opt.as_deref().unwrap_or(&[]);
                        if st == 14 {
                            let p = decode_proto_lenient(blob, 3, true);
                            let (txt, _) = extract_user_input(&p);
                            let clean = clean_snippet(&txt, 160);
                            if clean.chars().count() >= 4 && user_goals.len() < 8 {
                                user_goals.push(clean);
                            }
                        } else if st == 132 {
                            if let Some(fast) = parse_step132_head_fast(blob) {
                                if matches!(
                                    fast.tool_name.as_str(),
                                    "write_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content"
                                ) {
                                    if let Ok(args_v) = serde_json::from_str::<Value>(&fast.args_prefix) {
                                        for k in ["Path", "path", "TargetFile"] {
                                            if let Some(fp) = args_v.get(k).and_then(|v| v.as_str()) {
                                                let norm = fp.replace('\\', "/");
                                                if edited_seen.insert(norm.clone()) && edited_files.len() < 30 {
                                                    edited_files.push(norm);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let default_handoff = files
        .brain_dir
        .join("scratch")
        .join("handoff.md")
        .display()
        .to_string()
        .replace('\\', "/");

    Some(SessionDigest {
        conversation_id: cid,
        title: snap.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        project_id: snap.get("projectId").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        workspace_key: normalize_workspace_key(
            snap.get("workspaceUris").and_then(|v| v.as_str()).unwrap_or(""),
        ),
        model_id: snap.get("modelId").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        model_label: snap.get("modelLabel").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        is_subagent: snap.get("isSubagent").and_then(|v| v.as_bool()).unwrap_or(false),
        used_tokens: snap.pointer("/window/usedTokens").and_then(|v| v.as_u64()).unwrap_or(0),
        turn_count: snap.pointer("/window/turnCount").and_then(|v| v.as_u64()).unwrap_or(0),
        total_steps,
        transcript_bytes: snap.pointer("/audit/transcriptBytes").and_then(|v| v.as_u64()).unwrap_or(0),
        full_transcript_bytes: snap.pointer("/audit/fullTranscriptBytes").and_then(|v| v.as_u64()).unwrap_or(0),
        default_handoff_path: default_handoff,
        user_goals,
        edited_files,
    })
}

pub fn archive_session_memory(conv_id: &str, kind: &str, pin: bool) -> Option<MemoryRecord> {
    let digest = extract_structured_digest(conv_id)?;
    if digest.user_goals.is_empty() && digest.edited_files.is_empty() {
        return None;
    }
    let short_id: String = digest.conversation_id.chars().take(8).collect();
    let title = format!("{} ({short_id})", digest.title);
    let mut lines = Vec::new();
    if !digest.user_goals.is_empty() {
        lines.push(format!("目标: {}", digest.user_goals.join(" | ")));
    }
    if !digest.edited_files.is_empty() {
        lines.push(format!("改动文件({}): {}", digest.edited_files.len(), digest.edited_files.join(", ")));
    }
    lines.push(format!(
        "负载: {:.1}K tok · {} 轮 · {} 步",
        digest.used_tokens as f64 / 1000.0,
        digest.turn_count,
        digest.total_steps
    ));

    upsert_memory(UpsertMemoryInput {
        id: String::new(),
        workspace_key: digest.workspace_key,
        kind: kind.to_string(),
        title,
        content: lines.join("\n"),
        tags: format!("auto,{kind}"),
        pinned: if pin { Some(true) } else { None },
        source_conv_id: digest.conversation_id,
    })
    .ok()
}

pub struct CompactedCapsule {
    pub digest: SessionDigest,
    pub markdown: String,
    pub capsule_tokens: i64,
    pub capsule_path: String,
    pub has_explicit_handoff: bool,
    pub compression_ratio_pct: f64,
}

pub fn build_compacted_capsule(conv_id: &str, handoff_path: &str) -> Result<CompactedCapsule, String> {
    let digest = extract_structured_digest(conv_id)
        .ok_or_else(|| format!("未找到会话 {conv_id} 的轨迹数据"))?;
    let short_id: String = digest.conversation_id.chars().take(8).collect();
    let link = format_conversation_link(&digest.title, &digest.conversation_id);

    let effective_handoff = if !handoff_path.trim().is_empty() {
        handoff_path.trim().to_string()
    } else {
        digest.default_handoff_path.clone()
    };
    let explicit_text = fs::read_to_string(&effective_handoff).ok().filter(|s| !s.trim().is_empty());
    let has_explicit = explicit_text.is_some();

    let mut md = String::new();
    md.push_str(&format!("# 本地无损压缩延续上下文（源自 {link} · `{short_id}`）\n\n"));
    md.push_str(&format!(
        "> 原会话负载：`{:.1}K / 1.00M` ({:.1}%, 共 {} 轮)。\n\n",
        digest.used_tokens as f64 / 1000.0,
        digest.used_tokens as f64 / 10_000.0,
        digest.turn_count
    ));
    if let Some(h_txt) = explicit_text {
        let norm_h = effective_handoff.replace('\\', "/");
        md.push_str(&format!("- 交接文档：[handoff.md](file:///{norm_h})\n\n## 交接文档详情\n\n{h_txt}\n"));
    } else {
        if !digest.user_goals.is_empty() {
            md.push_str("## 核心目标与指令\n");
            for g in &digest.user_goals {
                md.push_str(&format!("- {g}\n"));
            }
            md.push('\n');
        }
        if !digest.edited_files.is_empty() {
            md.push_str("## 已改动文件\n");
            for f in &digest.edited_files {
                md.push_str(&format!("- `{f}`\n"));
            }
            md.push('\n');
        }
    }

    let capsule_path = Path::new(&digest.default_handoff_path)
        .parent()
        .map(|p| p.join("compacted_capsule.md"))
        .unwrap_or_else(|| get_store_dir().join(format!("capsule_{short_id}.md")));
    if let Some(parent) = capsule_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&capsule_path, &md);

    let capsule_tokens = estimate_tokens_simple(&md);
    let ratio = if digest.used_tokens > 0 {
        ((1.0 - (capsule_tokens as f64) / (digest.used_tokens as f64)) * 100.0).max(0.0)
    } else {
        0.0
    };

    Ok(CompactedCapsule {
        digest,
        markdown: md,
        capsule_tokens,
        capsule_path: capsule_path.display().to_string().replace('\\', "/"),
        has_explicit_handoff: has_explicit,
        compression_ratio_pct: ratio,
    })
}

pub fn call_local_ls(method: &str, body: &Value, timeout_ms: u64) -> Result<Value, String> {
    let addr = env::var("ANTIGRAVITY_LS_ADDRESS")
        .map_err(|_| "当前环境缺少 ANTIGRAVITY_LS_ADDRESS".to_string())?;
    let csrf = env::var("ANTIGRAVITY_CSRF_TOKEN")
        .map_err(|_| "当前环境缺少 ANTIGRAVITY_CSRF_TOKEN".to_string())?;

    let (host, port_str) = addr
        .rsplit_once(':')
        .ok_or_else(|| format!("无效 LS 地址: {addr}"))?;
    if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
        return Err(format!("安全拦截：拒绝非本机地址 {addr}"));
    }
    let port: u16 = port_str.parse().map_err(|_| format!("无效端口: {port_str}"))?;
    let sock_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(timeout_ms.min(3000)))
        .map_err(|e| format!("连接 LS 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let body_str = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
    let req = format!(
        "POST /product.v1.ConversationService/{method} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: application/json\r\n\
         Connect-Protocol-Version: 1\r\n\
         x-antigravity-csrf-token: {csrf}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        body_str.len(),
        body_str
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送 LS 请求失败: {e}"))?;

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let raw_str = String::from_utf8_lossy(&raw);
    let (head, resp_body) = raw_str
        .split_once("\r\n\r\n")
        .ok_or_else(|| "LS 响应格式异常".to_string())?;

    let status_code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let decoded_body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(resp_body)
    } else {
        resp_body.to_string()
    };

    if !(200..300).contains(&status_code) {
        return Err(format!("ConversationService/{method} HTTP {status_code}: {decoded_body}"));
    }
    if decoded_body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(decoded_body.trim())
        .map_err(|e| format!("解析 LS 响应 JSON 失败: {e}"))
}

fn decode_chunked(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        let Some((len_line, after)) = rest.split_once("\r\n") else {
            break;
        };
        let Ok(n) = usize::from_str_radix(len_line.trim(), 16) else {
            break;
        };
        if n == 0 || after.len() < n {
            break;
        }
        out.push_str(&after[..n]);
        rest = after[n..].strip_prefix("\r\n").unwrap_or(&after[n..]);
    }
    out
}

pub fn list_running_child_subagents(conv_id: &str) -> Vec<(String, String)> {
    let Ok(resp) = call_local_ls(
        "ListConversations",
        &json!({ "parentConversationId": conv_id, "pageSize": 50, "includeArchived": false }),
        1200,
    ) else {
        return Vec::new();
    };
    resp.get("conversations")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|c| c.pointer("/state/runState").and_then(|v| v.as_str()) == Some("RUN_STATE_RUNNING"))
                .filter_map(|c| {
                    let id = c.get("id")?.as_str()?.to_string();
                    let title = c
                        .pointer("/annotations/title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Subagent")
                        .to_string();
                    Some((id, title))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Default)]
pub struct RolloverOptions {
    pub handoff_path: String,
    pub custom_title: String,
    pub custom_model: String,
    pub custom_project_id: String,
    pub archive_old: Option<bool>,
    pub auto_start: bool,
    pub force: bool,
    pub mode: String,
    pub dry_run: bool,
}

pub fn execute_compacted_rollover(conv_id: &str, opts: RolloverOptions) -> Result<Value, String> {
    let cfg = load_monitor_config();
    let should_archive = opts.archive_old.unwrap_or(cfg.archive_old_on_rollover);
    let mut state = load_hook_state(conv_id);

    let digest_preview = extract_structured_digest(conv_id);
    if !opts.force && !opts.dry_run {
        if let Some(ref d) = digest_preview {
            if d.is_subagent {
                return Err(format!("当前会话 ({conv_id}) 是子智能体，禁止直接拆分顶层会话（可传 --force 覆盖）。"));
            }
        }
        if let Some(ref existing_id) = state.split_to_conversation_id {
            if !existing_id.is_empty() {
                let title = state.split_to_title.clone().unwrap_or_else(|| "延续会话".to_string());
                return Ok(json!({
                    "ok": true,
                    "status": "already_split",
                    "oldConversationId": conv_id,
                    "newConversationId": existing_id,
                    "newTitle": title,
                    "conversationLink": format_conversation_link(&title, existing_id),
                    "beforeTokens": digest_preview.as_ref().map(|d| d.used_tokens).unwrap_or(0),
                    "afterTokens": 0,
                    "compressionRatioPct": 0
                }));
            }
        }
        if cfg.block_on_running_subagents {
            let children = list_running_child_subagents(conv_id);
            if !children.is_empty() {
                let ids: Vec<String> = children.iter().map(|(id, _)| id.chars().take(8).collect()).collect();
                return Err(format!(
                    "检测到 {} 个子智能体仍在运行中 ({})，请等待其完成后再执行拆分续接。",
                    children.len(),
                    ids.join(", ")
                ));
            }
        }
    }

    let archived = archive_session_memory(conv_id, "checkpoint", false);
    let mem_id = archived.as_ref().map(|m| m.id.clone()).unwrap_or_default();
    let capsule = build_compacted_capsule(conv_id, &opts.handoff_path)?;
    let new_title = if !opts.custom_title.trim().is_empty() {
        opts.custom_title.trim().to_string()
    } else {
        next_part_title(&capsule.digest.title)
    };
    let raw_proj = if !opts.custom_project_id.trim().is_empty() {
        opts.custom_project_id.trim().to_string()
    } else {
        capsule.digest.project_id.clone()
    };
    let project_id = if raw_proj == "outside-of-project" { String::new() } else { raw_proj };
    let requested_model = if !opts.custom_model.trim().is_empty() {
        opts.custom_model.trim().to_string()
    } else {
        resolve_model_alias(&capsule.digest.model_id, &capsule.digest.model_label, &cfg.fallback_model)
    };

    let mut create_payload = json!({
        "title": new_title,
        "model": requested_model,
        "tags": ["auto-split", "context-compacted"]
    });
    if !project_id.is_empty() {
        create_payload["projectId"] = json!(project_id);
    }
    if opts.auto_start {
        create_payload["prompt"] = json!([{ "text": capsule.markdown }]);
    }

    if opts.dry_run {
        return Ok(json!({
            "ok": true,
            "status": "ok",
            "dryRun": true,
            "requestedModel": requested_model,
            "fallbackModel": cfg.fallback_model,
            "handoffExists": capsule.has_explicit_handoff,
            "beforeTokens": capsule.digest.used_tokens,
            "afterTokens": capsule.capsule_tokens,
            "compressionRatioPct": (capsule.compression_ratio_pct * 10.0).round() / 10.0,
            "capsulePath": capsule.capsule_path,
            "memoryId": mem_id,
            "createPayload": create_payload
        }));
    }

    let mut effective_model = requested_model.clone();
    let created = match call_local_ls("CreateConversation", &create_payload, 6000) {
        Ok(v) => v,
        Err(_) => {
            effective_model = cfg.fallback_model.clone();
            create_payload["model"] = json!(effective_model);
            call_local_ls("CreateConversation", &create_payload, 6000)?
        }
    };

    let new_conv_id = created
        .pointer("/conversation/id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if new_conv_id.is_empty() {
        return Err("CreateConversation 未返回新会话 ID".to_string());
    }

    if should_archive {
        let _ = call_local_ls(
            "UpdateConversation",
            &json!({ "conversationId": conv_id, "annotations": { "archived": true } }),
            3000,
        );
    }

    state.split_to_conversation_id = Some(new_conv_id.clone());
    state.split_to_title = Some(new_title.clone());
    state.split_at = Some(Utc::now().to_rfc3339());
    save_hook_state(conv_id, &state);

    let preview: String = capsule.markdown.chars().take(360).collect();
    record_compaction_event(
        conv_id,
        &new_conv_id,
        &opts.mode,
        capsule.digest.used_tokens,
        capsule.capsule_tokens as u64,
        &mem_id,
        &preview,
    );

    Ok(json!({
        "ok": true,
        "status": "ok",
        "oldConversationId": conv_id,
        "newConversationId": new_conv_id,
        "newTitle": new_title,
        "model": effective_model,
        "conversationLink": format_conversation_link(&new_title, &new_conv_id),
        "beforeTokens": capsule.digest.used_tokens,
        "afterTokens": capsule.capsule_tokens,
        "compressionRatioPct": (capsule.compression_ratio_pct * 10.0).round() / 10.0,
        "memoryId": mem_id,
        "capsulePath": capsule.capsule_path
    }))
}
