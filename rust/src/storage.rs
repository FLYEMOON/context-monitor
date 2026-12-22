use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static CACHE_EPOCH: AtomicU64 = AtomicU64::new(1);

#[allow(dead_code)]
pub fn get_cache_epoch() -> u64 {
    CACHE_EPOCH.load(Ordering::Relaxed)
}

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
    let _ = fs::create_dir_all(&dir);
    dir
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

    for chunk in msg.chunks_exact(64) {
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
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            auto_compact_enabled: true,
            warn_tokens: 150_000,
            split_tokens: 200_000,
            auto_compact_pct: 20,
            warn_steps: 200,
            split_steps: 300,
            min_tokens_for_step_split: 80_000,
            warn_bytes: 1_572_864,
            split_bytes: 2_621_440,
            warn_full_bytes: 3_145_728,
            split_full_bytes: 5_242_880,
            cooldown_steps: 30,
            subagent_warn_tokens: 180_000,
            subagent_split_tokens: 240_000,
            auto_compact_mode: "agent_handoff".to_string(),
            block_on_running_subagents: true,
            archive_old_on_rollover: false,
            fallback_model: "pro".to_string(),
            auto_memory_extract: true,
            auto_memory_inject: true,
            max_inject_tokens: 800,
            max_auto_snapshots_per_workspace: 30,
            max_auto_snapshots_total: 120,
            stale_snapshot_days: 30,
            cache_enabled: true,
            max_cache_mb: 64,
            cache_ttl_hours: 72,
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
    let mut next = load_monitor_config();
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

    let p = get_store_dir().join("settings.json");
    let tmp = get_store_dir().join(format!("settings.json.tmp.{}", std::process::id()));
    if let Ok(text) = serde_json::to_string_pretty(&next) {
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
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

pub fn open_memory_db() -> rusqlite::Result<Connection> {
    let p = get_store_dir().join("memory.db");
    let conn = Connection::open(p)?;
    let _ = conn.busy_timeout(Duration::from_millis(2000));
    let _ = conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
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
         );",
    );
    Ok(conn)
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

    tokens.truncate(160);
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

fn sync_memory_fts(conn: &Connection, m: &MemoryRecord) {
    let _ = conn.execute("DELETE FROM memories_fts WHERE id = ?1", params![m.id]);
    let combined = format!("{} {} {}", m.title, m.tags, m.content);
    let search_tokens = build_search_tokens(&combined);
    let _ = conn.execute(
        "INSERT INTO memories_fts(id, workspace_key, title, content, tags, search_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![m.id, m.workspace_key, m.title, m.content, m.tags, search_tokens],
    );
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

    let conn = open_memory_db().map_err(|e| format!("打开 memory.db 失败: {e}"))?;

    // Check existing by id or fingerprint or same source_conv_id + checkpoint/milestone
    let existing: Option<MemoryRecord> = if !input.id.trim().is_empty() {
        conn.query_row(
            "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
             FROM memories WHERE id = ?1",
            params![input.id.trim()],
            row_to_memory,
        )
        .optional()
        .unwrap_or(None)
    } else {
        let by_fp = conn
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
            conn.query_row(
                "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
                 FROM memories WHERE source_conv_id = ?1 AND kind = ?2 ORDER BY updated_at DESC LIMIT 1",
                params![input.source_conv_id, kind],
                row_to_memory,
            )
            .optional()
            .unwrap_or(None)
        } else {
            None
        }
    };

    let rec = if let Some(prev) = existing {
        let pinned_val = match input.pinned {
            Some(b) => if b { 1 } else { 0 },
            None => prev.pinned,
        };
        conn.execute(
            "UPDATE memories SET fingerprint=?1, workspace_key=?2, workspace_label=?3, kind=?4,
             title=?5, content=?6, tags=?7, pinned=?8, token_est=?9, updated_at=?10 WHERE id=?11",
            params![fp, ws_key, ws_label, kind, title, content, tags, pinned_val, token_est, now, prev.id],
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
            token_est,
            updated_at: now,
            ..prev
        }
    } else {
        let id = format!("mem_{:x}_{}", (now as u64) & 0xffff_ffff, &fp[..8]);
        let pinned_val = if input.pinned.unwrap_or(false) { 1 } else { 0 };
        conn.execute(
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

    sync_memory_fts(&conn, &rec);
    Ok(rec)
}

pub fn toggle_pin_memory(id: &str, pinned: Option<bool>) -> Option<MemoryRecord> {
    let conn = open_memory_db().ok()?;
    let mut rec = conn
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
    conn.execute(
        "UPDATE memories SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
        params![next_pin, now, id],
    )
    .ok()?;
    rec.pinned = next_pin;
    rec.updated_at = now;
    Some(rec)
}

pub fn delete_memory(id: &str) -> bool {
    let Ok(conn) = open_memory_db() else {
        return false;
    };
    let _ = conn.execute("DELETE FROM memories_fts WHERE id = ?1", params![id]);
    conn.execute("DELETE FROM memories WHERE id = ?1", params![id])
        .map(|n| n > 0)
        .unwrap_or(false)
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
    let cutoff = now_ms() - (stale_days as i64) * 86_400_000;

    let Ok(conn) = open_memory_db() else {
        return json!({ "removed": 0, "staleRemoved": 0, "capRemoved": 0 });
    };

    let mut stale_ids: Vec<String> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM memories WHERE pinned = 0 AND kind IN ('checkpoint','milestone') AND recall_count = 0 AND updated_at < ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![cutoff], |r| r.get::<_, String>(0)) {
            for id in rows.flatten() {
                stale_ids.push(id);
            }
        }
    }
    for id in &stale_ids {
        let _ = conn.execute("DELETE FROM memories_fts WHERE id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM memories WHERE id = ?1", params![id]);
    }

    let mut cap_ids: Vec<String> = Vec::new();
    let mut ws_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut total_auto = 0usize;
    if let Ok(mut stmt) = conn.prepare(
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
        let _ = conn.execute("DELETE FROM memories_fts WHERE id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM memories WHERE id = ?1", params![id]);
    }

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

pub fn search_memories(
    query: &str,
    workspace_key: &str,
    kind: &str,
    limit: usize,
    include_global: bool,
) -> Vec<MemoryRecord> {
    let Ok(conn) = open_memory_db() else {
        return Vec::new();
    };
    let lim = limit.clamp(1, 200) as i64;
    let ws = if workspace_key.trim().is_empty() {
        String::new()
    } else {
        normalize_workspace_key(workspace_key)
    };
    let k_filter = kind.trim();

    let fts_q = build_fts_query(query.trim());
    if !fts_q.is_empty() {
        let sql = "SELECT m.id,m.fingerprint,m.workspace_key,m.workspace_label,m.kind,m.title,m.content,m.tags,m.pinned,m.source_conv_id,m.token_est,m.recall_count,m.created_at,m.updated_at
                   FROM memories_fts f JOIN memories m ON m.id = f.id
                   WHERE memories_fts MATCH ?1
                   ORDER BY m.pinned DESC, bm25(memories_fts) ASC, m.updated_at DESC
                   LIMIT ?2";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map(params![fts_q, lim * 3], row_to_memory) {
                let mut res: Vec<MemoryRecord> = rows
                    .flatten()
                    .filter(|m| {
                        let ws_ok = ws.is_empty()
                            || m.workspace_key == ws
                            || (include_global && m.workspace_key == "global");
                        let kind_ok = k_filter.is_empty() || m.kind == k_filter;
                        ws_ok && kind_ok
                    })
                    .collect();
                res.truncate(limit);
                if !res.is_empty() {
                    return res;
                }
            }
        }
    }

    // Fallback: direct SQL filter ordered by pinned + updated_at
    let q_low = query.trim().to_ascii_lowercase();
    let sql = "SELECT id,fingerprint,workspace_key,workspace_label,kind,title,content,tags,pinned,source_conv_id,token_est,recall_count,created_at,updated_at
               FROM memories ORDER BY pinned DESC, updated_at DESC LIMIT 300";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], row_to_memory) else {
        return Vec::new();
    };
    let mut out: Vec<MemoryRecord> = rows
        .flatten()
        .filter(|m| {
            let ws_ok = ws.is_empty()
                || m.workspace_key == ws
                || (include_global && m.workspace_key == "global");
            let kind_ok = k_filter.is_empty() || m.kind == k_filter;
            let q_ok = q_low.is_empty()
                || m.title.to_ascii_lowercase().contains(&q_low)
                || m.content.to_ascii_lowercase().contains(&q_low)
                || m.tags.to_ascii_lowercase().contains(&q_low);
            ws_ok && kind_ok && q_ok
        })
        .collect();
    out.truncate(limit);
    out
}

pub fn recall_memories_for_prompt(
    workspace_key: &str,
    user_input: &str,
    max_tokens: u64,
    exclude_conv_id: &str,
) -> (Vec<MemoryRecord>, i64) {
    let ws = normalize_workspace_key(workspace_key);
    let mut candidates = search_memories(user_input, &ws, "", 20, true);
    if candidates.is_empty() && !user_input.trim().is_empty() {
        candidates = search_memories("", &ws, "", 12, true);
    }

    let mut picked = Vec::new();
    let mut total_tok = 0i64;
    let budget = max_tokens.max(120) as i64;
    for m in candidates {
        if !exclude_conv_id.is_empty() && m.source_conv_id == exclude_conv_id {
            continue;
        }
        let cost = m.token_est.max(24).min(240);
        if !picked.is_empty() && total_tok + cost > budget {
            continue;
        }
        total_tok += cost;
        picked.push(m);
        if picked.len() >= 8 || total_tok >= budget {
            break;
        }
    }

    if !picked.is_empty() {
        if let Ok(conn) = open_memory_db() {
            for m in &picked {
                let _ = conn.execute(
                    "UPDATE memories SET recall_count = recall_count + 1 WHERE id = ?1",
                    params![m.id],
                );
            }
        }
    }
    (picked, total_tok)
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

    let Ok(conn) = open_memory_db() else {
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
    let conn = Connection::open(p)?;
    let _ = conn.busy_timeout(Duration::from_millis(2000));
    let _ = conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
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
         VALUES (1, 0, 0, 0, 0);",
    );
    Ok(conn)
}

pub fn cache_get(namespace: &str, key: &str, expected_etag: &str, record_stats: bool) -> Option<Value> {
    let cfg = load_monitor_config();
    if !cfg.cache_enabled {
        return None;
    }
    let conn = open_cache_db().ok()?;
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

pub fn cache_set(namespace: &str, key: &str, value: &Value, etag: &str, compute_ms: f64) {
    let cfg = load_monitor_config();
    if !cfg.cache_enabled {
        return;
    }
    let Ok(conn) = open_cache_db() else { return };
    let Ok(payload) = serde_json::to_string(value) else { return };
    let full_key = format!("{namespace}:{key}");
    let now = now_ms();
    let ttl_ms = (cfg.cache_ttl_hours as i64) * 3_600_000;
    let expires_at = if ttl_ms > 0 { now + ttl_ms } else { 0 };
    let byte_size = payload.len() as i64;
    let _ = conn.execute(
        "INSERT INTO cache_entries(cache_key,namespace,etag,payload,byte_size,compute_ms,hit_count,created_at,last_hit_at,expires_at)
         VALUES (?1,?2,?3,?4,?5,?6,0,?7,?7,?8)
         ON CONFLICT(cache_key) DO UPDATE SET etag=excluded.etag, payload=excluded.payload, byte_size=excluded.byte_size, compute_ms=excluded.compute_ms, last_hit_at=excluded.last_hit_at, expires_at=excluded.expires_at",
        params![full_key, namespace, etag, payload, byte_size, compute_ms, now, expires_at],
    );
}

pub fn clear_local_cache(mode: &str) -> Value {
    let Ok(conn) = open_cache_db() else {
        return json!({ "mode": mode, "removed": 0 });
    };
    let now = now_ms();
    let removed = match mode {
        "expired" => conn
            .execute("DELETE FROM cache_entries WHERE expires_at > 0 AND expires_at < ?1", params![now])
            .unwrap_or(0),
        "reset_all" => {
            let n = conn.execute("DELETE FROM cache_entries", []).unwrap_or(0);
            let _ = conn.execute(
                "UPDATE cache_metrics SET total_hits = 0, total_misses = 0, saved_ms = 0, saved_bytes = 0 WHERE id = 1",
                [],
            );
            bump_cache_epoch();
            n
        }
        _ => {
            let n = conn.execute("DELETE FROM cache_entries", []).unwrap_or(0);
            bump_cache_epoch();
            n
        }
    };
    json!({ "mode": mode, "removed": removed })
}

pub fn get_local_cache_stats() -> Value {
    let cfg = load_monitor_config();
    let db_path = get_store_dir().join("local_cache.db");
    let wal_path = get_store_dir().join("local_cache.db-wal");
    let disk_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0)
        + fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

    let Ok(conn) = open_cache_db() else {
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
