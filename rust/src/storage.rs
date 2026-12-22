use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static CACHE_EPOCH: AtomicU64 = AtomicU64::new(1);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static CACHE_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
static SAVINGS_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
static LAST_CLEANUP_MS: AtomicU64 = AtomicU64::new(0);

static CONFIG_WRITE_LOCK: Mutex<()> = Mutex::new(());
static INIT_DB_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static CREATED_STORE_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

const MEMORY_SCHEMA_VER: i64 = 10;
const CACHE_SCHEMA_VER: i64 = 10;

pub fn bump_cache_epoch() {
    CACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn resolve_gemini_home() -> PathBuf {
    if let Ok(h) = env::var("GEMINI_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    let home = env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".gemini")
}

pub fn get_store_dir() -> PathBuf {
    let dir = if let Ok(d) = env::var("CONTEXT_MONITOR_STORE_DIR") {
        if !d.is_empty() {
            PathBuf::from(d)
        } else {
            resolve_gemini_home().join("cache").join("context-monitor")
        }
    } else {
        resolve_gemini_home().join("cache").join("context-monitor")
    };
    let set = CREATED_STORE_DIRS.get_or_init(|| Mutex::new(HashSet::new()));
    let needs_create = {
        let g = set.lock().unwrap_or_else(|e| e.into_inner());
        !g.contains(&dir) || !dir.is_dir()
    };
    if needs_create && fs::create_dir_all(&dir).is_ok() {
        let mut g = set.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() > 64 {
            g.clear();
        }
        g.insert(dir.clone());
    }
    dir
}

/// Atomic file write with unique temp name and Windows retry on sharing violations.
pub fn atomic_write_bytes(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = target.with_file_name(format!("{fname}.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, data)?;
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(12 * (attempt + 1)));
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

// Pure Rust SHA-256 (FIPS 180-4) — zero extra dependency
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for i in 0..8 {
            h[i] = h[i].wrapping_add(vals[i]);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

pub fn url_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

pub fn normalize_workspace_key(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() || s == "outside-of-project" || s == "[]" {
        return "global".to_string();
    }
    if s.starts_with('[') {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&s) {
            s = arr
                .first()
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        }
    }
    if s.is_empty() {
        return "global".to_string();
    }
    s = url_decode_simple(&s);
    for prefix in ["file:///", "file://", "FILE:///", "FILE://"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
            break;
        }
    }
    s = s.replace('\\', "/");
    while s.ends_with('/') {
        s.pop();
    }
    if s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        let first = (s.as_bytes()[0] as char).to_ascii_lowercase();
        s = format!("{first}{}", &s[1..]);
    }
    if s.is_empty() {
        "global".to_string()
    } else {
        s
    }
}

pub fn workspace_label_from_key(ws_key: &str) -> String {
    if ws_key.is_empty() || ws_key == "global" {
        return "全局通用 (Global)".to_string();
    }
    let parts: Vec<&str> = ws_key.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        ws_key.to_string()
    }
}

pub fn estimate_tokens_simple(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) || ('\u{3000}'..='\u{303f}').contains(&ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    ((cjk as f64) * 1.15 + (other as f64) / 3.7).ceil() as i64
}

// ---------------------------------------------------------------------------
// 1. Monitor Configuration (`settings.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MonitorConfig {
    pub auto_compact_enabled: bool,
    pub warn_tokens: u64,
    pub split_tokens: u64,
    pub auto_compact_pct: u64,
    pub warn_steps: u64,
    pub split_steps: u64,
    pub min_tokens_for_step_split: u64,
    pub warn_bytes: u64,
    pub split_bytes: u64,
    pub warn_full_bytes: u64,
    pub split_full_bytes: u64,
    pub cooldown_steps: u64,
    pub subagent_warn_tokens: u64,
    pub subagent_split_tokens: u64,
    pub auto_compact_mode: String,
    pub block_on_running_subagents: bool,
    pub archive_old_on_rollover: bool,
    pub fallback_model: String,
    pub auto_memory_extract: bool,
    pub auto_memory_inject: bool,
    pub max_inject_tokens: u64,
    pub max_auto_snapshots_per_workspace: u64,
    pub max_auto_snapshots_total: u64,
    pub stale_snapshot_days: u64,
    pub cache_enabled: bool,
    pub max_cache_mb: u64,
    pub cache_ttl_hours: u64,
    // Gemini Token Saver settings (v3.1)
    pub token_saver_enabled: bool,
    pub token_saver_profile: String,
    pub compress_command_output: bool,
    pub dedup_file_reads: bool,
    pub cap_large_file_reads: bool,
    pub max_read_lines: u64,
    pub max_tool_output_chars: u64,
    pub strict_memory_gate: bool,
    pub inject_efficiency_prompt: bool,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            auto_compact_enabled: true,
            warn_tokens: 225_000,
            split_tokens: 300_000,
            auto_compact_pct: 30,
            warn_steps: 300,
            split_steps: 450,
            min_tokens_for_step_split: 150_000,
            warn_bytes: 3_145_728,
            split_bytes: 5_242_880,
            warn_full_bytes: 5_242_880,
            split_full_bytes: 8_388_608,
            cooldown_steps: 60,
            subagent_warn_tokens: 180_000,
            subagent_split_tokens: 240_000,
            auto_compact_mode: "agent_handoff".to_string(),
            block_on_running_subagents: true,
            archive_old_on_rollover: false,
            fallback_model: "pro".to_string(),
            auto_memory_extract: true,
            auto_memory_inject: true,
            max_inject_tokens: 450,
            max_auto_snapshots_per_workspace: 30,
            max_auto_snapshots_total: 120,
            stale_snapshot_days: 30,
            cache_enabled: true,
            max_cache_mb: 64,
            cache_ttl_hours: 72,
            token_saver_enabled: true,
            token_saver_profile: "balanced".to_string(),
            compress_command_output: true,
            dedup_file_reads: true,
            cap_large_file_reads: true,
            max_read_lines: 350,
            max_tool_output_chars: 3600,
            strict_memory_gate: true,
            inject_efficiency_prompt: true,
        }
    }
}

pub fn apply_token_saver_profile(cfg: &mut MonitorConfig, profile: &str) {
    match profile {
        "off" => {
            cfg.token_saver_profile = "off".to_string();
            cfg.token_saver_enabled = false;
            cfg.compress_command_output = false;
            cfg.dedup_file_reads = false;
            cfg.cap_large_file_reads = false;
            cfg.strict_memory_gate = false;
            cfg.inject_efficiency_prompt = false;
        }
        "aggressive" => {
            cfg.token_saver_profile = "aggressive".to_string();
            cfg.token_saver_enabled = true;
            cfg.compress_command_output = true;
            cfg.dedup_file_reads = true;
            cfg.cap_large_file_reads = true;
            cfg.max_read_lines = 220;
            cfg.max_tool_output_chars = 2200;
            cfg.strict_memory_gate = true;
            cfg.inject_efficiency_prompt = true;
            cfg.max_inject_tokens = 260;
            cfg.split_tokens = 180_000;
            cfg.warn_tokens = 140_000;
            cfg.auto_compact_pct = 18;
            cfg.subagent_split_tokens = 200_000;
            cfg.subagent_warn_tokens = 150_000;
        }
        _ => {
            cfg.token_saver_profile = "balanced".to_string();
            cfg.token_saver_enabled = true;
            cfg.compress_command_output = true;
            cfg.dedup_file_reads = true;
            cfg.cap_large_file_reads = true;
            cfg.max_read_lines = 350;
            cfg.max_tool_output_chars = 3600;
            cfg.strict_memory_gate = true;
            cfg.inject_efficiency_prompt = true;
            cfg.max_inject_tokens = 450;
            cfg.split_tokens = 300_000;
            cfg.warn_tokens = 225_000;
            cfg.auto_compact_pct = 30;
            cfg.subagent_split_tokens = 240_000;
            cfg.subagent_warn_tokens = 180_000;
        }
    }
}

pub fn load_monitor_config() -> MonitorConfig {
    let p = get_store_dir().join("settings.json");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_monitor_config(patch: &Value) -> MonitorConfig {
    let _guard = CONFIG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut next = load_monitor_config();
    // Apply preset profile FIRST so explicit fine-grained overrides in the same patch take precedence.
    if let Some(prof) = patch.get("tokenSaverProfile").and_then(|v| v.as_str()) {
        if matches!(prof, "off" | "balanced" | "aggressive") {
            apply_token_saver_profile(&mut next, prof);
        }
    }
    if let Some(b) = patch.get("autoCompactEnabled").and_then(|v| v.as_bool()) {
        next.auto_compact_enabled = b;
    }
    if let Some(st) = patch.get("splitTokens").and_then(|v| v.as_f64()) {
        next.split_tokens = (st.round() as u64).clamp(80_000, 960_000);
        let wt = patch
            .get("warnTokens")
            .and_then(|v| v.as_f64())
            .map(|w| w.round() as u64)
            .unwrap_or(((next.split_tokens as f64) * 0.75).round() as u64);
        next.warn_tokens = wt.min(next.split_tokens.saturating_sub(20_000));
        next.auto_compact_pct = ((next.split_tokens as f64 / 1_000_000.0) * 100.0).round() as u64;
    } else if let Some(pct) = patch.get("autoCompactPct").and_then(|v| v.as_f64()) {
        next.auto_compact_pct = (pct.round() as u64).clamp(10, 96);
        next.split_tokens = (1_000_000 * next.auto_compact_pct) / 100;
        next.warn_tokens = ((next.split_tokens as f64) * 0.75).round() as u64;
    }
    if patch.get("splitTokens").is_none() {
        if let Some(wt) = patch.get("warnTokens").and_then(|v| v.as_f64()) {
            next.warn_tokens = (wt.round() as u64)
                .clamp(50_000, next.split_tokens.saturating_sub(10_000).max(50_000));
        }
    }
    if let Some(sst) = patch.get("subagentSplitTokens").and_then(|v| v.as_f64()) {
        next.subagent_split_tokens = (sst.round() as u64).clamp(100_000, 960_000);
        next.subagent_warn_tokens = ((next.subagent_split_tokens as f64) * 0.75).round() as u64;
    }
    if let Some(mb) = patch.get("splitFullMB").and_then(|v| v.as_f64()) {
        if mb >= 1.0 {
            next.split_full_bytes = (mb * 1024.0 * 1024.0).round() as u64;
            next.warn_full_bytes = ((next.split_full_bytes as f64) * 0.6).round() as u64;
        }
    }
    if let Some(sp) = patch.get("splitSteps").and_then(|v| v.as_f64()) {
        if sp >= 50.0 {
            next.split_steps = sp.round() as u64;
            next.warn_steps = (sp * 0.67).round() as u64;
        }
    }
    if let Some(mode) = patch.get("autoCompactMode").and_then(|v| v.as_str()) {
        if matches!(mode, "agent_handoff" | "checkpoint_and_prompt" | "auto_rollover") {
            next.auto_compact_mode = mode.to_string();
        }
    }
    if let Some(b) = patch.get("blockOnRunningSubagents").and_then(|v| v.as_bool()) {
        next.block_on_running_subagents = b;
    }
    if let Some(b) = patch.get("archiveOldOnRollover").and_then(|v| v.as_bool()) {
        next.archive_old_on_rollover = b;
    }
    if let Some(b) = patch.get("autoMemoryExtract").and_then(|v| v.as_bool()) {
        next.auto_memory_extract = b;
    }
    if let Some(b) = patch.get("autoMemoryInject").and_then(|v| v.as_bool()) {
        next.auto_memory_inject = b;
    }
    if let Some(mt) = patch.get("maxInjectTokens").and_then(|v| v.as_f64()) {
        next.max_inject_tokens = (mt.round() as u64).clamp(200, 2400);
    }
    if let Some(b) = patch.get("cacheEnabled").and_then(|v| v.as_bool()) {
        next.cache_enabled = b;
    }
    if let Some(mb) = patch.get("maxCacheMB").and_then(|v| v.as_f64()) {
        next.max_cache_mb = (mb.round() as u64).clamp(8, 512);
    }
    if let Some(b) = patch.get("tokenSaverEnabled").and_then(|v| v.as_bool()) {
        next.token_saver_enabled = b;
        if !b {
            next.token_saver_profile = "off".to_string();
        } else if next.token_saver_profile == "off" {
            next.token_saver_profile = "balanced".to_string();
        }
    }
    if let Some(b) = patch.get("compressCommandOutput").and_then(|v| v.as_bool()) {
        next.compress_command_output = b;
    }
    if let Some(b) = patch.get("dedupFileReads").and_then(|v| v.as_bool()) {
        next.dedup_file_reads = b;
    }
    if let Some(b) = patch.get("capLargeFileReads").and_then(|v| v.as_bool()) {
        next.cap_large_file_reads = b;
    }
    if let Some(n) = patch.get("maxReadLines").and_then(|v| v.as_f64()) {
        next.max_read_lines = (n.round() as u64).clamp(120, 800);
    }
    if let Some(n) = patch.get("maxToolOutputChars").and_then(|v| v.as_f64()) {
        next.max_tool_output_chars = (n.round() as u64).clamp(1200, 16000);
    }
    if let Some(b) = patch.get("strictMemoryGate").and_then(|v| v.as_bool()) {
        next.strict_memory_gate = b;
    }
    if let Some(b) = patch.get("injectEfficiencyPrompt").and_then(|v| v.as_bool()) {
        next.inject_efficiency_prompt = b;
    }

    let p = get_store_dir().join("settings.json");
    if let Ok(text) = serde_json::to_string_pretty(&next) {
        let _ = atomic_write_bytes(&p, text.as_bytes());
    }
    next
}

// ---------------------------------------------------------------------------
// 2. Local Memory Bank (`memory.db` — SQLite + FTS5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub fingerprint: String,
    pub workspace_key: String,
    pub workspace_label: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub tags: String,
    pub pinned: i64,
    pub source_conv_id: String,
    pub token_est: i64,
    pub recall_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionEventRow {
    pub id: i64,
    pub conversation_id: String,
    pub new_conversation_id: String,
    pub mode: String,
    pub before_tokens: i64,
    pub after_tokens: i64,
    pub memory_id: String,
    pub summary_preview: String,
    pub created_at: i64,
}

fn is_db_initialized(p: &Path) -> bool {
    let set = INIT_DB_PATHS.get_or_init(|| Mutex::new(HashSet::new()));
    let g = set.lock().unwrap_or_else(|e| e.into_inner());
    g.contains(p) && p.is_file()
}

fn mark_db_initialized(p: &Path) {
    let set = INIT_DB_PATHS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut g = set.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() > 64 {
        g.clear();
    }
    g.insert(p.to_path_buf());
}

fn configure_conn_fast(conn: &Connection) {
    let _ = conn.busy_timeout(Duration::from_millis(3000));
    let _ = conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;");
}

pub fn open_memory_db() -> rusqlite::Result<Connection> {
    let p = get_store_dir().join("memory.db");
    let conn = Connection::open(&p)?;
    configure_conn_fast(&conn);
    if is_db_initialized(&p) {
        return Ok(conn);
    }
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if ver < MEMORY_SCHEMA_VER {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS memories (
               id TEXT PRIMARY KEY,
               fingerprint TEXT UNIQUE NOT NULL,
               workspace_key TEXT NOT NULL DEFAULT 'global',
               workspace_label TEXT NOT NULL DEFAULT '全局通用 (Global)',
               kind TEXT NOT NULL DEFAULT 'note',
               title TEXT NOT NULL,
               content TEXT NOT NULL,
               tags TEXT NOT NULL DEFAULT '',
               pinned INTEGER NOT NULL DEFAULT 0,
               source_conv_id TEXT NOT NULL DEFAULT '',
               token_est INTEGER NOT NULL DEFAULT 0,
               recall_count INTEGER NOT NULL DEFAULT 0,
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_memories_ws_updated
               ON memories(workspace_key, pinned DESC, updated_at DESC);
             CREATE INDEX IF NOT EXISTS idx_memories_source_conv
               ON memories(source_conv_id, kind);
             CREATE INDEX IF NOT EXISTS idx_memories_prune
               ON memories(pinned, kind, updated_at);
             CREATE TABLE IF NOT EXISTS compaction_history (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               conversation_id TEXT NOT NULL,
               new_conversation_id TEXT NOT NULL DEFAULT '',
               mode TEXT NOT NULL,
               before_tokens INTEGER NOT NULL DEFAULT 0,
               after_tokens INTEGER NOT NULL DEFAULT 0,
               memory_id TEXT NOT NULL DEFAULT '',
               summary_preview TEXT NOT NULL DEFAULT '',
               created_at INTEGER NOT NULL
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
               id UNINDEXED,
               workspace_key UNINDEXED,
               title,
               content,
               tags,
               search_tokens,
               tokenize = 'unicode61 remove_diacritics 2'
             );
             PRAGMA user_version = 10;",
        )?;
    }
    mark_db_initialized(&p);
    Ok(conn)
}

pub fn open_memory_db_ro() -> rusqlite::Result<Connection> {
    let p = get_store_dir().join("memory.db");
    if is_db_initialized(&p) {
        if let Ok(conn) = Connection::open_with_flags(
            &p,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = conn.busy_timeout(Duration::from_millis(2000));
            return Ok(conn);
        }
    }
    open_memory_db()
}

pub fn build_search_tokens(text: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let mut ascii_run = String::new();

    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if run.len() >= 2 {
            for w in run.windows(2) {
                let bg: String = w.iter().collect();
                if seen.insert(bg.clone()) {
                    out.push(bg);
                }
            }
        } else if run.len() == 1 {
            let s = run[0].to_string();
            if seen.insert(s.clone()) {
                out.push(s);
            }
        }
        run.clear();
    };

    let flush_ascii = |run: &mut String, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if run.len() >= 2 {
            let low = run.to_ascii_lowercase();
            if seen.insert(low.clone()) {
                out.push(low);
            }
        }
        run.clear();
    };

    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_ascii(&mut ascii_run, &mut tokens, &mut seen);
            cjk_run.push(ch);
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut tokens, &mut seen);
            ascii_run.push(ch);
        } else {
            flush_cjk(&mut cjk_run, &mut tokens, &mut seen);
            flush_ascii(&mut ascii_run, &mut tokens, &mut seen);
        }
    }
    flush_cjk(&mut cjk_run, &mut tokens, &mut seen);
    flush_ascii(&mut ascii_run, &mut tokens, &mut seen);

    tokens.truncate(480);
    tokens.join(" ")
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    Ok(MemoryRecord {
        id: row.get(0)?,
        fingerprint: row.get(1)?,
        workspace_key: row.get(2)?,
        workspace_label: row.get(3)?,
        kind: row.get(4)?,
        title: row.get(5)?,
        content: row.get(6)?,
        tags: row.get(7)?,
        pinned: row.get(8)?,
        source_conv_id: row.get(9)?,
        token_est: row.get(10)?,
        recall_count: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

fn sync_memory_fts(conn: &Connection, m: &MemoryRecord) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM memories_fts WHERE id = ?1", params![m.id])?;
    let combined = format!("{} {} {}", m.title, m.tags, m.content);
    let search_tokens = build_search_tokens(&combined);
    conn.execute(
        "INSERT INTO memories_fts(id, workspace_key, title, content, tags, search_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![m.id, m.workspace_key, m.title, m.content, m.tags, search_tokens],
    )?;
    Ok(())
}

#[derive(Debug, Default)]
pub struct UpsertMemoryInput {
    pub id: String,
    pub workspace_key: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub tags: String,
    pub pinned: Option<bool>,
    pub source_conv_id: String,
}

pub fn upsert_memory(input: UpsertMemoryInput) -> Result<MemoryRecord, String> {
    let content = input.content.trim().to_string();
    let title = if !input.title.trim().is_empty() {
        input.title.trim().to_string()
    } else {
        content.lines().next().unwrap_or("未命名记忆").chars().take(60).collect()
    };
    if content.is_empty() {
        return Err("记忆内容不能为空".to_string());
    }
    let ws_key = normalize_workspace_key(&input.workspace_key);
    let ws_label = workspace_label_from_key(&ws_key);
    let kind = if input.kind.trim().is_empty() {
        "note".to_string()
    } else {
        input.kind.trim().to_string()
    };
    let tags = input.tags.trim().to_string();
    let token_est = estimate_tokens_simple(&format!("{title}\n{content}"));
    let now = now_ms();
    let fp = sha256_hex(format!("{ws_key}|{kind}|{title}|{content}").as_bytes());

    let mut conn = open_memory_db().map_err(|e| format!("打开 memory.db 失败: {e}"))?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("开启记忆事务失败: {e}"))?;

    // Check existing by id or fingerprint or same source_conv_id + checkpoint/milestone
    let existing: Option<MemoryRecord> = if !input.id.trim().is_empty() {
        tx.query_row(
            "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
             FROM memories WHERE id = ?1",
            params![input.id.trim()],
            row_to_memory,
        )
        .optional()
        .unwrap_or(None)
    } else {
        let by_fp = tx
            .query_row(
                "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
                 FROM memories WHERE fingerprint = ?1",
                params![fp],
                row_to_memory,
            )
            .optional()
            .unwrap_or(None);
        if by_fp.is_some() {
            by_fp
        } else if !input.source_conv_id.is_empty() && matches!(kind.as_str(), "checkpoint" | "milestone") {
            let by_conv = tx
                .query_row(
                    "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
                     FROM memories WHERE source_conv_id = ?1 AND kind = ?2 ORDER BY updated_at DESC LIMIT 1",
                    params![input.source_conv_id, kind],
                    row_to_memory,
                )
                .optional()
                .unwrap_or(None);
            if by_conv.is_some() {
                by_conv
            } else if tags.split(',').any(|t| t.trim() == "auto") {
                // Merge Part 1 / Part 2 / Part 3 auto-series snapshots sharing the same normalized base title
                let base_new = normalize_series_memory_title(&title);
                if base_new.chars().count() >= 4 {
                    let mut matched = None;
                    if let Ok(mut stmt) = tx.prepare(
                        "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
                         FROM memories WHERE workspace_key = ?1 AND kind = ?2 AND pinned = 0 ORDER BY updated_at DESC LIMIT 24",
                    ) {
                        if let Ok(rows) = stmt.query_map(params![ws_key, kind], row_to_memory) {
                            for m in rows.flatten() {
                                if m.tags.split(',').any(|t| t.trim() == "auto")
                                    && normalize_series_memory_title(&m.title) == base_new
                                {
                                    matched = Some(m);
                                    break;
                                }
                            }
                        }
                    }
                    matched
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };

    let rec = if let Some(prev) = existing {
        // Avoid UNIQUE conflict if editing a record so its fingerprint matches a different existing row
        let dup_other: Option<String> = tx
            .query_row(
                "SELECT id FROM memories WHERE fingerprint = ?1 AND id != ?2",
                params![fp, prev.id],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        if let Some(other_id) = dup_other {
            let _ = tx.execute("DELETE FROM memories_fts WHERE id = ?1", params![other_id]);
            let _ = tx.execute("DELETE FROM memories WHERE id = ?1", params![other_id]);
        }
        let pinned_val = match input.pinned {
            Some(b) => if b { 1 } else { 0 },
            None => prev.pinned,
        };
        tx.execute(
            "UPDATE memories SET fingerprint=?1, workspace_key=?2, workspace_label=?3, kind=?4,
             title=?5, content=?6, tags=?7, pinned=?8, source_conv_id=?9, token_est=?10, updated_at=?11 WHERE id=?12",
            params![fp, ws_key, ws_label, kind, title, content, tags, pinned_val, input.source_conv_id, token_est, now, prev.id],
        )
        .map_err(|e| format!("更新记忆失败: {e}"))?;
        MemoryRecord {
            fingerprint: fp,
            workspace_key: ws_key,
            workspace_label: ws_label,
            kind,
            title,
            content,
            tags,
            pinned: pinned_val,
            source_conv_id: input.source_conv_id,
            token_est,
            updated_at: now,
            ..prev
        }
    } else {
        let id = format!("mem_{:x}_{}", (now as u64) & 0xffff_ffff, &fp[..8]);
        let pinned_val = if input.pinned.unwrap_or(false) { 1 } else { 0 };
        tx.execute(
            "INSERT INTO memories(id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0,?12,?12)",
            params![id, fp, ws_key, ws_label, kind, title, content, tags, pinned_val, input.source_conv_id, token_est, now],
        )
        .map_err(|e| format!("写入记忆失败: {e}"))?;
        MemoryRecord {
            id,
            fingerprint: fp,
            workspace_key: ws_key,
            workspace_label: ws_label,
            kind,
            title,
            content,
            tags,
            pinned: pinned_val,
            source_conv_id: input.source_conv_id,
            token_est,
            recall_count: 0,
            created_at: now,
            updated_at: now,
        }
    };

    sync_memory_fts(&tx, &rec).map_err(|e| format!("同步 FTS 索引失败: {e}"))?;
    tx.commit().map_err(|e| format!("提交记忆事务失败: {e}"))?;
    Ok(rec)
}

pub fn strip_part_suffix(raw_title: &str) -> String {
    let mut t = raw_title.trim();
    while let Some(pos) = t.rfind("(Part ") {
        if t.ends_with(')') {
            let num_str = &t[pos + 6..t.len() - 1];
            if num_str.trim().parse::<u32>().is_ok() {
                t = t[..pos].trim_end();
                continue;
            }
        }
        break;
    }
    t.to_string()
}

fn normalize_series_memory_title(raw: &str) -> String {
    let mut t = raw.trim();
    // Strip trailing short-id like " (461f71ba)"
    if t.ends_with(')') {
        if let Some(pos) = t.rfind(" (") {
            let inside = &t[pos + 2..t.len() - 1];
            if inside.len() >= 6 && inside.len() <= 12 && inside.chars().all(|c| c.is_ascii_hexdigit()) {
                t = t[..pos].trim_end();
            }
        }
    }
    strip_part_suffix(t).to_ascii_lowercase()
}

pub fn toggle_pin_memory(id: &str, pinned: Option<bool>) -> Option<MemoryRecord> {
    let mut conn = open_memory_db().ok()?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .ok()?;
    let mut rec = tx
        .query_row(
            "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
             FROM memories WHERE id = ?1",
            params![id],
            row_to_memory,
        )
        .optional()
        .ok()??;
    let next_pin = match pinned {
        Some(b) => if b { 1 } else { 0 },
        None => if rec.pinned != 0 { 0 } else { 1 },
    };
    let now = now_ms();
    tx.execute(
        "UPDATE memories SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
        params![next_pin, now, id],
    )
    .ok()?;
    tx.commit().ok()?;
    rec.pinned = next_pin;
    rec.updated_at = now;
    Some(rec)
}

pub fn delete_memory(id: &str) -> bool {
    let Ok(mut conn) = open_memory_db() else {
        return false;
    };
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return false;
    };
    let _ = tx.execute("DELETE FROM memories_fts WHERE id = ?1", params![id]);
    let deleted = tx
        .execute("DELETE FROM memories WHERE id = ?1", params![id])
        .map(|n| n > 0)
        .unwrap_or(false);
    tx.commit().is_ok() && deleted
}

pub fn prune_memories(opts: &Value) -> Value {
    let cfg = load_monitor_config();
    let max_per_ws = opts
        .get("maxPerWorkspace")
        .and_then(|v| v.as_u64())
        .unwrap_or(cfg.max_auto_snapshots_per_workspace) as usize;
    let max_total = opts
        .get("maxTotal")
        .and_then(|v| v.as_u64())
        .unwrap_or(cfg.max_auto_snapshots_total) as usize;
    let stale_days = opts
        .get("staleDays")
        .and_then(|v| v.as_u64())
        .unwrap_or(cfg.stale_snapshot_days);
    let cutoff = now_ms().saturating_sub((stale_days as i64).saturating_mul(86_400_000));

    let Ok(mut conn) = open_memory_db() else {
        return json!({ "removed": 0, "staleRemoved": 0, "capRemoved": 0 });
    };
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return json!({ "removed": 0, "staleRemoved": 0, "capRemoved": 0 });
    };

    let mut stale_ids: Vec<String> = Vec::new();
    if let Ok(mut stmt) = tx.prepare(
        "SELECT id FROM memories WHERE pinned = 0 AND kind IN ('checkpoint','milestone') AND recall_count = 0 AND updated_at < ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![cutoff], |r| r.get::<_, String>(0)) {
            for id in rows.flatten() {
                stale_ids.push(id);
            }
        }
    }
    for id in &stale_ids {
        let _ = tx.execute("DELETE FROM memories_fts WHERE id = ?1", params![id]);
        let _ = tx.execute("DELETE FROM memories WHERE id = ?1", params![id]);
    }

    let mut cap_ids: Vec<String> = Vec::new();
    let mut ws_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut total_auto = 0usize;
    if let Ok(mut stmt) = tx.prepare(
        "SELECT id, workspace_key FROM memories WHERE pinned = 0 AND kind IN ('checkpoint','milestone') ORDER BY updated_at DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (id, ws) in rows.flatten() {
                let c = ws_counts.entry(ws).or_insert(0);
                *c += 1;
                total_auto += 1;
                if *c > max_per_ws || total_auto > max_total {
                    cap_ids.push(id);
                }
            }
        }
    }
    for id in &cap_ids {
        let _ = tx.execute("DELETE FROM memories_fts WHERE id = ?1", params![id]);
        let _ = tx.execute("DELETE FROM memories WHERE id = ?1", params![id]);
    }
    let _ = tx.commit();

    json!({
        "removed": stale_ids.len() + cap_ids.len(),
        "staleRemoved": stale_ids.len(),
        "capRemoved": cap_ids.len()
    })
}

fn build_fts_query(raw: &str) -> String {
    let tokens = build_search_tokens(raw);
    let parts: Vec<String> = tokens
        .split_whitespace()
        .take(12)
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect();
    parts.join(" OR ")
}

fn kind_matches_filter(kind: &str, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    if filter == "auto" {
        return matches!(kind, "checkpoint" | "milestone" | "auto");
    }
    kind == filter
}

fn search_memories_with_conn(
    conn: &Connection,
    query: &str,
    workspace_key: &str,
    kind: &str,
    limit: usize,
    include_global: bool,
) -> Vec<MemoryRecord> {
    let lim = limit.clamp(1, 200) as i64;
    let ws = if workspace_key.trim().is_empty() {
        String::new()
    } else {
        normalize_workspace_key(workspace_key)
    };
    let k_filter = kind.trim();

    let ws_clause = if ws.is_empty() {
        "1=1"
    } else if include_global {
        "(m.workspace_key = :ws OR m.workspace_key = 'global')"
    } else {
        "m.workspace_key = :ws"
    };
    let kind_clause = if k_filter.is_empty() {
        "1=1"
    } else if k_filter == "auto" {
        "m.kind IN ('checkpoint','milestone','auto')"
    } else {
        "m.kind = :kind"
    };

    let fts_q = build_fts_query(query.trim());
    if !fts_q.is_empty() {
        let order_clause = if ws.is_empty() {
            "ORDER BY m.pinned DESC, bm25(memories_fts) ASC, m.updated_at DESC"
        } else {
            "ORDER BY CASE WHEN m.workspace_key = :ws THEN 0 ELSE 1 END ASC, m.pinned DESC, bm25(memories_fts) ASC, m.updated_at DESC"
        };
        let sql = format!(
            "SELECT m.id,m.fingerprint,m.workspace_key,m.workspace_label,m.kind,m.title,m.content,m.tags,m.pinned,m.source_conv_id,m.token_est,m.recall_count,m.created_at,m.updated_at
             FROM memories_fts f JOIN memories m ON m.id = f.id
             WHERE memories_fts MATCH :q AND {ws_clause} AND {kind_clause}
             {order_clause}
             LIMIT :lim"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            let mut bound: Vec<(&str, &dyn rusqlite::ToSql)> = vec![(":q", &fts_q), (":lim", &lim)];
            if !ws.is_empty() {
                bound.push((":ws", &ws));
            }
            if !k_filter.is_empty() && k_filter != "auto" {
                bound.push((":kind", &k_filter));
            }
            if let Ok(rows) = stmt.query_map(bound.as_slice(), row_to_memory) {
                let res: Vec<MemoryRecord> = rows.flatten().collect();
                if !res.is_empty() {
                    return res;
                }
            }
        }
    }

    // Fallback: direct SQL with workspace & kind pushed into WHERE clause
    let q_low = query.trim().to_ascii_lowercase();
    let fetch_lim: i64 = if q_low.is_empty() { lim } else { (lim * 4).max(200) };
    let order_clause = if ws.is_empty() {
        "ORDER BY m.pinned DESC, m.updated_at DESC"
    } else {
        "ORDER BY CASE WHEN m.workspace_key = :ws THEN 0 ELSE 1 END ASC, m.pinned DESC, m.updated_at DESC"
    };
    let sql = format!(
        "SELECT m.id,m.fingerprint,m.workspace_key,m.workspace_label,m.kind,m.title,m.content,m.tags,m.pinned,m.source_conv_id,m.token_est,m.recall_count,m.created_at,m.updated_at
         FROM memories m
         WHERE {ws_clause} AND {kind_clause}
         {order_clause}
         LIMIT :lim"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let mut bound: Vec<(&str, &dyn rusqlite::ToSql)> = vec![(":lim", &fetch_lim)];
    if !ws.is_empty() {
        bound.push((":ws", &ws));
    }
    if !k_filter.is_empty() && k_filter != "auto" {
        bound.push((":kind", &k_filter));
    }
    let Ok(rows) = stmt.query_map(bound.as_slice(), row_to_memory) else {
        return Vec::new();
    };
    let mut out: Vec<MemoryRecord> = rows
        .flatten()
        .filter(|m| {
            let kind_ok = kind_matches_filter(&m.kind, k_filter);
            let q_ok = q_low.is_empty()
                || m.title.to_ascii_lowercase().contains(&q_low)
                || m.content.to_ascii_lowercase().contains(&q_low)
                || m.tags.to_ascii_lowercase().contains(&q_low);
            kind_ok && q_ok
        })
        .collect();
    out.truncate(limit);
    out
}

pub fn search_memories(
    query: &str,
    workspace_key: &str,
    kind: &str,
    limit: usize,
    include_global: bool,
) -> Vec<MemoryRecord> {
    let Ok(conn) = open_memory_db_ro() else {
        return Vec::new();
    };
    search_memories_with_conn(&conn, query, workspace_key, kind, limit, include_global)
}

fn strip_compaction_boilerplate(input: &str) -> String {
    let trimmed = input.trim();
    if !trimmed.contains("本地无损压缩延续上下文") {
        return trimmed.to_string();
    }
    let mut kept = Vec::new();
    let mut in_goal_or_files = false;
    for line in trimmed.lines() {
        let t = line.trim();
        if t.starts_with("# 本地无损压缩延续上下文")
            || t.starts_with("> 原会话负载")
            || t.starts_with("conversation://")
        {
            continue;
        }
        if t.starts_with("## ") {
            in_goal_or_files = t.contains("核心目标") || t.contains("指令") || t.contains("下一步") || t.contains("待办");
            continue;
        }
        if in_goal_or_files && !t.is_empty() {
            let cleaned = t.trim_start_matches(|c: char| c == '-' || c == '*' || c.is_whitespace());
            if !cleaned.is_empty() {
                kept.push(cleaned);
            }
        }
    }
    kept.join(" ")
}

fn is_low_signal_recall_token(tok: &str) -> bool {
    let t = tok.trim();
    if t.chars().count() < 2 {
        return true;
    }
    matches!(
        t,
        "本地" | "无损" | "压缩" | "延续" | "上下" | "下文" | "核心" | "目标" | "指令"
            | "改动" | "已改" | "文件" | "会话" | "源自" | "原会" | "负载" | "这个"
            | "实现" | "帮助" | "帮我" | "一下" | "一个" | "可以" | "怎么" | "如何"
            | "plugin" | "file" | "files" | "code" | "the" | "and" | "for" | "with"
            | "this" | "that" | "from" | "conversation" | "part" | "step" | "task"
    )
}

fn extract_signal_tokens(text: &str) -> HashSet<String> {
    build_search_tokens(text)
        .split_whitespace()
        .filter(|t| !is_low_signal_recall_token(t))
        .map(|t| t.to_string())
        .collect()
}

fn count_token_overlap(signal_tokens: &HashSet<String>, m: &MemoryRecord) -> usize {
    if signal_tokens.is_empty() {
        return 0;
    }
    let hay = format!("{} {} {}", m.title, m.tags, m.content).to_lowercase();
    signal_tokens.iter().filter(|tok| hay.contains(tok.as_str())).count()
}

pub fn recall_memories_for_prompt_gated(
    workspace_key: &str,
    user_input: &str,
    max_tokens: u64,
    exclude_conv_id: &str,
    strict_gate: bool,
) -> (Vec<MemoryRecord>, i64, i64) {
    let ws = normalize_workspace_key(workspace_key);
    let is_ephemeral_ws = ws == "global"
        || ws.contains("/antigravity/brain/")
        || ws.contains("/temp/")
        || ws.contains("/tmp/");

    let effective_query = if strict_gate {
        strip_compaction_boilerplate(user_input)
    } else {
        user_input.trim().to_string()
    };
    let raw_input_low = user_input.to_ascii_lowercase();
    let signal_tokens = if strict_gate {
        extract_signal_tokens(&effective_query)
    } else {
        HashSet::new()
    };

    let Ok(mut conn) = open_memory_db() else {
        return (Vec::new(), 0, 0);
    };

    let mut matched_by_query = false;
    let mut gated_tokens = 0i64;
    let mut candidates = if !effective_query.trim().is_empty()
        && (!strict_gate || !signal_tokens.is_empty())
    {
        let hits = search_memories_with_conn(&conn, &effective_query, &ws, "", 20, true);
        if !hits.is_empty() {
            matched_by_query = true;
        }
        hits
    } else {
        Vec::new()
    };

    if strict_gate && matched_by_query {
        let mut kept = Vec::new();
        for m in candidates {
            let is_auto = matches!(m.kind.as_str(), "checkpoint" | "milestone");
            let same_real_ws = !is_ephemeral_ws && m.workspace_key == ws;
            let short_src: String = m.source_conv_id.chars().take(8).collect();
            let explicitly_named = short_src.len() >= 6
                && raw_input_low.contains(&short_src.to_ascii_lowercase());
            let overlap = count_token_overlap(&signal_tokens, &m);
            // Never leak unrelated unpinned auto-snapshots from global/other workspaces
            if is_auto && m.pinned == 0 && !same_real_ws && !explicitly_named {
                gated_tokens += m.token_est.clamp(24, 240);
                continue;
            }
            // Require meaningful topical overlap (at least 2 signal tokens, or 1 if same-workspace/pinned)
            let min_overlap = if same_real_ws || m.pinned != 0 { 1 } else { 2 };
            if overlap < min_overlap && !explicitly_named {
                gated_tokens += m.token_est.clamp(24, 240);
                continue;
            }
            kept.push(m);
        }
        candidates = kept;
    }

    if candidates.is_empty() {
        let fallback = search_memories_with_conn(&conn, "", &ws, "", 12, true);
        if strict_gate {
            // In strict mode, never dump unpinned auto-snapshots from unrelated sessions
            for m in fallback {
                let is_auto = matches!(m.kind.as_str(), "checkpoint" | "milestone");
                let same_real_ws = !is_ephemeral_ws && m.workspace_key == ws;
                if m.pinned != 0 && (same_real_ws || (!is_auto && !is_ephemeral_ws)) {
                    candidates.push(m);
                } else {
                    gated_tokens += m.token_est.clamp(24, 240);
                }
            }
        } else {
            candidates = fallback;
        }
    }

    let mut picked: Vec<MemoryRecord> = Vec::new();
    let mut seen_sigs: HashSet<String> = HashSet::new();
    let mut total_tok = 0i64;
    let effective_max = if strict_gate { max_tokens.min(450) } else { max_tokens };
    let budget = effective_max.max(120) as i64;
    let max_items = if strict_gate { 4 } else { 8 };
    let per_item_cap = if strict_gate { 150 } else { 240 };

    for m in candidates {
        if !exclude_conv_id.is_empty() && m.source_conv_id == exclude_conv_id {
            continue;
        }
        // Avoid injecting near-identical checkpoint + milestone pairs from the same source
        let content_sig: String = m.content.chars().take(80).collect();
        let dedup_sig = format!("{}|{}|{content_sig}", m.title.trim(), m.source_conv_id);
        if !seen_sigs.insert(dedup_sig) {
            gated_tokens += m.token_est.max(24).min(per_item_cap);
            continue;
        }
        let cost = m.token_est.max(24).min(per_item_cap);
        if !picked.is_empty() && total_tok + cost > budget {
            gated_tokens += cost;
            continue;
        }
        total_tok += cost;
        picked.push(m);
        if picked.len() >= max_items || total_tok >= budget {
            break;
        }
    }

    if !picked.is_empty() {
        if let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            for m in &picked {
                let _ = tx.execute(
                    "UPDATE memories SET recall_count = recall_count + 1 WHERE id = ?1",
                    params![m.id],
                );
            }
            let _ = tx.commit();
        }
    }
    (picked, total_tok, gated_tokens)
}

pub fn find_existing_compaction_target(conv_id: &str) -> Option<(String, String)> {
    if conv_id.is_empty() {
        return None;
    }
    let conn = open_memory_db_ro().ok()?;
    conn.query_row(
        "SELECT new_conversation_id, summary_preview FROM compaction_history
         WHERE conversation_id = ?1 AND new_conversation_id != ''
         ORDER BY id DESC LIMIT 1",
        params![conv_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

pub fn record_compaction_event(
    conversation_id: &str,
    new_conversation_id: &str,
    mode: &str,
    before_tokens: u64,
    after_tokens: u64,
    memory_id: &str,
    summary_preview: &str,
) {
    if let Ok(conn) = open_memory_db() {
        let _ = conn.execute(
            "INSERT INTO compaction_history(conversation_id,new_conversation_id,mode,before_tokens,after_tokens,memory_id,summary_preview,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                conversation_id,
                new_conversation_id,
                mode,
                before_tokens as i64,
                after_tokens as i64,
                memory_id,
                summary_preview,
                now_ms()
            ],
        );
    }
}

pub fn get_memory_summary_stats(workspace_key: &str) -> Value {
    let mem_path = get_store_dir().join("memory.db");
    let wal_path = get_store_dir().join("memory.db-wal");
    let db_bytes = fs::metadata(&mem_path).map(|m| m.len()).unwrap_or(0)
        + fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

    let Ok(conn) = open_memory_db_ro() else {
        return json!({
            "totalEntries": 0, "pinnedEntries": 0, "workspaceEntries": 0,
            "totalRecalls": 0, "dbBytes": db_bytes, "recentCompactions": []
        });
    };

    let (total_entries, pinned_entries, total_recalls): (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN pinned != 0 THEN 1 ELSE 0 END),0), COALESCE(SUM(recall_count),0) FROM memories",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap_or((0, 0, 0));

    let ws_entries: i64 = if workspace_key.trim().is_empty() {
        total_entries
    } else {
        let ws = normalize_workspace_key(workspace_key);
        conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE workspace_key = ?1 OR workspace_key = 'global'",
            params![ws],
            |r| r.get(0),
        )
        .unwrap_or(0)
    };

    let mut recent = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,conversation_id,new_conversation_id,mode,before_tokens,after_tokens,memory_id,summary_preview,created_at
         FROM compaction_history ORDER BY id DESC LIMIT 8",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(CompactionEventRow {
                id: r.get(0)?,
                conversation_id: r.get(1)?,
                new_conversation_id: r.get(2)?,
                mode: r.get(3)?,
                before_tokens: r.get(4)?,
                after_tokens: r.get(5)?,
                memory_id: r.get(6)?,
                summary_preview: r.get(7)?,
                created_at: r.get(8)?,
            })
        }) {
            for row in rows.flatten() {
                recent.push(row);
            }
        }
    }

    json!({
        "totalEntries": total_entries,
        "pinnedEntries": pinned_entries,
        "workspaceEntries": ws_entries,
        "totalRecalls": total_recalls,
        "dbBytes": db_bytes,
        "recentCompactions": recent
    })
}

// ---------------------------------------------------------------------------
// 3. Multi-Layer Local Cache (`local_cache.db`)
// ---------------------------------------------------------------------------

pub fn open_cache_db() -> rusqlite::Result<Connection> {
    let p = get_store_dir().join("local_cache.db");
    let conn = Connection::open(&p)?;
    configure_conn_fast(&conn);
    if is_db_initialized(&p) {
        return Ok(conn);
    }
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if ver < CACHE_SCHEMA_VER {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS cache_entries (
               cache_key TEXT PRIMARY KEY,
               namespace TEXT NOT NULL,
               etag TEXT NOT NULL DEFAULT '',
               payload TEXT NOT NULL,
               byte_size INTEGER NOT NULL DEFAULT 0,
               compute_ms REAL NOT NULL DEFAULT 0,
               hit_count INTEGER NOT NULL DEFAULT 0,
               created_at INTEGER NOT NULL,
               last_hit_at INTEGER NOT NULL,
               expires_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_cache_ns_exp ON cache_entries(namespace, expires_at);
             CREATE INDEX IF NOT EXISTS idx_cache_lru ON cache_entries(last_hit_at ASC);
             CREATE TABLE IF NOT EXISTS cache_metrics (
               id INTEGER PRIMARY KEY CHECK (id = 1),
               total_hits INTEGER NOT NULL DEFAULT 0,
               total_misses INTEGER NOT NULL DEFAULT 0,
               saved_ms REAL NOT NULL DEFAULT 0,
               saved_bytes INTEGER NOT NULL DEFAULT 0
             );
             INSERT OR IGNORE INTO cache_metrics(id, total_hits, total_misses, saved_ms, saved_bytes)
             VALUES (1, 0, 0, 0, 0);
             CREATE TABLE IF NOT EXISTS token_savings (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               conv_id TEXT NOT NULL DEFAULT '',
               step_idx INTEGER NOT NULL DEFAULT -1,
               tool_name TEXT NOT NULL DEFAULT '',
               strategy TEXT NOT NULL,
               original_tokens INTEGER NOT NULL DEFAULT 0,
               saved_tokens INTEGER NOT NULL DEFAULT 0,
               detail TEXT NOT NULL DEFAULT '',
               raw_path TEXT NOT NULL DEFAULT '',
               created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_ts_created ON token_savings(created_at DESC);
             CREATE INDEX IF NOT EXISTS idx_ts_conv ON token_savings(conv_id);
             CREATE TABLE IF NOT EXISTS kv_state (
               state_key TEXT PRIMARY KEY,
               payload TEXT NOT NULL,
               updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_kv_updated ON kv_state(updated_at);
             PRAGMA user_version = 10;",
        )?;
    }
    mark_db_initialized(&p);
    Ok(conn)
}

pub fn open_cache_db_ro() -> rusqlite::Result<Connection> {
    let p = get_store_dir().join("local_cache.db");
    if is_db_initialized(&p) {
        if let Ok(conn) = Connection::open_with_flags(
            &p,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = conn.busy_timeout(Duration::from_millis(2000));
            return Ok(conn);
        }
    }
    open_cache_db()
}

/// Atomically read a JSON state blob from `kv_state` in `local_cache.db`.
pub fn kv_state_get(key: &str) -> Option<String> {
    let conn = open_cache_db_ro().ok()?;
    conn.query_row(
        "SELECT payload FROM kv_state WHERE state_key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()?
}

/// Atomically read-modify-write a JSON state blob inside an IMMEDIATE SQLite transaction.
pub fn kv_state_update<F, R>(key: &str, f: F) -> Option<R>
where
    F: FnOnce(Option<String>) -> (Option<String>, R),
{
    let mut conn = open_cache_db().ok()?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .ok()?;
    let cur: Option<String> = tx
        .query_row(
            "SELECT payload FROM kv_state WHERE state_key = ?1",
            params![key],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten();
    let (next_val, ret) = f(cur);
    if let Some(payload) = next_val {
        let _ = tx.execute(
            "INSERT INTO kv_state(state_key, payload, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(state_key) DO UPDATE SET payload = excluded.payload, updated_at = excluded.updated_at",
            params![key, payload, now_ms()],
        );
    }
    let _ = tx.commit();
    Some(ret)
}

/// Migrate recent (<14d) legacy `hook_state_*.json` into SQLite `kv_state` if absent,
/// then remove legacy `hook_state_*.json` and `read_tracker_*.json` files from the store directory.
pub fn cleanup_legacy_state_files() -> usize {
    let store = get_store_dir();
    let Ok(entries) = fs::read_dir(&store) else {
        return 0;
    };
    let cutoff_14d = Duration::from_secs(14 * 86_400);
    let sys_now = SystemTime::now();
    let mut removed = 0usize;
    let mut to_migrate: Vec<(String, String)> = Vec::new();
    let mut to_delete: Vec<PathBuf> = Vec::new();

    for ent in entries.flatten() {
        let path = ent.path();
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let fname = ent.file_name().to_string_lossy().to_string();
        if let Some(rest) = fname.strip_prefix("hook_state_").and_then(|s| s.strip_suffix(".json")) {
            let is_recent = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|mt| sys_now.duration_since(mt).unwrap_or_default() <= cutoff_14d)
                .unwrap_or(false);
            if is_recent && !rest.is_empty() {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if !raw.trim().is_empty() {
                        to_migrate.push((format!("hook_state:{rest}"), raw));
                    }
                }
            }
            to_delete.push(path);
        } else if fname.starts_with("read_tracker_") && fname.ends_with(".json") {
            to_delete.push(path);
        }
    }

    if !to_migrate.is_empty() {
        if let Ok(mut conn) = open_cache_db() {
            let now = now_ms();
            if let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
                for (k, v) in &to_migrate {
                    let _ = tx.execute(
                        "INSERT OR IGNORE INTO kv_state(state_key, payload, updated_at) VALUES (?1, ?2, ?3)",
                        params![k, v, now],
                    );
                }
                let _ = tx.commit();
            }
        }
    }

    for p in to_delete {
        if fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Periodically clean up stale raw output logs (> 7d), legacy flat state files, and stale kv_state entries (> 14d).
pub fn maybe_cleanup_stale_artifacts() {
    let now = now_ms() as u64;
    let prev = LAST_CLEANUP_MS.load(Ordering::Relaxed);
    if prev > 0 && now.saturating_sub(prev) < 3_600_000 {
        return;
    }
    if LAST_CLEANUP_MS
        .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let cutoff_7d = Duration::from_secs(7 * 86_400);
    let raw_dir = get_store_dir().join("raw_outputs");
    if let Ok(entries) = fs::read_dir(&raw_dir) {
        let sys_now = SystemTime::now();
        for ent in entries.flatten() {
            if let Ok(md) = ent.metadata() {
                if md.is_file() {
                    if let Ok(mtime) = md.modified() {
                        if sys_now.duration_since(mtime).unwrap_or_default() > cutoff_7d {
                            let _ = fs::remove_file(ent.path());
                        }
                    }
                }
            }
        }
    }
    let _ = cleanup_legacy_state_files();
    if let Ok(conn) = open_cache_db() {
        let cutoff_14d = now_ms().saturating_sub(14 * 86_400_000);
        let _ = conn.execute(
            "DELETE FROM kv_state WHERE updated_at < ?1",
            params![cutoff_14d],
        );
    }
}

fn enforce_cache_budget(conn: &mut Connection, max_cache_mb: u64) {
    let now = now_ms();
    let max_bytes = (max_cache_mb.max(4) as i64).saturating_mul(1024 * 1024);
    let target_bytes = (max_bytes * 4) / 5;
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return;
    };
    // 1. Delete expired entries and legacy Node.js namespaces
    let _ = tx.execute(
        "DELETE FROM cache_entries WHERE (expires_at > 0 AND expires_at < ?1)
         OR namespace IN ('snapshot_prefix', 'snapshot', 'digest_prefix', 'digest')",
        params![now],
    );
    // 2. Enforce max_cache_mb via LRU eviction on last_hit_at ASC
    let total_bytes: i64 = tx
        .query_row(
            "SELECT COALESCE(SUM(byte_size), 0) FROM cache_entries",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if total_bytes > max_bytes {
        let mut to_remove = total_bytes - target_bytes;
        let mut victim_keys: Vec<String> = Vec::new();
        if let Ok(mut stmt) = tx.prepare(
            "SELECT cache_key, byte_size FROM cache_entries ORDER BY last_hit_at ASC LIMIT 500",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (k, sz) in rows.flatten() {
                    victim_keys.push(k);
                    to_remove -= sz.max(1);
                    if to_remove <= 0 {
                        break;
                    }
                }
            }
        }
        for k in victim_keys {
            let _ = tx.execute("DELETE FROM cache_entries WHERE cache_key = ?1", params![k]);
        }
    }
    let _ = tx.commit();
}

pub fn cache_get_with_cfg(
    cfg: &MonitorConfig,
    namespace: &str,
    key: &str,
    expected_etag: &str,
    record_stats: bool,
) -> Option<Value> {
    if !cfg.cache_enabled {
        return None;
    }
    let conn = if record_stats {
        open_cache_db().ok()?
    } else {
        open_cache_db_ro().ok()?
    };
    let full_key = format!("{namespace}:{key}");
    let now = now_ms();
    let row: Option<(String, String, i64, f64, i64)> = conn
        .query_row(
            "SELECT etag, payload, byte_size, compute_ms, expires_at FROM cache_entries WHERE cache_key = ?1",
            params![full_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .ok()?;

    let Some((etag, payload, byte_size, compute_ms, expires_at)) = row else {
        if record_stats {
            let _ = conn.execute("UPDATE cache_metrics SET total_misses = total_misses + 1 WHERE id = 1", []);
        }
        return None;
    };

    if (expires_at > 0 && expires_at < now) || (!expected_etag.is_empty() && etag != expected_etag) {
        if record_stats {
            let _ = conn.execute("UPDATE cache_metrics SET total_misses = total_misses + 1 WHERE id = 1", []);
        }
        return None;
    }

    let parsed: Value = serde_json::from_str(&payload).ok()?;
    if record_stats {
        let _ = conn.execute(
            "UPDATE cache_entries SET hit_count = hit_count + 1, last_hit_at = ?1 WHERE cache_key = ?2",
            params![now, full_key],
        );
        let _ = conn.execute(
            "UPDATE cache_metrics SET total_hits = total_hits + 1, saved_ms = saved_ms + ?1, saved_bytes = saved_bytes + ?2 WHERE id = 1",
            params![compute_ms.max(1.0), byte_size],
        );
    }
    Some(parsed)
}

pub fn cache_set_with_cfg(
    cfg: &MonitorConfig,
    namespace: &str,
    key: &str,
    value: &Value,
    etag: &str,
    compute_ms: f64,
) {
    if !cfg.cache_enabled {
        return;
    }
    let Ok(mut conn) = open_cache_db() else { return };
    let Ok(payload) = serde_json::to_string(value) else { return };
    let full_key = format!("{namespace}:{key}");
    let now = now_ms();
    let ttl_ms = (cfg.cache_ttl_hours as i64).saturating_mul(3_600_000);
    let expires_at = if ttl_ms > 0 { now + ttl_ms } else { 0 };
    let byte_size = payload.len() as i64;
    let _ = conn.execute(
        "INSERT INTO cache_entries(cache_key,namespace,etag,payload,byte_size,compute_ms,hit_count,created_at,last_hit_at,expires_at)
         VALUES (?1,?2,?3,?4,?5,?6,0,?7,?7,?8)
         ON CONFLICT(cache_key) DO UPDATE SET etag=excluded.etag, payload=excluded.payload, byte_size=excluded.byte_size, compute_ms=excluded.compute_ms, last_hit_at=excluded.last_hit_at, expires_at=excluded.expires_at",
        params![full_key, namespace, etag, payload, byte_size, compute_ms, now, expires_at],
    );
    let n = CACHE_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    if n.is_multiple_of(16) {
        enforce_cache_budget(&mut conn, cfg.max_cache_mb);
    }
}

/// Single-connection batched SQLite cache session for high-throughput scans (e.g. workspace symbol map).
/// Defers all hit-count/metric updates and inserts into one WAL transaction on `flush()`.
pub struct CacheBatchSession {
    conn: Connection,
    max_cache_mb: u64,
    ttl_ms: i64,
    now: i64,
    pending_writes: Vec<(String, String, String, String, i64, f64)>,
    hit_keys: Vec<String>,
    total_hits: i64,
    total_misses: i64,
    saved_ms: f64,
    saved_bytes: i64,
}

impl CacheBatchSession {
    pub fn open(cfg: &MonitorConfig) -> Option<Self> {
        if !cfg.cache_enabled {
            return None;
        }
        let conn = open_cache_db().ok()?;
        Some(Self {
            conn,
            max_cache_mb: cfg.max_cache_mb,
            ttl_ms: (cfg.cache_ttl_hours as i64).saturating_mul(3_600_000),
            now: now_ms(),
            pending_writes: Vec::new(),
            hit_keys: Vec::new(),
            total_hits: 0,
            total_misses: 0,
            saved_ms: 0.0,
            saved_bytes: 0,
        })
    }

    pub fn get(&mut self, namespace: &str, key: &str, expected_etag: &str) -> Option<Value> {
        let full_key = format!("{namespace}:{key}");
        let row: Option<(String, String, i64, f64, i64)> = self
            .conn
            .query_row(
                "SELECT etag, payload, byte_size, compute_ms, expires_at FROM cache_entries WHERE cache_key = ?1",
                params![full_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .ok()?;

        let Some((etag, payload, byte_size, compute_ms, expires_at)) = row else {
            self.total_misses += 1;
            return None;
        };

        if (expires_at > 0 && expires_at < self.now)
            || (!expected_etag.is_empty() && etag != expected_etag)
        {
            self.total_misses += 1;
            return None;
        }

        let parsed: Value = serde_json::from_str(&payload).ok()?;
        self.total_hits += 1;
        self.saved_ms += compute_ms.max(1.0);
        self.saved_bytes += byte_size;
        self.hit_keys.push(full_key);
        Some(parsed)
    }

    pub fn set(&mut self, namespace: &str, key: &str, value: &Value, etag: &str, compute_ms: f64) {
        let Ok(payload) = serde_json::to_string(value) else { return };
        let full_key = format!("{namespace}:{key}");
        let byte_size = payload.len() as i64;
        self.pending_writes.push((
            full_key,
            namespace.to_string(),
            etag.to_string(),
            payload,
            byte_size,
            compute_ms,
        ));
    }

    pub fn flush(mut self) {
        if self.pending_writes.is_empty()
            && self.hit_keys.is_empty()
            && self.total_hits == 0
            && self.total_misses == 0
        {
            return;
        }
        let has_writes = !self.pending_writes.is_empty();
        let expires_at = if self.ttl_ms > 0 {
            self.now + self.ttl_ms
        } else {
            0
        };
        if let Ok(tx) = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        {
            if has_writes {
                if let Ok(mut stmt) = tx.prepare(
                    "INSERT INTO cache_entries(cache_key,namespace,etag,payload,byte_size,compute_ms,hit_count,created_at,last_hit_at,expires_at)
                     VALUES (?1,?2,?3,?4,?5,?6,0,?7,?7,?8)
                     ON CONFLICT(cache_key) DO UPDATE SET etag=excluded.etag, payload=excluded.payload, byte_size=excluded.byte_size, compute_ms=excluded.compute_ms, last_hit_at=excluded.last_hit_at, expires_at=excluded.expires_at",
                ) {
                    for (fk, ns, etag, payload, byte_size, compute_ms) in &self.pending_writes {
                        let _ = stmt.execute(params![
                            fk, ns, etag, payload, byte_size, compute_ms, self.now, expires_at
                        ]);
                    }
                }
            }
            if !self.hit_keys.is_empty() {
                if let Ok(mut stmt) = tx.prepare(
                    "UPDATE cache_entries SET hit_count = hit_count + 1, last_hit_at = ?1 WHERE cache_key = ?2",
                ) {
                    for fk in &self.hit_keys {
                        let _ = stmt.execute(params![self.now, fk]);
                    }
                }
            }
            if self.total_hits > 0 || self.total_misses > 0 {
                let _ = tx.execute(
                    "UPDATE cache_metrics SET total_hits = total_hits + ?1, total_misses = total_misses + ?2, saved_ms = saved_ms + ?3, saved_bytes = saved_bytes + ?4 WHERE id = 1",
                    params![self.total_hits, self.total_misses, self.saved_ms, self.saved_bytes],
                );
            }
            let _ = tx.commit();
        }
        if has_writes {
            enforce_cache_budget(&mut self.conn, self.max_cache_mb);
        }
    }
}

pub fn clear_local_cache(mode: &str) -> Value {
    let Ok(mut conn) = open_cache_db() else {
        return json!({ "mode": mode, "removed": 0 });
    };
    let now = now_ms();
    let removed = match mode {
        "expired" => {
            let n = conn
                .execute(
                    "DELETE FROM cache_entries WHERE (expires_at > 0 AND expires_at < ?1)
                     OR namespace IN ('snapshot_prefix', 'snapshot', 'digest_prefix', 'digest')",
                    params![now],
                )
                .unwrap_or(0);
            let cfg = load_monitor_config();
            enforce_cache_budget(&mut conn, cfg.max_cache_mb);
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            let freelist: i64 = conn
                .query_row("PRAGMA freelist_count", [], |r| r.get(0))
                .unwrap_or(0);
            if n >= 50 || freelist >= 256 {
                let _ = conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);");
            }
            n
        }
        "reset_all" => {
            let n = conn.execute("DELETE FROM cache_entries", []).unwrap_or(0);
            let _ = conn.execute(
                "UPDATE cache_metrics SET total_hits = 0, total_misses = 0, saved_ms = 0, saved_bytes = 0 WHERE id = 1",
                [],
            );
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;");
            bump_cache_epoch();
            n
        }
        _ => {
            let n = conn.execute("DELETE FROM cache_entries", []).unwrap_or(0);
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            bump_cache_epoch();
            n
        }
    };
    let legacy_cleaned = if matches!(mode, "expired" | "reset_all") {
        cleanup_legacy_state_files()
    } else {
        0
    };
    json!({ "mode": mode, "removed": removed, "legacyFilesCleaned": legacy_cleaned })
}

pub fn get_local_cache_stats() -> Value {
    let cfg = load_monitor_config();
    get_local_cache_stats_with_cfg(&cfg)
}

pub fn get_local_cache_stats_with_cfg(cfg: &MonitorConfig) -> Value {
    let db_path = get_store_dir().join("local_cache.db");
    let wal_path = get_store_dir().join("local_cache.db-wal");
    let disk_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0)
        + fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

    let Ok(conn) = open_cache_db_ro() else {
        return json!({
            "enabled": cfg.cache_enabled, "maxCacheMB": cfg.max_cache_mb,
            "totalEntries": 0, "payloadBytes": 0, "diskBytes": disk_bytes,
            "totalHits": 0, "totalMisses": 0, "hitRatePct": 0.0,
            "savedMs": 0.0, "savedBytes": 0, "namespaces": []
        });
    };

    let (total_entries, payload_bytes): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(byte_size), 0) FROM cache_entries",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));

    let (total_hits, total_misses, saved_ms, saved_bytes): (i64, i64, f64, i64) = conn
        .query_row(
            "SELECT total_hits, total_misses, saved_ms, saved_bytes FROM cache_metrics WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap_or((0, 0, 0.0, 0));

    let denom = total_hits + total_misses;
    let hit_rate_pct = if denom > 0 {
        (total_hits as f64) * 100.0 / (denom as f64)
    } else {
        0.0
    };

    let mut namespaces = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT namespace, COUNT(*), COALESCE(SUM(byte_size),0), COALESCE(SUM(hit_count),0)
         FROM cache_entries GROUP BY namespace ORDER BY SUM(byte_size) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(json!({
                "namespace": r.get::<_, String>(0)?,
                "entries": r.get::<_, i64>(1)?,
                "bytes": r.get::<_, i64>(2)?,
                "hits": r.get::<_, i64>(3)?,
            }))
        }) {
            for r in rows.flatten() {
                namespaces.push(r);
            }
        }
    }

    json!({
        "enabled": cfg.cache_enabled,
        "maxCacheMB": cfg.max_cache_mb,
        "totalEntries": total_entries,
        "payloadBytes": payload_bytes,
        "diskBytes": disk_bytes,
        "totalHits": total_hits,
        "totalMisses": total_misses,
        "hitRatePct": hit_rate_pct,
        "savedMs": saved_ms,
        "savedBytes": saved_bytes,
        "namespaces": namespaces
    })
}

pub fn stat_size_mtime(p: &Path) -> Option<(u64, u128)> {
    let md = fs::metadata(p).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some((md.len(), mtime))
}

// ---------------------------------------------------------------------------
// 4. Gemini Token Savings Ledger (`token_savings` in `local_cache.db`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn record_token_saving(
    conv_id: &str,
    step_idx: i64,
    tool_name: &str,
    strategy: &str,
    original_tokens: i64,
    saved_tokens: i64,
    detail: &str,
    raw_path: &str,
) {
    if saved_tokens <= 0 {
        return;
    }
    let Ok(mut conn) = open_cache_db() else { return };
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return;
    };
    let _ = tx.execute(
        "INSERT INTO token_savings(conv_id, step_idx, tool_name, strategy, original_tokens, saved_tokens, detail, raw_path, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            conv_id,
            step_idx,
            tool_name,
            strategy,
            original_tokens.max(saved_tokens),
            saved_tokens,
            detail,
            raw_path,
            now_ms()
        ],
    );
    // Periodically trim ledger to latest 2000 rows without per-row full-table NOT IN
    if SAVINGS_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed).is_multiple_of(50) {
        let _ = tx.execute(
            "DELETE FROM token_savings WHERE id <= (SELECT id FROM token_savings ORDER BY id DESC LIMIT 1 OFFSET 2000)",
            [],
        );
    }
    let _ = tx.commit();
}

pub fn reset_token_savings() -> Value {
    let Ok(conn) = open_cache_db() else {
        return json!({ "ok": false, "removed": 0 });
    };
    let removed = conn.execute("DELETE FROM token_savings", []).unwrap_or(0);
    json!({ "ok": true, "removed": removed })
}

pub fn get_token_savings_stats(conv_id: &str) -> Value {
    let cfg = load_monitor_config();
    get_token_savings_stats_with_cfg(&cfg, conv_id)
}

pub fn get_token_savings_stats_with_cfg(cfg: &MonitorConfig, conv_id: &str) -> Value {
    let Ok(conn) = open_cache_db_ro() else {
        return json!({
            "enabled": cfg.token_saver_enabled,
            "profile": cfg.token_saver_profile,
            "totalEvents": 0,
            "totalOriginalTokens": 0,
            "totalDirectSavedTokens": 0,
            "todaySavedTokens": 0,
            "sessionSavedTokens": 0,
            "estCompoundedSavedTokens": 0,
            "avgReductionPct": 0.0,
            "estSavedUsd": 0.0,
            "byStrategy": [],
            "recent": []
        });
    };

    let (total_events, total_orig, total_saved): (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(original_tokens),0), COALESCE(SUM(saved_tokens),0) FROM token_savings",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap_or((0, 0, 0));

    let day_start = now_ms() - 86_400_000;
    let today_saved: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(saved_tokens),0) FROM token_savings WHERE created_at >= ?1",
            params![day_start],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let session_saved: i64 = if conv_id.is_empty() {
        0
    } else {
        conn.query_row(
            "SELECT COALESCE(SUM(saved_tokens),0) FROM token_savings WHERE conv_id = ?1",
            params![conv_id],
            |r| r.get(0),
        )
        .unwrap_or(0)
    };

    let avg_reduction_pct = if total_orig > 0 {
        (total_saved as f64) * 100.0 / (total_orig as f64)
    } else {
        0.0
    };

    // Conservative compounding estimate: a saved tool payload avoids ~4 subsequent context replays on average
    // Pricing reference: Gemini Pro blended input+cache average ~$1.25 / 1M direct + ~$0.31 / 1M cached replays
    let est_compounded = total_saved.saturating_mul(4);
    let est_saved_usd = (total_saved as f64 / 1_000_000.0) * 1.25
        + ((total_saved.saturating_mul(3)) as f64 / 1_000_000.0) * 0.31;

    let mut by_strategy = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT strategy, COUNT(*), COALESCE(SUM(original_tokens),0), COALESCE(SUM(saved_tokens),0)
         FROM token_savings GROUP BY strategy ORDER BY SUM(saved_tokens) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            let orig: i64 = r.get(2)?;
            let saved: i64 = r.get(3)?;
            let pct = if orig > 0 {
                (saved as f64) * 100.0 / (orig as f64)
            } else {
                0.0
            };
            Ok(json!({
                "strategy": r.get::<_, String>(0)?,
                "count": r.get::<_, i64>(1)?,
                "originalTokens": orig,
                "savedTokens": saved,
                "reductionPct": (pct * 10.0).round() / 10.0,
            }))
        }) {
            for r in rows.flatten() {
                by_strategy.push(r);
            }
        }
    }

    let mut recent = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, conv_id, step_idx, tool_name, strategy, original_tokens, saved_tokens, detail, raw_path, created_at
         FROM token_savings ORDER BY id DESC LIMIT 18",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "convId": r.get::<_, String>(1)?,
                "stepIdx": r.get::<_, i64>(2)?,
                "toolName": r.get::<_, String>(3)?,
                "strategy": r.get::<_, String>(4)?,
                "originalTokens": r.get::<_, i64>(5)?,
                "savedTokens": r.get::<_, i64>(6)?,
                "detail": r.get::<_, String>(7)?,
                "rawPath": r.get::<_, String>(8)?,
                "createdAt": r.get::<_, i64>(9)?,
            }))
        }) {
            for r in rows.flatten() {
                recent.push(r);
            }
        }
    }

    json!({
        "enabled": cfg.token_saver_enabled,
        "profile": cfg.token_saver_profile,
        "totalEvents": total_events,
        "totalOriginalTokens": total_orig,
        "totalDirectSavedTokens": total_saved,
        "todaySavedTokens": today_saved,
        "sessionSavedTokens": session_saved,
        "estCompoundedSavedTokens": est_compounded,
        "avgReductionPct": (avg_reduction_pct * 10.0).round() / 10.0,
        "estSavedUsd": (est_saved_usd * 1000.0).round() / 1000.0,
        "byStrategy": by_strategy,
        "recent": recent
    })
}
