use crate::collector::locate_conversation_files;
use crate::compactor::{
    archive_session_memory, execute_compacted_rollover, extract_structured_digest,
    format_conversation_link, list_running_child_subagents, load_hook_state, save_hook_state,
    RolloverOptions,
};
use crate::proto::parse_gen_usage_fast;
use crate::storage::{
    get_store_dir, load_monitor_config, normalize_workspace_key, recall_memories_for_prompt,
    stat_size_mtime, MonitorConfig,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::env;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

fn peek_tail_metrics_sqlite(db_path: &Path) -> Option<(u64, u64)> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(120));

    let mut used_tokens = 0u64;
    if let Ok(mut stmt) = conn.prepare("SELECT data FROM gen_metadata ORDER BY idx DESC LIMIT 3") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if let Ok(blob) = row.get::<_, Vec<u8>>(0) {
                    let tok = parse_gen_usage_fast(&blob);
                    if tok > 0 {
                        used_tokens = tok;
                        break;
                    }
                }
            }
        }
    }
    let compaction_count: u64 = conn
        .query_row("SELECT COUNT(*) FROM steps WHERE step_type = 23", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    Some((used_tokens, compaction_count))
}

fn handle_session_start(payload: &Value, cfg: &MonitorConfig) -> Value {
    if !cfg.auto_memory_inject || !get_store_dir().join("memory.db").is_file() {
        return json!({});
    }
    let ws_raw = payload
        .get("workspacePaths")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .or_else(|| payload.get("cwd").and_then(|v| v.as_str()))
        .unwrap_or("");
    let ws_key = normalize_workspace_key(ws_raw);
    let user_input = payload.get("lastUserInput").and_then(|v| v.as_str()).unwrap_or("");
    let conv_id = payload.get("conversationId").and_then(|v| v.as_str()).unwrap_or("");

    let (items, total_tok) = recall_memories_for_prompt(&ws_key, user_input, cfg.max_inject_tokens, conv_id);
    if items.is_empty() {
        return json!({});
    }
    let lines: Vec<String> = items
        .iter()
        .map(|m| {
            let pin = if m.pinned != 0 { "[★] " } else { "" };
            let snip: String = m
                .content
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(240)
                .collect();
            format!("- {pin}**{}** ({}): {snip}", m.title, m.kind)
        })
        .collect();
    let msg = format!(
        "[context-monitor 记忆召回 | {ws_key} | {}条/~{total_tok}tok]\n{}",
        items.len(),
        lines.join("\n")
    );
    json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] })
}

fn handle_pre_invocation(payload: &Value, cfg: &MonitorConfig) -> Value {
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| env::var("ANTIGRAVITY_CONVERSATION_ID").ok())
        .unwrap_or_default();
    let steps = payload
        .get("initialNumSteps")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    if conv_id.is_empty() || steps < 5 || !cfg.auto_compact_enabled {
        return json!({});
    }
    let Some(files) = locate_conversation_files(&conv_id) else {
        return json!({});
    };

    let db_stat = stat_size_mtime(&files.db_path);
    let wal_stat = db_stat.and_then(|_| stat_size_mtime(&files.wal_path));
    let tr_bytes = stat_size_mtime(&files.transcript_path).map(|x| x.0).unwrap_or(0);
    let full_tr_bytes = stat_size_mtime(&files.full_transcript_path).map(|x| x.0).unwrap_or(0);
    let db_size = db_stat.map(|x| x.0).unwrap_or(0);
    let wal_size = wal_stat.map(|x| x.0).unwrap_or(0);
    let raw_sig = format!(
        "{}:{}:{}",
        db_stat.map(|(s, m)| format!("{s}:{m}")).unwrap_or_else(|| "0".to_string()),
        wal_stat.map(|(s, m)| format!("{s}:{m}")).unwrap_or_else(|| "0".to_string()),
        tr_bytes
    );

    let mut state = load_hook_state(&conv_id);
    if db_size + wal_size == 0
        && state.peak_tokens < cfg.warn_tokens
        && steps.saturating_sub(state.compacted_at_step) < cfg.warn_steps
        && tr_bytes.saturating_sub(state.compacted_at_bytes) < cfg.warn_bytes
        && full_tr_bytes.saturating_sub(state.compacted_at_full_bytes) < cfg.warn_full_bytes
    {
        return json!({});
    }

    let mut used_tokens = 0u64;
    let mut comp_count = state.compaction_count_seen;
    if raw_sig == state.last_db_sig && state.last_known_tokens > 0 {
        used_tokens = state.last_known_tokens;
    } else if db_size > 0 {
        if let Some((tok, cc)) = peek_tail_metrics_sqlite(&files.db_path) {
            used_tokens = tok;
            comp_count = cc;
            state.last_db_sig = raw_sig;
        }
    }

    let mut mutated = false;
    let explicit_comp = comp_count > state.compaction_count_seen;
    let drop_comp = used_tokens > 0
        && state.peak_tokens >= cfg.warn_tokens
        && used_tokens < ((cfg.warn_tokens.max(state.peak_tokens) as f64) * 0.65) as u64;

    if explicit_comp || drop_comp {
        state.compacted_at_step = steps;
        state.compacted_at_bytes = tr_bytes;
        state.compacted_at_full_bytes = full_tr_bytes;
        state.compaction_count_seen = comp_count;
        state.warned_at_step = -1;
        state.split_prompted_at_step = -1;
        state.peak_tokens = used_tokens;
        mutated = true;
    } else if used_tokens > state.peak_tokens {
        let prev = state.peak_tokens;
        state.peak_tokens = used_tokens;
        if used_tokens - prev >= 24_000 || used_tokens >= ((cfg.warn_tokens as f64) * 0.85) as u64 {
            mutated = true;
        }
    }
    if used_tokens > 0 && state.last_known_tokens != used_tokens {
        let prev = state.last_known_tokens;
        state.last_known_tokens = used_tokens;
        if used_tokens.abs_diff(prev) >= 24_000 {
            mutated = true;
        }
    }

    let eff_steps = steps.saturating_sub(state.compacted_at_step);
    let eff_bytes = tr_bytes.saturating_sub(state.compacted_at_bytes);
    let eff_full = full_tr_bytes.saturating_sub(state.compacted_at_full_bytes);
    let step_split_ok = used_tokens == 0 || used_tokens >= cfg.min_tokens_for_step_split;
    let step_warn_ok = used_tokens == 0 || used_tokens >= (cfg.min_tokens_for_step_split * 3 / 4);

    let mut split_reasons = Vec::new();
    if cfg.split_tokens > 0 && used_tokens >= cfg.split_tokens {
        split_reasons.push(format!("上下文 ~{used_tokens} >= {} tok", cfg.split_tokens));
    }
    if cfg.split_full_bytes > 0 && eff_full >= cfg.split_full_bytes {
        split_reasons.push(format!("完整轨迹 {:.2} MB", eff_full as f64 / 1_048_576.0));
    }
    if cfg.split_bytes > 0 && eff_bytes >= cfg.split_bytes {
        split_reasons.push(format!("日志 {:.2} MB", eff_bytes as f64 / 1_048_576.0));
    }
    if cfg.split_steps > 0 && eff_steps >= cfg.split_steps && step_split_ok {
        split_reasons.push(format!("有效步数 {eff_steps} >= {}", cfg.split_steps));
    }

    let mut warn_reasons = Vec::new();
    if split_reasons.is_empty() {
        if cfg.warn_tokens > 0 && used_tokens >= cfg.warn_tokens {
            warn_reasons.push(format!("上下文 ~{used_tokens} tok"));
        }
        if cfg.warn_full_bytes > 0 && eff_full >= cfg.warn_full_bytes {
            warn_reasons.push(format!("完整轨迹 {:.2} MB", eff_full as f64 / 1_048_576.0));
        }
        if cfg.warn_bytes > 0 && eff_bytes >= cfg.warn_bytes {
            warn_reasons.push(format!("日志 {:.2} MB", eff_bytes as f64 / 1_048_576.0));
        }
        if cfg.warn_steps > 0 && eff_steps >= cfg.warn_steps && step_warn_ok {
            warn_reasons.push(format!("有效步数 {eff_steps}"));
        }
    }

    let sub_hit_split = cfg.subagent_split_tokens > 0 && used_tokens >= cfg.subagent_split_tokens;
    let sub_hit_warn = !sub_hit_split && cfg.subagent_warn_tokens > 0 && used_tokens >= cfg.subagent_warn_tokens;

    if split_reasons.is_empty() && warn_reasons.is_empty() && !sub_hit_split && !sub_hit_warn {
        if mutated {
            save_hook_state(&conv_id, &state);
        }
        return json!({});
    }

    // Slow path (100% pure Rust)
    let Some(digest) = extract_structured_digest(&conv_id) else {
        if mutated {
            save_hook_state(&conv_id, &state);
        }
        return json!({});
    };

    let env_swarm_worker = env::var("ANTIGRAVITY_SWARM_ROLE")
        .map(|r| !r.is_empty() && r != "coordinator")
        .unwrap_or(false);
    let is_main = if env_swarm_worker || digest.is_subagent {
        state.is_main_session = Some(false);
        false
    } else {
        state.is_main_session.unwrap_or(true)
    };
    let size_mb = format!("{:.2}", tr_bytes.max(full_tr_bytes) as f64 / 1_048_576.0);
    let cooldown = cfg.cooldown_steps.max(1) as i64;

    if !is_main {
        if sub_hit_split {
            if state.split_prompted_at_step >= 0 && (steps as i64) - state.split_prompted_at_step < cooldown {
                if mutated {
                    save_hook_state(&conv_id, &state);
                }
                return json!({});
            }
            state.split_prompted_at_step = steps as i64;
            if state.warned_at_step < 0 {
                state.warned_at_step = steps as i64;
            }
            save_hook_state(&conv_id, &state);
            let msg = format!(
                "[Subagent Convergence] 子会话负载达高水位（~{} tok, 步数 {steps}, {size_mb} MB）。严禁新建顶层会话；请立即收敛探索并向父会话汇报结论。",
                digest.used_tokens
            );
            return json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] });
        }
        if sub_hit_warn && state.warned_at_step < 0 {
            state.warned_at_step = steps as i64;
            save_hook_state(&conv_id, &state);
            let msg = format!(
                "[Subagent Warning] 子会话负载偏高（~{} tok, {size_mb} MB），请定向读取并尽快收敛汇报。",
                digest.used_tokens
            );
            return json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] });
        }
        if mutated {
            save_hook_state(&conv_id, &state);
        }
        return json!({});
    }

    if !split_reasons.is_empty() {
        if state.split_prompted_at_step >= 0 && (steps as i64) - state.split_prompted_at_step < cooldown {
            if mutated {
                save_hook_state(&conv_id, &state);
            }
            return json!({});
        }
        if let Some(ref target_id) = state.split_to_conversation_id {
            if !target_id.is_empty() {
                state.split_prompted_at_step = steps as i64;
                save_hook_state(&conv_id, &state);
                let link = format_conversation_link(
                    state.split_to_title.as_deref().unwrap_or("延续会话"),
                    target_id,
                );
                let msg = format!("[context-monitor] 本会话已拆分交接至 {link}，请仅简短回复收尾问题，切勿重复拆分。");
                return json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] });
            }
        }
        let running = list_running_child_subagents(&conv_id);
        if !running.is_empty() && digest.used_tokens < cfg.split_tokens {
            if mutated {
                save_hook_state(&conv_id, &state);
            }
            return json!({});
        }

        let archived = archive_session_memory(&conv_id, "checkpoint", false);
        state.split_prompted_at_step = steps as i64;
        if state.warned_at_step < 0 {
            state.warned_at_step = steps as i64;
        }
        save_hook_state(&conv_id, &state);

        let reason_str = split_reasons.join("；");
        let exe_path = env::current_exe()
            .map(|p| p.display().to_string().replace('\\', "/"))
            .unwrap_or_else(|_| "context-monitor.exe".to_string());
        let user_banner = format!(
            "> 🔄 **会话已达自动压缩拆分水位**（{reason_str}｜轨迹 {size_mb} MB）：已备份本地记忆快照；可在 [上下文监控](sidecar://context-monitor/monitor/) 一键无损续接。"
        );
        let model_msg = format!(
            "[context-monitor 自动拆分交接] 主会话达阈值（{reason_str}，{size_mb} MB），记忆快照已归档({})。\n\
             若剩余工作较多，可写入交接文档 `{}` 并运行：`\"{exe_path}\" compact \"{conv_id}\" --handoff \"{}\"`。",
            archived.as_ref().map(|m| m.id.as_str()).unwrap_or("ok"),
            digest.default_handoff_path,
            digest.default_handoff_path
        );
        return json!({
            "injectSteps": [{
                "systemMessage": { "systemMessage": model_msg, "metadata": { "user_markdown": user_banner } }
            }]
        });
    }

    if !warn_reasons.is_empty() && state.warned_at_step < 0 {
        state.warned_at_step = steps as i64;
        save_hook_state(&conv_id, &state);
        let reason_str = warn_reasons.join("，");
        let user_banner = format!(
            "> ⚠️ **会话负载预警**（{reason_str}｜轨迹 {size_mb} MB）：达 `{}K` tok 将触发自动压缩交接，也可随时执行 `/compact` 或打开 [上下文监控](sidecar://context-monitor/monitor/)。",
            cfg.split_tokens / 1000
        );
        let model_msg = format!(
            "[Session Size Warning] 会话负载偏高（{reason_str}，{size_mb} MB）。请精简读取范围并收束步骤；阶段切换时可提醒用户 `/compact`。"
        );
        return json!({
            "injectSteps": [{
                "systemMessage": { "systemMessage": model_msg, "metadata": { "user_markdown": user_banner } }
            }]
        });
    }

    if mutated {
        save_hook_state(&conv_id, &state);
    }
    json!({})
}

fn handle_stop(payload: &Value, cfg: &MonitorConfig) -> Value {
    if let Some(r) = payload.get("terminationReason").and_then(|v| v.as_str()) {
        if !r.is_empty() && r != "NO_TOOL_CALL" {
            return json!({});
        }
    }
    if payload.get("continuationActive").and_then(|v| v.as_bool()).unwrap_or(false) {
        return json!({});
    }
    let need_rollover = cfg.auto_compact_enabled
        && cfg.auto_compact_mode == "auto_rollover"
        && payload.get("fullyIdle").and_then(|v| v.as_bool()) != Some(false);
    if !cfg.auto_memory_extract && !need_rollover {
        return json!({});
    }
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| env::var("ANTIGRAVITY_CONVERSATION_ID").ok())
        .unwrap_or_default();
    if conv_id.is_empty() {
        return json!({});
    }
    let Some(files) = locate_conversation_files(&conv_id) else {
        return json!({});
    };
    let db_stat = stat_size_mtime(&files.db_path);
    let wal_stat = db_stat.and_then(|_| stat_size_mtime(&files.wal_path));
    let tr_bytes = stat_size_mtime(&files.transcript_path).map(|x| x.0).unwrap_or(0);
    let raw_sig = format!(
        "{}:{}:{}",
        db_stat.map(|(s, m)| format!("{s}:{m}")).unwrap_or_else(|| "0".to_string()),
        wal_stat.map(|(s, m)| format!("{s}:{m}")).unwrap_or_else(|| "0".to_string()),
        tr_bytes
    );

    let mut state = load_hook_state(&conv_id);
    if !need_rollover && state.last_db_sig == raw_sig && state.last_stop_step >= 0 {
        return json!({});
    }

    if let Some(digest) = extract_structured_digest(&conv_id) {
        if !digest.is_subagent {
            if cfg.auto_memory_extract && !digest.edited_files.is_empty() {
                let _ = archive_session_memory(&conv_id, "milestone", false);
            }
            state.last_db_sig = raw_sig;
            state.last_stop_step = digest.total_steps;
            save_hook_state(&conv_id, &state);

            if need_rollover
                && digest.used_tokens >= cfg.split_tokens
                && state.split_to_conversation_id.as_deref().unwrap_or("").is_empty()
            {
                let _ = execute_compacted_rollover(
                    &conv_id,
                    RolloverOptions {
                        auto_start: true,
                        mode: "auto_rollover".to_string(),
                        ..Default::default()
                    },
                );
            }
        }
    }
    json!({})
}

pub fn run_hook(event_arg: &str) {
    let mut raw = String::new();
    if io::stdin().read_to_string(&mut raw).is_err() {
        print!("{{}}");
        return;
    }
    let cleaned = raw.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        print!("{{}}");
        return;
    }
    let Ok(payload) = serde_json::from_str::<Value>(cleaned) else {
        print!("{{}}");
        return;
    };
    let cfg = load_monitor_config();
    let event = payload
        .get("hookEventName")
        .and_then(|v| v.as_str())
        .unwrap_or(event_arg);

    let out = match event {
        "PreInvocation" => handle_pre_invocation(&payload, &cfg),
        "SessionStart" => handle_session_start(&payload, &cfg),
        "Stop" => handle_stop(&payload, &cfg),
        _ => json!({}),
    };
    print!("{out}");
}
