use crate::proto::{
    as_array, decode_gen_metadata_fast, decode_proto_lenient, extract_json_string_field_lenient,
    extract_step_error, extract_user_input, parse_step132_head_fast,
};
use crate::storage::{
    cache_get_with_cfg, cache_set_with_cfg, estimate_tokens_simple,
    find_existing_compaction_target, get_local_cache_stats_with_cfg, get_memory_summary_stats,
    get_token_savings_stats_with_cfg, load_monitor_config, normalize_workspace_key,
    resolve_gemini_home, stat_size_mtime,
};
use crate::token_saver::build_token_diagnostics;
use chrono::Utc;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const UNIFIED_MODEL_BUDGET_TOKENS: u64 = 1_000_000;

type ConvListCacheSlot = Option<(Instant, usize, String, Vec<ConversationListItem>)>;

static FOOTPRINT_CACHE: OnceLock<Mutex<HashMap<PathBuf, (Instant, Footprint)>>> = OnceLock::new();
static CONV_LIST_CACHE: OnceLock<Mutex<ConvListCacheSlot>> = OnceLock::new();

pub fn resolve_model_budget_tokens(model_id: &str, model_label: &str) -> u64 {
    let m = format!("{model_id} {model_label}").to_ascii_lowercase();
    if m.contains("claude") || m.contains("sonnet") || m.contains("opus") || m.contains("haiku") {
        200_000
    } else {
        UNIFIED_MODEL_BUDGET_TOKENS
    }
}

pub fn find_app_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(d) = env::var("ANTIGRAVITY_APP_DATA_DIR") {
        let p = PathBuf::from(&d);
        if p.is_dir() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    }
    let root = resolve_gemini_home();
    for sub in ["antigravity", "antigravity-ide", "antigravity-cli"] {
        let p = root.join(sub);
        if p.is_dir() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    }
    dirs
}

pub fn is_valid_conv_id(id: &str) -> bool {
    id.len() >= 8
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationListItem {
    pub conversation_id: String,
    pub title: String,
    pub step_count: i64,
    pub last_modified: String,
    pub workspace_uris: String,
    pub status: String,
    pub project_id: String,
    pub parent_conversation_id: String,
    pub is_subagent: bool,
    pub db_bytes: u64,
    pub app_data_dir: String,
}

#[derive(Debug, Clone)]
pub struct SummaryMeta {
    pub title: String,
    pub step_count: i64,
    pub last_modified_time: String,
    pub workspace_uris: String,
    pub status: String,
    pub project_id: String,
    pub parent_conversation_id: String,
    pub nesting_depth: i64,
}

pub fn get_conversation_summary_meta(app_data: &Path, conv_id: &str) -> Option<SummaryMeta> {
    let sum_path = app_data.join("conversation_summaries.db");
    if !sum_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        sum_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(300));
    conn.query_row(
        "SELECT COALESCE(title,''), COALESCE(step_count,0), COALESCE(last_modified_time,''),
                COALESCE(workspace_uris,''), COALESCE(status,''), COALESCE(project_id,''),
                COALESCE(parent_conversation_id,''), COALESCE(nesting_depth,0)
         FROM conversation_summaries WHERE conversation_id = ?1",
        params![conv_id],
        |r| {
            Ok(SummaryMeta {
                title: r.get(0)?,
                step_count: r.get(1)?,
                last_modified_time: r.get(2)?,
                workspace_uris: r.get(3)?,
                status: r.get(4)?,
                project_id: r.get(5)?,
                parent_conversation_id: r.get(6)?,
                nesting_depth: r.get(7)?,
            })
        },
    )
    .ok()
}

pub fn list_local_conversations(limit: usize, include_id: &str) -> Vec<ConversationListItem> {
    let lim = limit.clamp(1, 80);
    let cache_cell = CONV_LIST_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache_cell.lock() {
        if let Some((ts, cached_lim, cached_inc, cached_items)) = guard.as_ref() {
            if ts.elapsed() < Duration::from_millis(2500)
                && *cached_lim == lim
                && cached_inc == include_id
            {
                return cached_items.clone();
            }
        }
    }

    let app_dirs = find_app_data_dirs();
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    for app_data in &app_dirs {
        let app_str = app_data.display().to_string().replace('\\', "/");
        let sum_path = app_data.join("conversation_summaries.db");
        if sum_path.is_file() {
            if let Ok(conn) = Connection::open_with_flags(
                &sum_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = conn.busy_timeout(Duration::from_millis(400));
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT conversation_id, COALESCE(title,''), COALESCE(step_count,0),
                            COALESCE(last_modified_time,''), COALESCE(workspace_uris,''),
                            COALESCE(status,''), COALESCE(project_id,''),
                            COALESCE(parent_conversation_id,''), COALESCE(nesting_depth,0)
                     FROM conversation_summaries
                     ORDER BY last_modified_time DESC LIMIT ?1",
                ) {
                    if let Ok(rows) = stmt.query_map(params![(lim * 2) as i64], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, i64>(8)?,
                        ))
                    }) {
                        for row in rows.flatten() {
                            let (cid, title, step_count, last_mod, ws_uris, status, proj_id, parent_id, depth) = row;
                            if !seen.insert(cid.clone()) {
                                continue;
                            }
                            let db_file = app_data.join("conversations").join(format!("{cid}.db"));
                            let db_bytes = fs::metadata(&db_file).map(|m| m.len()).unwrap_or(0);
                            let short: String = cid.chars().take(8).collect();
                            items.push(ConversationListItem {
                                conversation_id: cid,
                                title: if title.trim().is_empty() { format!("会话 {short}") } else { title },
                                step_count,
                                last_modified: last_mod,
                                workspace_uris: ws_uris,
                                status,
                                project_id: proj_id,
                                is_subagent: !parent_id.is_empty() || depth > 0,
                                parent_conversation_id: parent_id,
                                db_bytes,
                                app_data_dir: app_str.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    // Merge-sort globally across all app_data_dirs by last_modified DESC before truncating
    items.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));

    if !include_id.is_empty() && is_valid_conv_id(include_id) {
        if let Some(pos) = items.iter().position(|x| x.conversation_id == include_id) {
            if pos >= lim {
                let picked = items.remove(pos);
                items.insert(0, picked);
            }
        } else {
            for app_data in &app_dirs {
                let meta = get_conversation_summary_meta(app_data, include_id);
                let db_file = app_data.join("conversations").join(format!("{include_id}.db"));
                let db_bytes = fs::metadata(&db_file).map(|m| m.len()).unwrap_or(0);
                if meta.is_some() || db_bytes > 0 {
                    let short: String = include_id.chars().take(8).collect();
                    let m = meta.unwrap_or(SummaryMeta {
                        title: format!("会话 {short}"),
                        step_count: 0,
                        last_modified_time: String::new(),
                        workspace_uris: String::new(),
                        status: String::new(),
                        project_id: String::new(),
                        parent_conversation_id: String::new(),
                        nesting_depth: 0,
                    });
                    items.insert(
                        0,
                        ConversationListItem {
                            conversation_id: include_id.to_string(),
                            title: if m.title.is_empty() { format!("会话 {short}") } else { m.title },
                            step_count: m.step_count,
                            last_modified: m.last_modified_time,
                            workspace_uris: m.workspace_uris,
                            status: m.status,
                            project_id: m.project_id,
                            is_subagent: !m.parent_conversation_id.is_empty() || m.nesting_depth > 0,
                            parent_conversation_id: m.parent_conversation_id,
                            db_bytes,
                            app_data_dir: app_data.display().to_string().replace('\\', "/"),
                        },
                    );
                    break;
                }
            }
        }
    }

    items.truncate(lim);
    if let Ok(mut guard) = cache_cell.lock() {
        *guard = Some((Instant::now(), lim, include_id.to_string(), items.clone()));
    }
    items
}

pub struct ConvFiles {
    pub app_data: PathBuf,
    pub db_path: PathBuf,
    pub wal_path: PathBuf,
    pub brain_dir: PathBuf,
    pub transcript_path: PathBuf,
    pub full_transcript_path: PathBuf,
}

pub fn locate_conversation_files(conv_id: &str) -> Option<ConvFiles> {
    for app_data in find_app_data_dirs() {
        let db_path = app_data.join("conversations").join(format!("{conv_id}.db"));
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        let brain_dir = app_data.join("brain").join(conv_id);
        let logs = brain_dir.join(".system_generated").join("logs");
        let transcript_path = logs.join("transcript.jsonl");
        let full_transcript_path = logs.join("transcript_full.jsonl");
        if db_path.is_file()
            || transcript_path.is_file()
            || brain_dir.is_dir()
            || get_conversation_summary_meta(&app_data, conv_id).is_some()
        {
            return Some(ConvFiles {
                app_data,
                db_path,
                wal_path,
                brain_dir,
                transcript_path,
                full_transcript_path,
            });
        }
    }
    None
}

pub fn estimate_tokens_from_bytes(bytes: u64, cjk_ratio: f64) -> i64 {
    if bytes == 0 {
        return 0;
    }
    let avg = 3.8 * (1.0 - cjk_ratio) + 2.6 * cjk_ratio;
    ((bytes as f64) / avg).ceil() as i64
}

fn estimate_cost_usd(model_str: &str, uncached_in: u64, cached_in: u64, out_tok: u64) -> f64 {
    let m = model_str.to_ascii_lowercase();
    let prompt_tok = uncached_in + cached_in;
    let long_mul = if prompt_tok > 200_000 { 1.75 } else { 1.0 };
    let (in_rate, cache_rate, out_rate) = if m.contains("flash-lite") || m.contains("flash_lite") {
        (0.15, 0.03, 0.6)
    } else if m.contains("flash") {
        (0.35, 0.08, 1.5)
    } else if m.contains("opus") {
        (15.0, 1.5, 75.0)
    } else if m.contains("sonnet") || m.contains("claude") {
        (3.0, 0.3, 15.0)
    } else {
        (1.5, 0.25, 10.0)
    };
    ((uncached_in as f64) * in_rate * long_mul
        + (cached_in as f64) * cache_rate * long_mul
        + (out_tok as f64) * out_rate)
        / 1_000_000.0
}

fn format_model_name(raw_id: &str, label: Option<&str>) -> String {
    if let Some(l) = label {
        if !l.trim().is_empty() {
            return l.trim().to_string();
        }
    }
    if raw_id.is_empty() {
        return "Unknown Model".to_string();
    }
    raw_id
        .split('-')
        .map(|w| {
            let mut ch = w.chars();
            match ch.next() {
                None => String::new(),
                Some(f) => f.to_uppercase().collect::<String>() + ch.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn median(mut nums: Vec<f64>) -> f64 {
    if nums.is_empty() {
        return 0.0;
    }
    nums.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = nums.len() / 2;
    if nums.len() % 2 == 1 {
        nums[mid]
    } else {
        (nums[mid - 1] + nums[mid]) / 2.0
    }
}

fn compute_turn_speed(out_tok: u64, resp_tok: u64, ttft: f64, stream: f64) -> (f64, f64, f64, bool) {
    let total_sec = ttft + stream;
    let e2e = if total_sec > 0.08 && out_tok > 0 {
        (out_tok as f64) / total_sec
    } else {
        0.0
    };
    if out_tok == 0 || (stream <= 0.01 && total_sec <= 0.08) {
        return (0.0, 0.0, 0.0, false);
    }
    let streamed = if resp_tok > 0 { resp_tok } else { out_tok } as f64;
    let raw_rate = if stream > 0.02 {
        streamed / stream
    } else {
        f64::INFINITY
    };
    let is_burst = stream < 0.28
        || raw_rate > 650.0
        || (raw_rate > 420.0 && ttft > (stream * 4.0).max(1.5));
    if is_burst {
        let fb = if e2e > 0.0 { e2e } else { raw_rate.min(350.0) };
        return (if fb.is_finite() { fb } else { 0.0 }, 0.0, e2e, true);
    }
    (raw_rate, raw_rate, e2e, false)
}

pub fn clean_snippet(s: &str, max_chars: usize) -> String {
    let mut cleaned = s
        .replace("<USER_REQUEST>", "")
        .replace("</USER_REQUEST>", "");
    if let Some(pos) = cleaned.find("<ADDITIONAL_METADATA>") {
        if let Some(end) = cleaned[pos..].find("</ADDITIONAL_METADATA>") {
            cleaned.replace_range(pos..pos + end + "</ADDITIONAL_METADATA>".len(), "");
        }
    }
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cnt = collapsed.chars().count();
    if cnt > max_chars {
        let head: String = collapsed.chars().take(max_chars).collect();
        format!("{head}…")
    } else {
        collapsed
    }
}

fn summarize_tool_args(tool_name: &str, raw_json: &str, extracted_path: &str) -> String {
    if !extracted_path.is_empty() {
        return clean_snippet(&extracted_path.replace('\\', "/"), 54);
    }
    if raw_json.trim().is_empty() {
        return tool_name.to_string();
    }
    let keys = ["Path", "path", "TargetFile", "AbsolutePath", "toolSummary", "focus", "CommandLine", "query", "cwd"];
    if let Ok(obj) = serde_json::from_str::<Value>(raw_json) {
        for key in keys {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                if !s.is_empty() {
                    let norm = s.replace('\\', "/");
                    return clean_snippet(&norm, 54);
                }
            }
        }
    } else if let Some(s) = extract_json_string_field_lenient(raw_json, &keys) {
        return clean_snippet(&s.replace('\\', "/"), 54);
    }
    clean_snippet(raw_json, 48)
}

#[derive(Clone)]
struct Footprint {
    builtin_tools_tokens: i64,
    skills_tokens: i64,
    skills_count: usize,
    system_prompt_tokens: i64,
    mcp_tokens: i64,
    mcp_lazy_count: usize,
    subagents_tokens: i64,
    rules_tokens: i64,
    rules_files: Vec<Value>,
    plugins_tokens: i64,
    enabled_plugins: Vec<Value>,
}

fn measure_system_footprint(app_data: &Path) -> Footprint {
    let cache = FOOTPRINT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((ts, fp)) = guard.get(app_data) {
            if ts.elapsed() < Duration::from_secs(60) {
                return fp.clone();
            }
        }
    }

    let cfg_plugins = resolve_gemini_home().join("config").join("plugins");
    let mut enabled_plugins = Vec::new();
    let mut rules_files = Vec::new();
    let mut rules_tokens = 0i64;
    let mut skills_count = 0usize;
    let mut skills_tokens = 0i64;

    if let Ok(entries) = fs::read_dir(&cfg_plugins) {
        for e in entries.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let dir_name = e.file_name().to_string_lossy().into_owned();
            let pj_path = p.join("plugin.json");
            let Ok(raw) = fs::read_to_string(&pj_path) else {
                continue;
            };
            let Ok(pj) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if pj.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let name = pj.get("name").and_then(|v| v.as_str()).unwrap_or(&dir_name).to_string();
            let display = pj.get("displayName").and_then(|v| v.as_str()).unwrap_or(&name).to_string();
            enabled_plugins.push(json!({
                "name": name,
                "dir": dir_name,
                "displayName": display,
                "builtin": false
            }));

            let rule_file = p.join("rules").join("AGENTS.md");
            if let Ok(txt) = fs::read_to_string(&rule_file) {
                let tok = estimate_tokens_simple(&txt);
                rules_tokens += tok;
                rules_files.push(json!({
                    "path": rule_file.display().to_string(),
                    "name": format!("{dir_name}/AGENTS.md"),
                    "tokens": tok
                }));
            }

            let skills_dir = p.join("skills");
            if let Ok(s_entries) = fs::read_dir(&skills_dir) {
                for se in s_entries.flatten() {
                    let sm = se.path().join("SKILL.md");
                    if sm.is_file() {
                        skills_count += 1;
                        skills_tokens += 95;
                    }
                }
            }
        }
    }

    // Also count user standalone skills in ~/.agents/skills/*/SKILL.md
    if let Ok(home) = env::var("USERPROFILE").or_else(|_| env::var("HOME")) {
        let user_skills = PathBuf::from(home).join(".agents").join("skills");
        if let Ok(entries) = fs::read_dir(&user_skills) {
            for e in entries.flatten() {
                if e.path().join("SKILL.md").is_file() {
                    skills_count += 1;
                    skills_tokens += 95;
                }
            }
        }
    }

    let builtin_skills = app_data.join("builtin").join("skills");
    if let Ok(entries) = fs::read_dir(&builtin_skills) {
        for e in entries.flatten() {
            if e.path().join("SKILL.md").is_file() {
                skills_count += 1;
                skills_tokens += 95;
            }
        }
    }

    let mut mcp_lazy_count = 0usize;
    let mcp_dir = app_data.join("mcp");
    if let Ok(entries) = fs::read_dir(&mcp_dir) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                if let Ok(files) = fs::read_dir(e.path()) {
                    mcp_lazy_count += files
                        .flatten()
                        .filter(|f| f.path().extension().and_then(|s| s.to_str()) == Some("json"))
                        .count();
                }
            }
        }
    }

    let mcp_tokens = (mcp_lazy_count as i64) * 11;
    let plugins_tokens = 280 + (enabled_plugins.len() as i64) * 48;
    let fp = Footprint {
        builtin_tools_tokens: 6050,
        skills_tokens,
        skills_count,
        system_prompt_tokens: 2897,
        mcp_tokens,
        mcp_lazy_count,
        subagents_tokens: 2111,
        rules_tokens,
        rules_files,
        plugins_tokens,
        enabled_plugins,
    };
    if let Ok(mut guard) = cache.lock() {
        guard.insert(app_data.to_path_buf(), (Instant::now(), fp.clone()));
    }
    fp
}

#[derive(Default, Clone)]
struct ToolAcc {
    calls: u64,
    arg_tokens: i64,
    result_tokens: i64,
    errors: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConsumerItem {
    step_index: i64,
    kind: String,
    badge: String,
    title: String,
    detail: String,
    tokens: i64,
    bytes: u64,
}

/// Lightweight ETag probe (fs metadata only, zero SQLite deserialization) for fast 304/unchanged checks.
pub fn probe_conversation_fast_etag(requested_id: &str) -> Option<(String, String)> {
    let mut target_id = if !requested_id.is_empty() && is_valid_conv_id(requested_id) {
        requested_id.to_string()
    } else {
        String::new()
    };
    if target_id.is_empty() {
        let recent = list_local_conversations(10, "");
        if let Some(m) = recent.iter().find(|c| !c.is_subagent).or_else(|| recent.first()) {
            target_id = m.conversation_id.clone();
        }
    }
    if target_id.is_empty() {
        return None;
    }
    let files = locate_conversation_files(&target_id)?;
    let db_stat = stat_size_mtime(&files.db_path).unwrap_or((0, 0));
    let wal_stat = stat_size_mtime(&files.wal_path).unwrap_or((0, 0));
    let tr_bytes = stat_size_mtime(&files.transcript_path).map(|x| x.0).unwrap_or(0);
    let sum_mtime = stat_size_mtime(&files.app_data.join("conversation_summaries.db"))
        .map(|x| x.1)
        .unwrap_or(0);
    let etag = format!(
        "v7|{target_id}|db:{}:{}|wal:{}:{}|tr:{tr_bytes}|sm:{sum_mtime}",
        db_stat.0, db_stat.1, wal_stat.0, wal_stat.1
    );
    Some((target_id, etag))
}

pub fn collect_conversation_snapshot(requested_id: &str) -> Value {
    let cfg = load_monitor_config();
    let mut target_id = if !requested_id.is_empty() && is_valid_conv_id(requested_id) {
        requested_id.to_string()
    } else {
        String::new()
    };

    if target_id.is_empty() {
        let recent = list_local_conversations(10, "");
        if let Some(m) = recent.iter().find(|c| !c.is_subagent).or_else(|| recent.first()) {
            target_id = m.conversation_id.clone();
        }
    }
    if target_id.is_empty() {
        return json!({ "found": false, "conversationId": Value::Null, "error": "未找到本地会话数据" });
    }

    let Some(files) = locate_conversation_files(&target_id) else {
        return json!({ "found": false, "conversationId": target_id, "error": "未找到对应会话的本地轨迹文件" });
    };

    let db_stat = stat_size_mtime(&files.db_path);
    let wal_stat = stat_size_mtime(&files.wal_path);
    let tr_stat = stat_size_mtime(&files.transcript_path);
    let full_tr_stat = stat_size_mtime(&files.full_transcript_path);
    let sum_mtime = stat_size_mtime(&files.app_data.join("conversation_summaries.db"))
        .map(|x| x.1)
        .unwrap_or(0);

    let db_bytes = db_stat.map(|x| x.0).unwrap_or(0);
    let wal_bytes = wal_stat.map(|x| x.0).unwrap_or(0);
    let tr_bytes = tr_stat.map(|x| x.0).unwrap_or(0);
    let full_tr_bytes = full_tr_stat.map(|x| x.0).unwrap_or(0);

    // Include db/wal size+mtime + summaries mtime so in-place step UPDATEs (RUNNING -> DONE) always invalidate cache
    let etag = format!(
        "v7|{target_id}|db:{}:{}|wal:{}:{}|tr:{tr_bytes}|sm:{sum_mtime}",
        db_bytes,
        db_stat.map(|x| x.1).unwrap_or(0),
        wal_bytes,
        wal_stat.map(|x| x.1).unwrap_or(0),
    );

    if let Some(mut cached) = cache_get_with_cfg(&cfg, "snapshot_rs", &target_id, &etag, false) {
        let ws_key = normalize_workspace_key(
            cached.get("workspaceUris").and_then(|v| v.as_str()).unwrap_or(""),
        );
        if let Some(audit) = cached.get_mut("audit").and_then(|v| v.as_object_mut()) {
            audit.insert("dbBytes".to_string(), json!(db_bytes));
            audit.insert("walBytes".to_string(), json!(wal_bytes));
            audit.insert("transcriptBytes".to_string(), json!(tr_bytes));
            audit.insert("fullTranscriptBytes".to_string(), json!(full_tr_bytes));
        }
        // Recompute alert thresholds dynamically against latest MonitorConfig
        let is_sub = cached.get("isSubagent").and_then(|v| v.as_bool()).unwrap_or(false);
        let used_tok = cached.pointer("/window/usedTokens").and_then(|v| v.as_u64()).unwrap_or(0);
        let usage_pct = cached.pointer("/window/usagePct").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let remaining = cached.pointer("/window/remainingTokens").and_then(|v| v.as_u64()).unwrap_or(0);
        let split_lim = if is_sub { cfg.subagent_split_tokens } else { cfg.split_tokens };
        let warn_lim = if is_sub { cfg.subagent_warn_tokens } else { cfg.warn_tokens };
        let (al, sb, at) = if used_tok >= split_lim {
            ("critical", "建议拆分", format!("当前窗口已达 {:.1}%，已跨过自动拆分阈值，建议立即压缩或续接新会话。", usage_pct))
        } else if used_tok >= warn_lim {
            ("warn", "负载预警", format!("当前窗口占用 {:.1}%，接近自动拆分水位，建议精简读取范围或择机 /compact。", usage_pct))
        } else {
            ("healthy", "运行健康", format!("当前窗口空间充足（剩余 {:.1}K 可用），Prompt 缓存与固定扩展开销处于健康区间。", remaining as f64 / 1000.0))
        };
        if let Some(w) = cached.get_mut("window").and_then(|v| v.as_object_mut()) {
            w.insert("alertLevel".to_string(), json!(al));
            w.insert("statusBadge".to_string(), json!(sb));
            w.insert("alertText".to_string(), json!(at));
        }
        cached["workspaceKey"] = json!(ws_key);
        cached["config"] = serde_json::to_value(&cfg).unwrap_or_else(|_| json!({}));
        cached["memorySummary"] = get_memory_summary_stats(&ws_key);
        cached["cacheStats"] = get_local_cache_stats_with_cfg(&cfg);
        cached["tokenSavings"] = get_token_savings_stats_with_cfg(&cfg, &target_id);
        cached["tokenDiagnostics"] = build_token_diagnostics(&cached, &cfg);
        cached["rolloverState"] = build_rollover_state_json(&target_id);
        return cached;
    }

    let t0 = Instant::now();
    let sum_meta = get_conversation_summary_meta(&files.app_data, &target_id);
    let ws_uris = sum_meta
        .as_ref()
        .map(|m| m.workspace_uris.clone())
        .unwrap_or_default();
    let ws_key = normalize_workspace_key(&ws_uris);
    let fp = measure_system_footprint(&files.app_data);

    let mut trajectory_id = String::new();
    let mut parent_conv_id = sum_meta
        .as_ref()
        .map(|m| m.parent_conversation_id.clone())
        .unwrap_or_default();
    let mut is_subagent = !parent_conv_id.is_empty()
        || sum_meta.as_ref().map(|m| m.nesting_depth > 0).unwrap_or(false);

    let mut builtin_tools_count = 22usize;
    let mut loaded_skills_count = fp.skills_count;

    let mut series = Vec::new();
    let mut compactions = Vec::new();
    let mut consumers: Vec<ConsumerItem> = Vec::new();
    let mut tool_map: HashMap<String, ToolAcc> = HashMap::new();
    let mut seen_call_ids: HashSet<String> = HashSet::new();

    let mut latest_model_id = String::new();
    let mut latest_model_label = "Unknown Model".to_string();
    let mut total_uncached = 0u64;
    let mut total_cache_read = 0u64;
    let mut total_output = 0u64;
    let mut total_thinking = 0u64;
    let mut total_response = 0u64;
    let mut total_cost = 0.0f64;
    let mut total_gen_sec = 0.0f64;
    let mut peak_tokens = 0u64;
    let mut used_tokens = 0u64;
    let mut latest_turn_sec = 0.0f64;
    let mut latest_turn_tokens = 0u64;
    let mut latest_ttft = 0.0f64;
    let mut latest_tps = 0.0f64;
    let mut ttft_samples = Vec::new();
    let mut stream_tps_samples = Vec::new();
    let mut stream_sec_sum = 0.0f64;
    let mut stream_tok_sum = 0u64;
    let mut compaction_steps = 0u64;
    let mut db_read_ok = db_bytes == 0;

    if db_bytes > 0 {
        if let Ok(conn) = Connection::open_with_flags(
            &files.db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            db_read_ok = true;
            let _ = conn.busy_timeout(Duration::from_millis(400));

            if let Ok(tid) = conn.query_row(
                "SELECT trajectory_id FROM trajectory_meta LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            ) {
                trajectory_id = tid;
            }

            if let Ok(em_blob) = conn.query_row(
                "SELECT data FROM executor_metadata ORDER BY idx DESC LIMIT 1",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            ) {
                let em = decode_proto_lenient(&em_blob, 3, false);
                let tools_arr = as_array(
                    em.get("17")
                        .and_then(|v| v.get("1"))
                        .and_then(|v| v.get("46"))
                        .and_then(|v| v.get("3")),
                );
                if !tools_arr.is_empty() {
                    builtin_tools_count = tools_arr.len();
                }
                let sk_arr = as_array(em.get("18").and_then(|v| v.get("1")));
                if !sk_arr.is_empty() {
                    loaded_skills_count = sk_arr.len();
                }
            }

            // Scan gen_metadata using zero-Value-tree streaming parser
            let mut prev_prompt = 0u64;
            if let Ok(mut stmt) =
                conn.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx ASC")
            {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
                }) {
                    for row in rows.flatten() {
                        let (_gm_idx, blob) = row;
                        let gm = decode_gen_metadata_fast(&blob, &target_id);
                        if !gm.has_root {
                            continue;
                        }

                        let uncached_in = gm.uncached_input;
                        let out_tok = gm.output_tokens;
                        let cache_read = gm.cache_read;
                        let think_tok = gm.thinking_tokens;
                        let resp_tok = gm
                            .response_tokens
                            .unwrap_or_else(|| out_tok.saturating_sub(think_tok));
                        let prompt_tok = uncached_in + cache_read;
                        let total_ctx = prompt_tok + out_tok;

                        let model_id = gm.model_id;
                        let model_label = format_model_name(
                            &model_id,
                            if gm.model_label.is_empty() { None } else { Some(gm.model_label.as_str()) },
                        );
                        let ttft = gm.ttft_sec;
                        let stream = gm.stream_sec;

                        if !gm.parent_cascade_id.is_empty() && parent_conv_id.is_empty() {
                            parent_conv_id = gm.parent_cascade_id;
                        }
                        if gm.is_subagent {
                            is_subagent = true;
                        }

                        let turn_num = series.len() + 1;
                        let mut compacted = false;
                        if prev_prompt > 70_000 && prompt_tok > 0 && (prompt_tok as f64) < (prev_prompt as f64) * 0.68 {
                            compacted = true;
                            compactions.push(json!({
                                "turn": turn_num,
                                "fromTokens": prev_prompt,
                                "toTokens": prompt_tok,
                                "savedTokens": prev_prompt - prompt_tok
                            }));
                        }
                        if prompt_tok > 0 {
                            prev_prompt = prompt_tok;
                        }

                        let (tps, stream_tps, _e2e, burst) =
                            compute_turn_speed(out_tok, resp_tok, ttft, stream);

                        if !model_id.is_empty() {
                            latest_model_id = model_id.clone();
                        }
                        if model_label != "Unknown Model" {
                            latest_model_label = model_label.clone();
                        }

                        total_uncached += uncached_in;
                        total_cache_read += cache_read;
                        total_output += out_tok;
                        total_thinking += think_tok;
                        total_response += resp_tok;
                        total_cost += estimate_cost_usd(&format!("{model_id} {model_label}"), uncached_in, cache_read, out_tok);
                        total_gen_sec += ttft + stream;
                        if total_ctx > peak_tokens {
                            peak_tokens = total_ctx;
                        }
                        if total_ctx > 0 {
                            used_tokens = total_ctx;
                        }
                        latest_turn_sec = ttft + stream;
                        latest_turn_tokens = out_tok;
                        if ttft > 0.01 {
                            latest_ttft = ttft;
                            ttft_samples.push(ttft);
                        }
                        if tps > 0.0 {
                            latest_tps = tps;
                        }
                        if stream_tps > 0.0 {
                            stream_tps_samples.push(stream_tps);
                            stream_sec_sum += stream;
                            stream_tok_sum += if resp_tok > 0 { resp_tok } else { out_tok };
                        }

                        series.push(json!({
                            "turn": turn_num,
                            "totalContext": total_ctx,
                            "promptTokens": prompt_tok,
                            "cacheRead": cache_read,
                            "outputTokens": out_tok,
                            "thinkingTokens": think_tok,
                            "ttftSec": (ttft * 100.0).round() / 100.0,
                            "tokPerSec": (tps * 10.0).round() / 10.0,
                            "bufferedBurst": burst,
                            "compacted": compacted,
                            "modelLabel": model_label
                        }));
                    }
                }
            }

            // Scan steps
            if let Ok(mut stmt) = conn.prepare(
                "SELECT idx, step_type, COALESCE(status,0), metadata,
                        LENGTH(step_payload) AS payload_bytes,
                        CASE
                          WHEN step_type IN (14, 17) THEN SUBSTR(step_payload, 1, 8192)
                          WHEN step_type = 15 THEN SUBSTR(step_payload, 1, 6144)
                          WHEN step_type = 132 THEN SUBSTR(step_payload, 1, 4096)
                          WHEN step_type = 101 THEN SUBSTR(step_payload, 1, 2048)
                          ELSE NULL
                        END AS payload_head
                 FROM steps ORDER BY idx ASC",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<Vec<u8>>>(3)?,
                        r.get::<_, i64>(4).unwrap_or(0) as u64,
                        r.get::<_, Option<Vec<u8>>>(5)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (idx, st_type, status, meta_opt, p_bytes, head_opt) = row;
                        let head = head_opt.as_deref().unwrap_or(&[]);
                        match st_type {
                            23 => compaction_steps += 1,
                            101 => {
                                let p = decode_proto_lenient(head, 3, true);
                                let sys_txt = p
                                    .get("114")
                                    .and_then(|v| v.get("1"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let tok = if !sys_txt.is_empty() {
                                    estimate_tokens_simple(sys_txt)
                                } else {
                                    estimate_tokens_from_bytes(p_bytes.saturating_sub(200), 0.18)
                                };
                                if tok >= 40 {
                                    consumers.push(ConsumerItem {
                                        step_index: idx,
                                        kind: "user".to_string(),
                                        badge: "注入".to_string(),
                                        title: "系统钩子 / 子智能体消息".to_string(),
                                        detail: {
                                            let s = clean_snippet(sys_txt, 60);
                                            if s.is_empty() { format!("Step #{idx} 注入消息") } else { s }
                                        },
                                        tokens: tok,
                                        bytes: p_bytes,
                                    });
                                }
                            }
                            14 => {
                                let p = decode_proto_lenient(head, 3, true);
                                let (raw_txt, media) = extract_user_input(&p);
                                let snippet = clean_snippet(&raw_txt, 56);
                                let media_tag = if !media.is_empty() {
                                    format!(" [附件×{}]", media.len())
                                } else {
                                    String::new()
                                };
                                let text_tok = if !raw_txt.is_empty() {
                                    estimate_tokens_simple(&raw_txt)
                                } else {
                                    estimate_tokens_from_bytes((p_bytes as f64 * 0.45) as u64, 0.25)
                                };
                                let tok = (text_tok + (media.len() as i64) * 258).max(12);
                                consumers.push(ConsumerItem {
                                    step_index: idx,
                                    kind: "user".to_string(),
                                    badge: "输入".to_string(),
                                    title: "用户输入与上下文附件".to_string(),
                                    detail: if !snippet.is_empty() {
                                        format!("{snippet}{media_tag}")
                                    } else {
                                        format!("Step #{idx}{media_tag}")
                                    },
                                    tokens: tok,
                                    bytes: p_bytes,
                                });
                            }
                            17 => {
                                let p = decode_proto_lenient(head, 3, true);
                                let err_info = extract_step_error(&p, idx);
                                let tok = estimate_tokens_from_bytes(p_bytes.min(2048), 0.15).max(20);
                                let title = err_info
                                    .as_ref()
                                    .filter(|e| !e.error_id.is_empty())
                                    .map(|_| format!("执行异常终止 · #{idx}"))
                                    .unwrap_or_else(|| "执行异常终止".to_string());
                                let detail = err_info
                                    .as_ref()
                                    .map(|e| {
                                        let src = if !e.detail.is_empty() { &e.detail } else { &e.summary };
                                        clean_snippet(src, 120)
                                    })
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| format!("Step #{idx} 异常中断"));
                                consumers.push(ConsumerItem {
                                    step_index: idx,
                                    kind: "error".to_string(),
                                    badge: "异常".to_string(),
                                    title,
                                    detail,
                                    tokens: tok,
                                    bytes: p_bytes,
                                });
                            }
                            15 => {
                                let meta = decode_proto_lenient(meta_opt.as_deref().unwrap_or(&[]), 2, false);
                                let u = meta.get("9").unwrap_or(&Value::Null);
                                let out_tok = u.get("3").and_then(|v| v.as_u64()).unwrap_or(0);
                                let think_tok = u.get("9").and_then(|v| v.as_u64()).unwrap_or(0);
                                let resp_tok = u
                                    .get("10")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or_else(|| out_tok.saturating_sub(think_tok));
                                let p = decode_proto_lenient(head, 3, true);
                                let p20 = p.get("20").unwrap_or(&Value::Null);
                                let raw_calls = as_array(p20.get("7"));
                                let reply_txt = p20
                                    .get("1")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| p20.get("2").and_then(|v| v.as_str()))
                                    .unwrap_or("");
                                if raw_calls.is_empty() && (resp_tok > 80 || reply_txt.len() > 240) {
                                    let prose = if resp_tok > 0 {
                                        resp_tok as i64
                                    } else {
                                        estimate_tokens_simple(reply_txt)
                                    };
                                    consumers.push(ConsumerItem {
                                        step_index: idx,
                                        kind: "assistant".to_string(),
                                        badge: "回复".to_string(),
                                        title: "模型正文回复".to_string(),
                                        detail: {
                                            let s = clean_snippet(reply_txt, 60);
                                            if s.is_empty() { format!("输出 {prose} tok") } else { s }
                                        },
                                        tokens: prose,
                                        bytes: p_bytes,
                                    });
                                }
                            }
                            132 => {
                                if let Some(fast) = parse_step132_head_fast(head) {
                                    let tool_name = fast.tool_name.clone();
                                    let arg_bytes = fast.declared_arg_bytes.max(0) as u64;
                                    let should_record_arg = fast.call_id.is_empty()
                                        || seen_call_ids.insert(fast.call_id.clone());
                                    if should_record_arg {
                                        let arg_tok = if arg_bytes > 1024 {
                                            estimate_tokens_from_bytes(arg_bytes, 0.12).max(8)
                                        } else if !fast.args_prefix.is_empty() {
                                            estimate_tokens_simple(&fast.args_prefix).max(8)
                                        } else {
                                            10
                                        };
                                        let entry = tool_map.entry(tool_name.clone()).or_default();
                                        entry.calls += 1;
                                        entry.arg_tokens += arg_tok;
                                        consumers.push(ConsumerItem {
                                            step_index: idx,
                                            kind: "tool_args".to_string(),
                                            badge: "工具".to_string(),
                                            title: format!("工具调用参数 · {tool_name}"),
                                            detail: summarize_tool_args(&tool_name, &fast.args_prefix, &fast.extracted_path),
                                            tokens: arg_tok,
                                            bytes: arg_bytes,
                                        });
                                    }

                                    let (content_bytes, res_tok, res_detail) = if fast.declared_result_bytes >= 0 {
                                        let cb = fast.declared_result_bytes as u64;
                                        let rt = if cb <= 1024 && !fast.result_prefix.is_empty() {
                                            estimate_tokens_simple(&fast.result_prefix)
                                        } else {
                                            estimate_tokens_from_bytes(cb, 0.14)
                                        };
                                        let det = if fast.result_prefix.contains("output was truncated") {
                                            format!("Step #{idx} · 截断落盘载荷 ({:.1} KB)", cb as f64 / 1024.0)
                                        } else if cb > 2048 {
                                            format!("Step #{idx} · {:.1} KB 响应载荷", cb as f64 / 1024.0)
                                        } else {
                                            let snip = clean_snippet(&fast.result_prefix, 44);
                                            if snip.is_empty() {
                                                format!("Step #{idx} · {cb} B")
                                            } else {
                                                format!("Step #{idx} · {snip}")
                                            }
                                        };
                                        (cb, rt, det)
                                    } else if matches!(
                                        tool_name.as_str(),
                                        "write_file" | "edit_file" | "update_focus" | "update_steps"
                                    ) {
                                        (96u64, 26i64, format!("Step #{idx} · 写入确认回执"))
                                    } else {
                                        let ov = arg_bytes * 2 + (fast.declared_sig_bytes.max(0) as u64).max(900) + 240;
                                        let cb = p_bytes.saturating_sub(ov);
                                        let rt = estimate_tokens_from_bytes(cb, 0.12);
                                        (cb, rt, format!("Step #{idx} · {:.1} KB 响应载荷", cb as f64 / 1024.0))
                                    };

                                    let entry = tool_map.entry(tool_name.clone()).or_default();
                                    entry.result_tokens += res_tok;
                                    if status == 4 || status == 5 {
                                        entry.errors += 1;
                                    }
                                    if res_tok >= 30 {
                                        consumers.push(ConsumerItem {
                                            step_index: idx,
                                            kind: "tool_result".to_string(),
                                            badge: "返回".to_string(),
                                            title: format!("工具返回结果 · {tool_name}"),
                                            detail: res_detail,
                                            tokens: res_tok,
                                            bytes: content_bytes,
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    let budget = resolve_model_budget_tokens(&latest_model_id, &latest_model_label);
    let remaining = budget.saturating_sub(used_tokens);
    let usage_pct = (used_tokens as f64) * 100.0 / (budget as f64);
    let total_prompt_sum = total_uncached + total_cache_read;
    let cache_hit_pct = if total_prompt_sum > 0 {
        (total_cache_read as f64) * 100.0 / (total_prompt_sum as f64)
    } else {
        0.0
    };
    let compaction_count = (compactions.len() as u64).max(compaction_steps);

    let split_lim = if is_subagent { cfg.subagent_split_tokens } else { cfg.split_tokens };
    let warn_lim = if is_subagent { cfg.subagent_warn_tokens } else { cfg.warn_tokens };
    let (alert_level, status_badge, alert_text) = if used_tokens >= split_lim {
        (
            "critical",
            "建议拆分",
            format!("当前窗口已达 {:.1}%，已跨过自动拆分阈值，建议立即压缩或续接新会话。", usage_pct),
        )
    } else if used_tokens >= warn_lim {
        (
            "warn",
            "负载预警",
            format!("当前窗口占用 {:.1}%，接近自动拆分水位，建议精简读取范围或择机 /compact。", usage_pct),
        )
    } else {
        (
            "healthy",
            "运行健康",
            format!("当前窗口空间充足（剩余 {:.1}K 可用），Prompt 缓存与固定扩展开销处于健康区间。", remaining as f64 / 1000.0),
        )
    };

    let overall_tps = if stream_sec_sum > 0.1 {
        (stream_tok_sum as f64) / stream_sec_sum
    } else {
        latest_tps
    };
    let e2e_tps = if total_gen_sec > 0.1 {
        (total_output as f64) / total_gen_sec
    } else {
        0.0
    };
    let med_tps = median(stream_tps_samples);
    let med_ttft = median(ttft_samples);
    let think_share = if total_output > 0 {
        (total_thinking as f64) * 100.0 / (total_output as f64)
    } else {
        0.0
    };
    let perf_badge = if latest_ttft > 20.0 {
        "首字偏慢"
    } else if latest_tps >= 60.0 || med_tps >= 60.0 {
        "响应正常"
    } else {
        "平稳输出"
    };

    let fixed_overhead = fp.builtin_tools_tokens
        + fp.skills_tokens
        + fp.system_prompt_tokens
        + fp.mcp_tokens
        + fp.subagents_tokens
        + fp.rules_tokens
        + fp.plugins_tokens;
    let chat_tokens = (used_tokens as i64).saturating_sub(fixed_overhead).max(0);
    let denom = if used_tokens == 0 {
        0.0
    } else {
        (used_tokens as i64).max(fixed_overhead).max(1) as f64
    };
    let mk_item = |key: &str, zh: &str, en: &str, detail: String, color: &str, tok: i64| {
        let pct = if denom > 0.0 {
            (tok as f64) * 100.0 / denom
        } else {
            0.0
        };
        json!({
            "key": key, "zh": zh, "en": en, "detail": detail,
            "color": color, "tokens": tok, "pct": pct
        })
    };
    let breakdown_items = vec![
        mk_item("chat", "对话与工具历史", "Chat & Tool History", format!("{} 轮", series.len()), "#5B5CE6", chat_tokens),
        mk_item("tools", "内置工具定义", "Tools", format!("{builtin_tools_count} 个"), "#3B82F6", fp.builtin_tools_tokens),
        mk_item("skills", "技能说明索引", "Skills", format!("{loaded_skills_count} 项"), "#F59E0B", fp.skills_tokens),
        mk_item("system", "系统提示词", "System Prompt", String::new(), "#6366F1", fp.system_prompt_tokens),
        mk_item("mcp", "MCP 工具声明", "MCP Tools", format!("0E/{}L", fp.mcp_lazy_count), "#06B6D4", fp.mcp_tokens),
        mk_item("subagents", "子代理定义", "Subagents", String::new(), "#8B5CF6", fp.subagents_tokens),
        mk_item("rules", "常驻规则", "Rules", format!("{} 份", fp.rules_files.len()), "#10B981", fp.rules_tokens),
        mk_item("plugins", "插件与市场目录", "Plugins", format!("{} 启用", fp.enabled_plugins.len()), "#EC4899", fp.plugins_tokens),
    ];

    consumers.sort_by_key(|a| std::cmp::Reverse(a.tokens));
    let top_consumers: Vec<Value> = consumers
        .into_iter()
        .take(12)
        .enumerate()
        .map(|(i, c)| {
            json!({
                "rank": i + 1,
                "stepIndex": c.step_index,
                "kind": c.kind,
                "badge": c.badge,
                "title": c.title,
                "detail": c.detail,
                "tokens": c.tokens,
                "bytes": c.bytes
            })
        })
        .collect();

    let mut tool_list: Vec<(String, ToolAcc)> = tool_map.into_iter().collect();
    let all_tool_tok: i64 = tool_list
        .iter()
        .map(|(_, v)| v.arg_tokens + v.result_tokens)
        .sum::<i64>()
        .max(1);
    tool_list.sort_by_key(|a| std::cmp::Reverse(a.1.arg_tokens + a.1.result_tokens));
    let tool_stats: Vec<Value> = tool_list
        .into_iter()
        .take(15)
        .map(|(name, t)| {
            let tot = t.arg_tokens + t.result_tokens;
            json!({
                "name": name,
                "calls": t.calls,
                "argTokens": t.arg_tokens,
                "resultTokens": t.result_tokens,
                "errors": t.errors,
                "totalTokens": tot,
                "sharePct": (tot as f64) * 100.0 / (all_tool_tok as f64)
            })
        })
        .collect();

    let short_id: String = target_id.chars().take(8).collect();
    let title = sum_meta
        .as_ref()
        .map(|m| m.title.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("会话 {short_id}"));
    let project_id = sum_meta
        .as_ref()
        .map(|m| m.project_id.clone())
        .unwrap_or_default();

    let snap = json!({
        "found": true,
        "etag": etag,
        "collectedAt": Utc::now().to_rfc3339(),
        "conversationId": target_id,
        "trajectoryId": trajectory_id,
        "title": title,
        "projectId": project_id,
        "workspaceUris": ws_uris,
        "isSubagent": is_subagent,
        "parentConversationId": parent_conv_id,
        "modelLabel": latest_model_label,
        "modelId": latest_model_id,
        "window": {
            "usedTokens": used_tokens,
            "budgetTokens": budget,
            "remainingTokens": remaining,
            "usagePct": usage_pct,
            "peakTokens": peak_tokens,
            "cacheHitPct": cache_hit_pct,
            "cumulativeCacheHitPct": cache_hit_pct,
            "turnCount": series.len(),
            "compactionCount": compaction_count,
            "estimatedCostUsd": total_cost,
            "alertLevel": alert_level,
            "statusBadge": status_badge,
            "alertText": alert_text
        },
        "performance": {
            "badge": perf_badge,
            "latestTokPerSec": latest_tps,
            "medianTokPerSec": med_tps,
            "overallTokPerSec": overall_tps,
            "endToEndTokPerSec": e2e_tps,
            "latestTtftSec": latest_ttft,
            "medianTtftSec": med_ttft,
            "thinkingSharePct": think_share,
            "thinkingTokens": total_thinking,
            "responseTokens": total_response,
            "totalGenSec": total_gen_sec,
            "latestTurnSec": latest_turn_sec,
            "latestTurnTokens": latest_turn_tokens
        },
        "breakdown": {
            "fixedOverheadTokens": fixed_overhead,
            "fixedBudgetPct": (fixed_overhead as f64) * 100.0 / (budget as f64),
            "items": breakdown_items
        },
        "series": series,
        "compactions": compactions,
        "topConsumers": top_consumers,
        "toolStats": tool_stats,
        "audit": {
            "appDataDir": files.app_data.display().to_string().replace('\\', "/"),
            "dbBytes": db_bytes,
            "walBytes": wal_bytes,
            "transcriptBytes": tr_bytes,
            "fullTranscriptBytes": full_tr_bytes,
            "builtinToolsCount": builtin_tools_count,
            "loadedSkillsCount": loaded_skills_count,
            "mcpEagerCount": 0,
            "mcpLazyCount": fp.mcp_lazy_count,
            "enabledPlugins": fp.enabled_plugins,
            "rulesFiles": fp.rules_files,
            "totals": {
                "uncachedInput": total_uncached,
                "cacheRead": total_cache_read,
                "outputTokens": total_output,
                "thinkingTokens": total_thinking,
                "responseTokens": total_response,
                "costUsd": total_cost
            }
        },
        "workspaceKey": ws_key,
        "config": serde_json::to_value(&cfg).unwrap_or_else(|_| json!({})),
        "memorySummary": get_memory_summary_stats(&ws_key),
        "cacheStats": get_local_cache_stats_with_cfg(&cfg),
        "tokenSavings": get_token_savings_stats_with_cfg(&cfg, &target_id),
        "rolloverState": build_rollover_state_json(&target_id)
    });

    let diag = build_token_diagnostics(&snap, &cfg);
    let mut snap = snap;
    snap["tokenDiagnostics"] = diag;

    let compute_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if db_read_ok {
        cache_set_with_cfg(&cfg, "snapshot_rs", &target_id, &snap, &etag, compute_ms);
    }
    snap
}

fn build_rollover_state_json(conv_id: &str) -> Value {
    let st = crate::compactor::load_hook_state(conv_id);
    if let Some(ref tid) = st.split_to_conversation_id {
        if !tid.is_empty() {
            return json!({
                "alreadySplit": true,
                "newConversationId": tid,
                "newTitle": st.split_to_title.unwrap_or_else(|| "延续会话".to_string()),
                "splitAt": st.split_at.unwrap_or_default()
            });
        }
    }
    if let Some((tid, _)) = find_existing_compaction_target(conv_id) {
        return json!({
            "alreadySplit": true,
            "newConversationId": tid,
            "newTitle": "延续会话",
            "splitAt": ""
        });
    }
    json!({ "alreadySplit": false })
}
