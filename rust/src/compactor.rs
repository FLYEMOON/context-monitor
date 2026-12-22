use crate::collector::{clean_snippet, collect_conversation_snapshot, locate_conversation_files};
use crate::proto::{
    decode_proto_lenient, extract_json_string_field_lenient, extract_step_error,
    extract_user_input, parse_step132_head_fast,
};
use crate::storage::{
    estimate_tokens_simple, find_existing_compaction_target, get_store_dir, kv_state_get,
    kv_state_update, load_monitor_config, normalize_workspace_key, record_compaction_event,
    record_token_saving, resolve_gemini_home, strip_part_suffix, upsert_memory, MemoryRecord,
    UpsertMemoryInput,
};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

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
    pub split_notified_user: bool,
    pub session_start_injected: bool,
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
            split_notified_user: false,
            session_start_injected: false,
            extra: serde_json::Map::new(),
        }
    }
}

/// Cache valid loopback LS address + CSRF token from Hook/CLI env so Sidecar UI & Stop hooks
/// can reliably call ConversationService even when env vars are not forwarded to their process.
pub fn cache_ls_endpoint_from_env() {
    let Ok(addr) = env::var("ANTIGRAVITY_LS_ADDRESS") else {
        return;
    };
    let Ok(csrf) = env::var("ANTIGRAVITY_CSRF_TOKEN") else {
        return;
    };
    let a = addr.trim();
    let t = csrf.trim();
    if a.is_empty() || t.is_empty() {
        return;
    }
    let payload = json!({ "addr": a, "csrf": t }).to_string();
    let _ = kv_state_update("ls_runtime_endpoint", |cur| {
        if cur.as_deref() == Some(payload.as_str()) {
            (None, ())
        } else {
            (Some(payload), ())
        }
    });
}

fn load_cached_ls_endpoint() -> Option<(String, String)> {
    let raw = kv_state_get("ls_runtime_endpoint")?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let addr = v.get("addr")?.as_str()?.trim().to_string();
    let csrf = v.get("csrf")?.as_str()?.trim().to_string();
    if addr.is_empty() || csrf.is_empty() {
        None
    } else {
        Some((addr, csrf))
    }
}

pub fn load_hook_state(conv_id: &str) -> HookState {
    if conv_id.is_empty() {
        return HookState::default();
    }
    let kv_key = format!("hook_state:{conv_id}");
    if let Some(raw) = kv_state_get(&kv_key) {
        if let Ok(st) = serde_json::from_str::<HookState>(&raw) {
            return st;
        }
    }
    // Backward-compatible read from legacy JSON file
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
    let kv_key = format!("hook_state:{conv_id}");
    if let Ok(body) = serde_json::to_string(state) {
        let _ = kv_state_update(&kv_key, |_| (Some(body), ()));
    }
}

pub fn format_conversation_link(title: &str, id: &str) -> String {
    let safe_title = title.replace(['[', ']'], "");
    format!("[{safe_title}](conversation://{id})")
}

pub fn unwrap_continuation_goals(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.contains("本地无损压缩延续上下文") {
        let clean = clean_snippet(trimmed, 160);
        return if clean.chars().count() >= 4 {
            vec![clean]
        } else {
            Vec::new()
        };
    }

    let mut out = Vec::new();
    let mut in_goal_section = false;
    let mut in_handoff_section = false;
    for line in trimmed.lines() {
        let t = line.trim();
        if t.is_empty()
            || t.starts_with("# 本地无损压缩延续上下文")
            || t.starts_with("> 原会话负载")
            || t.starts_with("- 交接文档：")
        {
            continue;
        }
        if t.starts_with("## ") {
            in_goal_section = t.contains("核心目标") || t.contains("指令") || t.contains("下一步") || t.contains("待办");
            in_handoff_section = t.contains("交接文档详情");
            continue;
        }
        if !in_goal_section && !in_handoff_section {
            continue;
        }
        let bullet = t
            .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | '#') || c.is_whitespace())
            .trim();
        if bullet.is_empty()
            || bullet.starts_with("本地无损压缩延续上下文")
            || bullet.starts_with("原会话负载")
            || bullet.contains("conversation://")
        {
            continue;
        }
        let clean = clean_snippet(bullet, 160);
        if clean.chars().count() >= 4 {
            out.push(clean);
            if out.len() >= 4 {
                break;
            }
        }
    }
    out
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
    let id = model_id.trim();
    let combined = format!("{id} {model_label}").to_ascii_lowercase();
    if combined.contains("flash-lite") || combined.contains("flash_lite") {
        "flash_lite".to_string()
    } else if combined.contains("flash") {
        "flash".to_string()
    } else if !id.is_empty() && !id.contains(' ') {
        // ConversationService expects a tier alias or raw model_id (NOT display label with spaces/parens)
        id.to_string()
    } else if combined.contains("gemini") && combined.contains("pro") {
        "pro".to_string()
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
    pub recent_commands: Vec<String>,
    pub last_assistant_summary: String,
    pub recent_errors: Vec<String>,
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
    let mut recent_commands = Vec::new();
    let mut last_assistant_summary = String::new();
    let mut recent_errors = Vec::new();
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
                "SELECT idx, step_type, SUBSTR(step_payload, 1, 8192) FROM steps WHERE step_type IN (14, 15, 17, 132) ORDER BY idx ASC",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<Vec<u8>>>(2)?,
                    ))
                }) {
                    let mut all_goals: Vec<String> = Vec::new();
                    let mut goal_seen: HashSet<String> = HashSet::new();
                    let mut all_cmds: Vec<String> = Vec::new();
                    let mut all_errs: Vec<String> = Vec::new();
                    for row in rows.flatten() {
                        let (idx, st, blob_opt) = row;
                        let blob = blob_opt.as_deref().unwrap_or(&[]);
                        if st == 14 {
                            let p = decode_proto_lenient(blob, 3, true);
                            let (txt, _) = extract_user_input(&p);
                            for g in unwrap_continuation_goals(&txt) {
                                let k = g.to_ascii_lowercase();
                                if goal_seen.insert(k) {
                                    all_goals.push(g);
                                }
                            }
                        } else if st == 15 {
                            let p = decode_proto_lenient(blob, 3, true);
                            let p20 = p.get("20").unwrap_or(&Value::Null);
                            let has_tool_calls = p20
                                .get("7")
                                .map(|v| match v {
                                    Value::Array(a) => !a.is_empty(),
                                    Value::Null => false,
                                    _ => true,
                                })
                                .unwrap_or(false);
                            if !has_tool_calls {
                                let reply_txt = p20
                                    .get("1")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| p20.get("2").and_then(|v| v.as_str()))
                                    .unwrap_or("");
                                let s = clean_snippet(reply_txt, 360);
                                if s.chars().count() >= 12 {
                                    last_assistant_summary = s;
                                }
                            }
                        } else if st == 17 {
                            let p = decode_proto_lenient(blob, 3, true);
                            if let Some(err) = extract_step_error(&p, idx) {
                                let src = if !err.detail.is_empty() {
                                    &err.detail
                                } else {
                                    &err.summary
                                };
                                let s = clean_snippet(src, 140);
                                if !s.is_empty() {
                                    all_errs.push(format!("Step #{idx}: {s}"));
                                }
                            }
                        } else if st == 132 {
                            if let Some(fast) = parse_step132_head_fast(blob) {
                                if matches!(
                                    fast.tool_name.as_str(),
                                    "write_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content"
                                ) {
                                    let path_opt = if !fast.extracted_path.is_empty() {
                                        Some(fast.extracted_path)
                                    } else {
                                        extract_json_string_field_lenient(
                                            &fast.args_prefix,
                                            &["Path", "path", "TargetFile", "AbsolutePath"],
                                        )
                                    };
                                    if let Some(fp) = path_opt {
                                        let norm = fp.replace('\\', "/");
                                        if edited_seen.insert(norm.clone()) && edited_files.len() < 30 {
                                            edited_files.push(norm);
                                        }
                                    }
                                } else if fast.tool_name == "run_command" {
                                    let summary = extract_json_string_field_lenient(
                                        &fast.args_prefix,
                                        &["toolSummary", "CommandLine", "commandLine"],
                                    )
                                    .unwrap_or_default();
                                    let clean_cmd = clean_snippet(&summary, 110);
                                    if !clean_cmd.is_empty() {
                                        all_cmds.push(clean_cmd);
                                    }
                                }
                            }
                        }
                    }
                    // Keep first 2 initial goals + last 6 recent directives so long sessions preserve latest context
                    if all_goals.len() <= 8 {
                        user_goals = all_goals;
                    } else {
                        user_goals.extend(all_goals[..2].iter().cloned());
                        user_goals.extend(all_goals[all_goals.len() - 6..].iter().cloned());
                    }
                    // Keep last 5 unique recent commands
                    let mut cmd_seen = HashSet::new();
                    for c in all_cmds.into_iter().rev() {
                        if cmd_seen.insert(c.to_ascii_lowercase()) {
                            recent_commands.push(c);
                            if recent_commands.len() >= 5 {
                                break;
                            }
                        }
                    }
                    recent_commands.reverse();
                    // Keep last 3 errors
                    let err_start = all_errs.len().saturating_sub(3);
                    recent_errors = all_errs[err_start..].to_vec();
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
        recent_commands,
        last_assistant_summary,
        recent_errors,
    })
}

pub fn archive_session_memory_from_digest(
    digest: &SessionDigest,
    kind: &str,
    pin: bool,
) -> Option<MemoryRecord> {
    if digest.user_goals.is_empty() && digest.edited_files.is_empty() {
        return None;
    }
    let short_id: String = digest.conversation_id.chars().take(8).collect();
    let base_title = strip_part_suffix(&digest.title);
    let display_title = if base_title.is_empty() {
        digest.title.as_str()
    } else {
        base_title.as_str()
    };
    let title = format!("{display_title} ({short_id})");
    let mut lines = Vec::new();
    if !digest.user_goals.is_empty() {
        lines.push(format!("目标: {}", digest.user_goals.join(" | ")));
    }
    if !digest.last_assistant_summary.is_empty() {
        lines.push(format!("最新进展: {}", clean_snippet(&digest.last_assistant_summary, 160)));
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
        workspace_key: digest.workspace_key.clone(),
        kind: kind.to_string(),
        title,
        content: lines.join("\n"),
        tags: format!("auto,{kind}"),
        pinned: if pin { Some(true) } else { None },
        source_conv_id: digest.conversation_id.clone(),
    })
    .ok()
}

pub fn archive_session_memory(conv_id: &str, kind: &str, pin: bool) -> Option<MemoryRecord> {
    let digest = extract_structured_digest(conv_id)?;
    archive_session_memory_from_digest(&digest, kind, pin)
}

pub struct CompactedCapsule {
    pub digest: SessionDigest,
    pub markdown: String,
    pub capsule_tokens: i64,
    pub capsule_path: String,
    pub has_explicit_handoff: bool,
    pub compression_ratio_pct: f64,
}

fn read_safe_handoff_file(raw_path: &str, digest: &SessionDigest) -> Result<Option<String>, String> {
    let p = Path::new(raw_path);
    if !p.is_file() {
        return Ok(None);
    }
    let canon = fs::canonicalize(p).map_err(|e| format!("无法解析交接文件路径: {e}"))?;
    // Enforce boundary: must reside under conversation brain_dir, workspace dir, or plugin store dir
    let mut allowed_roots: Vec<PathBuf> = Vec::new();
    if let Some(brain_parent) = Path::new(&digest.default_handoff_path)
        .parent()
        .and_then(|s| s.parent())
    {
        if let Ok(c) = fs::canonicalize(brain_parent) {
            allowed_roots.push(c);
        }
    }
    if !digest.workspace_key.is_empty() && digest.workspace_key != "global" {
        if let Ok(c) = fs::canonicalize(Path::new(&digest.workspace_key)) {
            allowed_roots.push(c);
        }
    }
    if let Ok(c) = fs::canonicalize(get_store_dir()) {
        allowed_roots.push(c);
    }
    if !allowed_roots.is_empty() && !allowed_roots.iter().any(|r| canon.starts_with(r)) {
        return Err("安全拦截：handoffPath 必须位于当前会话目录或工作区目录内".to_string());
    }
    let md = fs::metadata(&canon).map_err(|e| format!("读取交接文件元信息失败: {e}"))?;
    if md.len() > 256 * 1024 {
        return Err(format!("交接文件过大（{} KB > 256 KB 上限）", md.len() / 1024));
    }
    let txt = fs::read_to_string(&canon).map_err(|e| format!("读取交接文件失败: {e}"))?;
    if txt.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(txt))
    }
}

pub fn build_compacted_capsule_from_digest(
    digest: SessionDigest,
    handoff_path: &str,
    write_to_disk: bool,
) -> Result<CompactedCapsule, String> {
    let short_id: String = digest.conversation_id.chars().take(8).collect();
    let link = format_conversation_link(&digest.title, &digest.conversation_id);

    let effective_handoff = if !handoff_path.trim().is_empty() {
        handoff_path.trim().to_string()
    } else {
        digest.default_handoff_path.clone()
    };
    let explicit_text = if !handoff_path.trim().is_empty() {
        read_safe_handoff_file(&effective_handoff, &digest)?
    } else {
        read_safe_handoff_file(&effective_handoff, &digest).ok().flatten()
    };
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
        if !digest.last_assistant_summary.is_empty() {
            md.push_str("## 最近进展摘要\n");
            md.push_str(&digest.last_assistant_summary);
            md.push_str("\n\n");
        }
        if !digest.recent_commands.is_empty() {
            md.push_str("## 最近执行命令\n");
            for c in &digest.recent_commands {
                md.push_str(&format!("- {c}\n"));
            }
            md.push('\n');
        }
        if !digest.recent_errors.is_empty() {
            md.push_str("## 最近异常/告警\n");
            for e in &digest.recent_errors {
                md.push_str(&format!("- {e}\n"));
            }
            md.push('\n');
        }
    }

    let capsule_path = Path::new(&digest.default_handoff_path)
        .parent()
        .map(|p| p.join("compacted_capsule.md"))
        .unwrap_or_else(|| get_store_dir().join(format!("capsule_{short_id}.md")));
    if write_to_disk {
        if let Some(parent) = capsule_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&capsule_path, &md);
    }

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

pub fn build_compacted_capsule(conv_id: &str, handoff_path: &str) -> Result<CompactedCapsule, String> {
    let digest = extract_structured_digest(conv_id)
        .ok_or_else(|| format!("未找到会话 {conv_id} 的轨迹数据"))?;
    build_compacted_capsule_from_digest(digest, handoff_path, false)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub fn decode_chunked_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let Some(crlf) = find_bytes(rest, b"\r\n") else {
            break;
        };
        let len_line = std::str::from_utf8(&rest[..crlf]).unwrap_or("");
        let hex_part = len_line.split(';').next().unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        let after = &rest[crlf + 2..];
        if n == 0 || after.len() < n {
            break;
        }
        out.extend_from_slice(&after[..n]);
        let rem = &after[n..];
        rest = rem.strip_prefix(b"\r\n").unwrap_or(rem);
    }
    out
}

fn call_local_ls_with_endpoint(
    raw_addr: &str,
    csrf: &str,
    method: &str,
    body: &Value,
    timeout_ms: u64,
) -> Result<Value, String> {
    let addr = raw_addr
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw_addr.trim().strip_prefix("https://"))
        .unwrap_or(raw_addr.trim())
        .trim_end_matches('/');

    let (host, port_str) = addr
        .rsplit_once(':')
        .ok_or_else(|| format!("无效 LS 地址: {raw_addr}"))?;
    if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
        return Err(format!("安全拦截：拒绝非本机地址 {raw_addr}"));
    }
    let port: u16 = port_str.parse().map_err(|_| format!("无效端口: {port_str}"))?;
    let sock_addr: SocketAddr = if host == "[::1]" {
        format!("[::1]:{port}").parse().map_err(|_| format!("无效 IPv6 地址: {raw_addr}"))?
    } else {
        format!("127.0.0.1:{port}").parse().map_err(|_| format!("无效 IPv4 地址: {raw_addr}"))?
    };

    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(timeout_ms.min(3000)))
        .map_err(|e| format!("连接 LS 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let body_str = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
    let host_hdr = if host == "[::1]" { format!("[::1]:{port}") } else { format!("127.0.0.1:{port}") };
    let req = format!(
        "POST /product.v1.ConversationService/{method} HTTP/1.1\r\n\
         Host: {host_hdr}\r\n\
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
    let mut buf = [0u8; 8192];
    const MAX_RESP_BYTES: usize = 8 * 1024 * 1024;
    let mut read_timed_out = false;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > MAX_RESP_BYTES {
                    return Err("LS 响应体超出 8MB 上限".to_string());
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(sep) = find_bytes(&raw, b"\r\n\r\n") {
                    let head_str = String::from_utf8_lossy(&raw[..sep]);
                    let body_len = raw.len() - (sep + 4);
                    let mut cl: Option<usize> = None;
                    let mut chunked = false;
                    for line in head_str.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                cl = v.trim().parse::<usize>().ok();
                            } else if k.eq_ignore_ascii_case("transfer-encoding")
                                && v.to_ascii_lowercase().contains("chunked")
                            {
                                chunked = true;
                            }
                        }
                    }
                    if let Some(expected) = cl {
                        if body_len >= expected {
                            break;
                        }
                    } else if chunked && raw[sep + 4..].ends_with(b"0\r\n\r\n") {
                        break;
                    }
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                read_timed_out = true;
                break;
            }
            Err(e) => {
                if raw.is_empty() {
                    return Err(format!("读取 LS 响应失败: {e}"));
                }
                break;
            }
        }
    }

    let Some(sep) = find_bytes(&raw, b"\r\n\r\n") else {
        if read_timed_out {
            return Err(format!("LS 响应超时 ({timeout_ms}ms)"));
        }
        return Err("LS 响应格式异常".to_string());
    };
    let head = String::from_utf8_lossy(&raw[..sep]);
    let resp_body_bytes = &raw[sep + 4..];

    let status_code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let is_chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    let body_vec = if is_chunked {
        decode_chunked_bytes(resp_body_bytes)
    } else {
        resp_body_bytes.to_vec()
    };
    let decoded_body = String::from_utf8_lossy(&body_vec).into_owned();

    if !(200..300).contains(&status_code) {
        return Err(format!("ConversationService/{method} HTTP {status_code}: {decoded_body}"));
    }
    if decoded_body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(decoded_body.trim())
        .map_err(|e| format!("解析 LS 响应 JSON 失败: {e}"))
}

pub fn call_local_ls(method: &str, body: &Value, timeout_ms: u64) -> Result<Value, String> {
    if let (Ok(addr), Ok(csrf)) = (env::var("ANTIGRAVITY_LS_ADDRESS"), env::var("ANTIGRAVITY_CSRF_TOKEN")) {
        if !addr.trim().is_empty() && !csrf.trim().is_empty() {
            cache_ls_endpoint_from_env();
            return call_local_ls_with_endpoint(&addr, &csrf, method, body, timeout_ms);
        }
    }
    if let Some((addr, csrf)) = load_cached_ls_endpoint() {
        return call_local_ls_with_endpoint(&addr, &csrf, method, body, timeout_ms);
    }
    Err("当前环境缺少 ANTIGRAVITY_LS_ADDRESS / ANTIGRAVITY_CSRF_TOKEN（且无已缓存本地 LS 端点）".to_string())
}

fn create_conversation_via_agentapi(
    title: &str,
    model: &str,
    prompt: &str,
    project_id: &str,
) -> Result<Value, String> {
    use std::process::{Command, Stdio};
    let mut cmd = if let Ok(exe) = env::var("ANTIGRAVITY_AGENTAPI_EXE") {
        let mut c = Command::new(exe);
        c.arg("agentapi");
        c
    } else {
        let bat = resolve_gemini_home()
            .join("antigravity")
            .join("bin")
            .join("agentapi.bat");
        if bat.is_file() {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", &bat.display().to_string()]);
            c
        } else {
            Command::new("agentapi")
        }
    };
    cmd.arg("new-conversation")
        .arg(format!("--model={model}"))
        .arg(format!("--title={title}"))
        .arg("--")
        .arg(prompt)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !project_id.is_empty() {
        cmd.env("ANTIGRAVITY_PROJECT_ID", project_id);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!("agentapi 调用失败: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("agentapi 退出码 {:?}: {stderr}", out.status.code()));
    }
    let parsed: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("解析 agentapi 输出失败: {e}"))?;
    if parsed.pointer("/conversation/id").is_some() {
        Ok(parsed)
    } else if let Some(id) = parsed.get("conversationId").or_else(|| parsed.get("id")).and_then(|v| v.as_str()) {
        Ok(json!({ "conversation": { "id": id } }))
    } else {
        Err(format!("agentapi 未返回会话 ID: {stdout}"))
    }
}

struct RolloverLockGuard {
    path: PathBuf,
}

impl Drop for RolloverLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_rollover_lock(conv_id: &str) -> Result<RolloverLockGuard, String> {
    let lock_path = get_store_dir().join(format!("rollover_{conv_id}.lock"));
    // Clear stale lock older than 30 seconds
    if let Ok(md) = fs::metadata(&lock_path) {
        if let Ok(mtime) = md.modified() {
            if SystemTime::now().duration_since(mtime).unwrap_or_default() > Duration::from_secs(30) {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }
    match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
        Ok(mut f) => {
            let _ = write!(f, "pid={}", std::process::id());
            Ok(RolloverLockGuard { path: lock_path })
        }
        Err(_) => Err("该会话正在执行压缩续接中，请勿重复触发".to_string()),
    }
}

pub fn list_running_child_subagents(conv_id: &str) -> Vec<(String, String)> {
    list_running_child_subagents_result(conv_id).unwrap_or_default()
}

pub fn list_running_child_subagents_result(conv_id: &str) -> Result<Vec<(String, String)>, String> {
    let resp = call_local_ls(
        "ListConversations",
        &json!({ "parentConversationId": conv_id, "pageSize": 50, "includeArchived": false }),
        1200,
    )?;
    let list = resp
        .get("conversations")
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
        .unwrap_or_default();
    Ok(list)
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
    let _lock = if !opts.dry_run {
        Some(acquire_rollover_lock(conv_id)?)
    } else {
        None
    };

    let cfg = load_monitor_config();
    let should_archive = opts.archive_old.unwrap_or(cfg.archive_old_on_rollover);
    let mut state = load_hook_state(conv_id);

    let digest = extract_structured_digest(conv_id)
        .ok_or_else(|| format!("未找到会话 {conv_id} 的轨迹数据"))?;

    if !opts.force && !opts.dry_run {
        if digest.is_subagent {
            return Err(format!("当前会话 ({conv_id}) 是子智能体，禁止直接拆分顶层会话（可传 --force 覆盖）。"));
        }
        let existing_target = state
            .split_to_conversation_id
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| find_existing_compaction_target(conv_id).map(|(id, _)| id));
        if let Some(existing_id) = existing_target {
            let title = state.split_to_title.clone().unwrap_or_else(|| "延续会话".to_string());
            if state.split_to_conversation_id.as_deref().unwrap_or("").is_empty() {
                state.split_to_conversation_id = Some(existing_id.clone());
                state.split_to_title = Some(title.clone());
                save_hook_state(conv_id, &state);
            }
            return Ok(json!({
                "ok": true,
                "status": "already_split",
                "oldConversationId": conv_id,
                "newConversationId": existing_id,
                "newTitle": title,
                "conversationLink": format_conversation_link(&title, &existing_id),
                "beforeTokens": digest.used_tokens,
                "afterTokens": 0,
                "compressionRatioPct": 0
            }));
        }
        if cfg.block_on_running_subagents {
            match list_running_child_subagents_result(conv_id) {
                Ok(children) if !children.is_empty() => {
                    let ids: Vec<String> = children.iter().map(|(id, _)| id.chars().take(8).collect()).collect();
                    return Err(format!(
                        "检测到 {} 个子智能体仍在运行中 ({})，请等待其完成后再执行拆分续接。",
                        children.len(),
                        ids.join(", ")
                    ));
                }
                _ => {}
            }
        }
    }

    // dry_run must have ZERO persistence side effects (no memory DB writes, no capsule disk writes)
    let mem_id = if opts.dry_run {
        String::new()
    } else {
        archive_session_memory_from_digest(&digest, "checkpoint", false)
            .map(|m| m.id)
            .unwrap_or_default()
    };
    let capsule = build_compacted_capsule_from_digest(digest, &opts.handoff_path, !opts.dry_run)?;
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
        Err(first_err) => {
            // 1) If model rejected (400/404/invalid_argument), retry once with fallback tier alias
            let is_model_err = (first_err.contains("HTTP 400")
                || first_err.contains("HTTP 404")
                || first_err.to_ascii_lowercase().contains("invalid_argument")
                || first_err.to_ascii_lowercase().contains("model"))
                && !first_err.contains("超时")
                && effective_model != cfg.fallback_model;
            if is_model_err {
                effective_model = cfg.fallback_model.clone();
                create_payload["model"] = json!(effective_model);
                call_local_ls("CreateConversation", &create_payload, 6000)?
            } else if first_err.contains("缺少 ANTIGRAVITY_LS_ADDRESS")
                || first_err.contains("连接 LS 失败")
            {
                // 2) Fallback to local agentapi CLI when LS env/endpoint unavailable
                effective_model = cfg.fallback_model.clone();
                create_conversation_via_agentapi(
                    &new_title,
                    &effective_model,
                    if opts.auto_start { &capsule.markdown } else { "" },
                    &project_id,
                )
                .map_err(|e| format!("{first_err}；agentapi 回退也失败: {e}"))?
            } else {
                return Err(first_err);
            }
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
    let saved_comp = (capsule.digest.used_tokens as i64).saturating_sub(capsule.capsule_tokens);
    if saved_comp > 0 {
        record_token_saving(
            conv_id,
            capsule.digest.total_steps,
            "compact",
            "compact_rollover",
            capsule.digest.used_tokens as i64,
            saved_comp,
            &format!("无损压缩续接 → {new_title}"),
            &capsule.capsule_path,
        );
    }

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
