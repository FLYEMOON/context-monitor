use crate::collector::locate_conversation_files;
use crate::compactor::{
    archive_session_memory_from_digest, cache_ls_endpoint_from_env, execute_compacted_rollover,
    extract_structured_digest, format_conversation_link, list_running_child_subagents,
    load_hook_state, save_hook_state, RolloverOptions,
};
use crate::proto::parse_gen_usage_fast;
use crate::storage::{
    find_existing_compaction_target, get_store_dir, load_monitor_config,
    maybe_cleanup_stale_artifacts, normalize_workspace_key, recall_memories_for_prompt_gated,
    record_token_saving, stat_size_mtime, MonitorConfig,
};
use crate::token_saver::{
    build_capped_read_with_outline, build_efficiency_prompt, check_or_record_read_dedup,
    check_unbounded_read_cap, compress_tool_output, invalidate_read_tracker_path,
    record_pending_read_cap, take_pending_read_cap,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::env;
use std::fs::File;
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

pub fn handle_session_start(payload: &Value, cfg: &MonitorConfig) -> Value {
    maybe_cleanup_stale_artifacts();
    let mut parts: Vec<String> = Vec::new();
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Guard against duplicate SessionStart injection on session resume/reconnect (preserves KV-Cache)
    if !conv_id.is_empty() {
        let state = load_hook_state(conv_id);
        if state.session_start_injected {
            return json!({});
        }
    }

    if cfg.auto_memory_inject && get_store_dir().join("memory.db").is_file() {
        let ws_raw = payload
            .get("workspacePaths")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .or_else(|| payload.get("cwd").and_then(|v| v.as_str()))
            .unwrap_or("");
        let ws_key = normalize_workspace_key(ws_raw);
        let user_input = payload
            .get("lastUserInput")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let strict = cfg.token_saver_enabled && cfg.strict_memory_gate;
        let (items, total_tok, gated_tok) = recall_memories_for_prompt_gated(
            &ws_key,
            user_input,
            cfg.max_inject_tokens,
            conv_id,
            strict,
        );
        if strict && gated_tok >= 180 {
            record_token_saving(
                conv_id,
                0,
                "SessionStart",
                "memory_gate",
                total_tok + gated_tok,
                gated_tok,
                &format!("过滤无关/未置顶历史快照 (工作区 {ws_key})"),
                "",
            );
        }
        if !items.is_empty() {
            let snip_len = if strict { 140 } else { 240 };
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
                        .take(snip_len)
                        .collect();
                    format!("- {pin}**{}** ({}): {snip}", m.title, m.kind)
                })
                .collect();
            parts.push(format!(
                "[context-monitor 记忆召回 | {ws_key} | {}条]\n{}",
                items.len(),
                lines.join("\n")
            ));
        }
    }

    if cfg.token_saver_enabled
        && cfg.token_saver_profile != "off"
        && cfg.inject_efficiency_prompt
    {
        let guide = build_efficiency_prompt(&cfg.token_saver_profile);
        if !guide.is_empty() {
            parts.push(guide.to_string());
        }
    }

    if parts.is_empty() {
        return json!({});
    }
    if !conv_id.is_empty() {
        let mut state = load_hook_state(conv_id);
        state.session_start_injected = true;
        save_hook_state(conv_id, &state);
    }
    let msg = parts.join("\n\n");
    json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] })
}

fn extract_path_field(args: &Value) -> &str {
    args.get("Path")
        .or_else(|| args.get("path"))
        .or_else(|| args.get("AbsolutePath"))
        .or_else(|| args.get("TargetFile"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

pub fn handle_pre_tool_use(payload: &Value, cfg: &MonitorConfig) -> Value {
    if !cfg.token_saver_enabled || cfg.token_saver_profile == "off" {
        return json!({});
    }
    let Some(tool_call) = payload.get("toolCall") else {
        return json!({});
    };
    let tool_name = tool_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let args = tool_call.get("args").unwrap_or(&Value::Null);
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| env::var("ANTIGRAVITY_CONVERSATION_ID").ok())
        .unwrap_or_default();
    let step_idx = payload.get("stepIdx").and_then(|v| v.as_i64()).unwrap_or(-1);

    match tool_name {
        "read_file" => {
            if let Some((cap_lines, saved_tok, total_lines)) = check_unbounded_read_cap(args, cfg) {
                let path = extract_path_field(args);
                let comp_epoch = load_hook_state(&conv_id).compaction_count_seen;
                record_pending_read_cap(&conv_id, comp_epoch, step_idx, path, cap_lines, saved_tok, total_lines);
                return json!({
                    "decision": "allow",
                    "overwrite": {
                        "StartLine": 1,
                        "EndLine": cap_lines
                    }
                });
            }
            json!({})
        }
        _ => json!({}),
    }
}

pub fn handle_post_tool_use(payload: &Value, cfg: &MonitorConfig) -> Value {
    if !cfg.token_saver_enabled || cfg.token_saver_profile == "off" {
        return json!({});
    }
    let Some(tool_call) = payload.get("toolCall") else {
        return json!({});
    };
    let tool_name = tool_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let args = tool_call.get("args").unwrap_or(&Value::Null);
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| env::var("ANTIGRAVITY_CONVERSATION_ID").ok())
        .unwrap_or_default();
    let step_idx = payload.get("stepIdx").and_then(|v| v.as_i64()).unwrap_or(-1);
    let has_err = payload
        .get("error")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    let comp_epoch = load_hook_state(&conv_id).compaction_count_seen;

    match tool_name {
        "write_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            invalidate_read_tracker_path(&conv_id, comp_epoch, args);
            return json!({});
        }
        "read_file" => {
            if !has_err {
                let path = extract_path_field(args);
                // Check pending_read_cap FIRST so capped reads record exact [1, cap_lines] instead of L1-EOF
                let pending_cap = take_pending_read_cap(&conv_id, comp_epoch, step_idx, path);
                let override_end = pending_cap.as_ref().map(|m| m.cap_lines);
                if let Some((notice, orig_tok, saved_tok)) =
                    check_or_record_read_dedup(&conv_id, comp_epoch, step_idx, args, cfg, override_end)
                {
                    let fname = Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(path);
                    record_token_saving(
                        &conv_id,
                        step_idx,
                        "read_file",
                        "read_dedup",
                        orig_tok,
                        saved_tok,
                        &format!("跳过重复读取未修改文件 `{fname}`"),
                        path,
                    );
                    return json!({ "overwriteResult": notice });
                }
                if let Some(marker) = pending_cap {
                    let fname = Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(path);
                    if marker.saved_tokens > 0 {
                        record_token_saving(
                            &conv_id,
                            step_idx,
                            "read_file",
                            "read_cap",
                            marker.saved_tokens + ((marker.cap_lines as i64) * 14),
                            marker.saved_tokens,
                            &format!(
                                "无界大文件首屏限行 `{fname}` ({}行 → 前{}行)",
                                marker.total_lines, marker.cap_lines
                            ),
                            path,
                        );
                    }
                    if let Some(outlined) =
                        build_capped_read_with_outline(Path::new(path), 1, marker.cap_lines, cfg)
                    {
                        return json!({ "overwriteResult": outlined });
                    }
                }
            }
            return json!({});
        }
        _ => {}
    }

    // Native PostToolUse semantic compression (zero extra PowerShell process overhead!)
    if cfg.compress_command_output && step_idx >= 0 {
        let cmd_hint = args
            .get("CommandLine")
            .or_else(|| args.get("commandLine"))
            .or_else(|| args.get("query"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let artifact_dir = payload
            .get("artifactDirectoryPath")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !artifact_dir.is_empty() {
            let out_file = Path::new(artifact_dir)
                .join(".system_generated")
                .join("steps")
                .join(step_idx.to_string())
                .join("output.txt");
            if out_file.is_file() {
                // Cap raw output read at 16MB to prevent OOM
                if let Ok(f) = File::open(&out_file) {
                    let mut buf = Vec::new();
                    if f.take(16 * 1024 * 1024).read_to_end(&mut buf).is_ok() {
                        let raw_text = String::from_utf8_lossy(&buf);
                        if raw_text.contains("[context-monitor 节流压缩") {
                            return json!({});
                        }
                        let raw_path_str = out_file.display().to_string().replace('\\', "/");
                        let res = compress_tool_output(
                            tool_name,
                            cmd_hint,
                            &raw_text,
                            cfg.max_tool_output_chars as usize,
                            Some(&raw_path_str),
                        );
                        if res.applied && res.saved_tokens > 0 {
                            record_token_saving(
                                &conv_id,
                                step_idx,
                                tool_name,
                                "post_compress",
                                res.original_tokens,
                                res.saved_tokens,
                                &format!("PostToolUse 压缩 ({}) Step #{step_idx}", res.kind),
                                &raw_path_str,
                            );
                            return json!({ "overwriteResult": res.compressed });
                        }
                    }
                }
            }
        }
    }

    json!({})
}

fn eval_split_reasons(
    used_tokens: u64,
    eff_steps: u64,
    eff_bytes: u64,
    eff_full: u64,
    cfg: &MonitorConfig,
) -> Vec<String> {
    let step_split_ok = used_tokens == 0 || used_tokens >= cfg.min_tokens_for_step_split;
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
    split_reasons
}

pub fn handle_pre_invocation(payload: &Value, cfg: &MonitorConfig) -> Value {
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

    // 0. If this conversation was already split (check both kv_state and compaction_history),
    // notify user AT MOST ONCE with the jump link, then stay permanently silent (zero banner spam!).
    let existing_target = state
        .split_to_conversation_id
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| find_existing_compaction_target(&conv_id).map(|(id, _)| id));
    if let Some(target_id) = existing_target {
        if state.split_to_conversation_id.as_deref().unwrap_or("").is_empty() {
            state.split_to_conversation_id = Some(target_id.clone());
        }
        if !state.split_notified_user {
            state.split_notified_user = true;
            state.split_prompted_at_step = steps as i64;
            save_hook_state(&conv_id, &state);
            let title = state.split_to_title.as_deref().unwrap_or("延续会话");
            let link = format_conversation_link(title, &target_id);
            let user_banner = format!(
                "> ✅ **已完成自动无损压缩拆分并续接新会话**：{link}（原会话上下文与记忆快照已安全归档，建议直接在新会话继续）。"
            );
            let model_msg = format!(
                "[context-monitor] 本会话已无损拆分交接至 {link}，请简短告知用户前往新会话继续，切勿重复拆分。"
            );
            return json!({
                "injectSteps": [{
                    "systemMessage": { "systemMessage": model_msg, "metadata": { "user_markdown": user_banner } }
                }]
            });
        }
        return json!({});
    }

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
    let step_warn_ok = used_tokens == 0 || used_tokens >= (cfg.min_tokens_for_step_split * 3 / 4);

    let split_reasons = eval_split_reasons(used_tokens, eff_steps, eff_bytes, eff_full, cfg);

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

    let cooldown = cfg.cooldown_steps.max(1) as i64;

    // Fast-path cooldown short-circuit BEFORE running expensive extract_structured_digest!
    if let Some(known_main) = state.is_main_session {
        if known_main {
            let split_blocked = split_reasons.is_empty()
                || (state.split_prompted_at_step >= 0
                    && (steps as i64) - state.split_prompted_at_step < cooldown);
            let warn_blocked = warn_reasons.is_empty() || state.warned_at_step >= 0;
            if split_blocked && warn_blocked {
                if mutated {
                    save_hook_state(&conv_id, &state);
                }
                return json!({});
            }
        } else {
            let sub_split_blocked = !sub_hit_split
                || (state.split_prompted_at_step >= 0
                    && (steps as i64) - state.split_prompted_at_step < cooldown);
            let sub_warn_blocked = !sub_hit_warn || state.warned_at_step >= 0;
            if sub_split_blocked && sub_warn_blocked {
                if mutated {
                    save_hook_state(&conv_id, &state);
                }
                return json!({});
            }
        }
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
        mutated = true;
        false
    } else {
        if state.is_main_session.is_none() {
            state.is_main_session = Some(true);
            mutated = true;
        }
        state.is_main_session.unwrap_or(true)
    };
    let size_mb = format!("{:.2}", tr_bytes.max(full_tr_bytes) as f64 / 1_048_576.0);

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
        let running = list_running_child_subagents(&conv_id);
        if !running.is_empty() && cfg.block_on_running_subagents {
            if mutated {
                save_hook_state(&conv_id, &state);
            }
            return json!({});
        }

        let already_prompted_once = state.split_prompted_at_step >= 0;
        let should_exec_now = cfg.auto_compact_mode == "auto_rollover"
            || (cfg.auto_compact_mode == "agent_handoff" && already_prompted_once);

        // Auto-execute lossless rollover directly (eliminates endless repeated banners without splitting!)
        if should_exec_now {
            if let Ok(res) = execute_compacted_rollover(
                &conv_id,
                RolloverOptions {
                    auto_start: true,
                    mode: if cfg.auto_compact_mode == "auto_rollover" {
                        "auto_rollover".to_string()
                    } else {
                        "auto_fallback_rollover".to_string()
                    },
                    ..Default::default()
                },
            ) {
                let new_id = res.get("newConversationId").and_then(|v| v.as_str()).unwrap_or("");
                let new_title = res.get("newTitle").and_then(|v| v.as_str()).unwrap_or("延续会话");
                let ratio = res.get("compressionRatioPct").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if !new_id.is_empty() {
                    let mut fresh_state = load_hook_state(&conv_id);
                    fresh_state.split_prompted_at_step = steps as i64;
                    fresh_state.split_notified_user = true;
                    save_hook_state(&conv_id, &fresh_state);
                    let link = format_conversation_link(new_title, new_id);
                    let user_banner = format!(
                        "> ✅ **已自动完成无损压缩拆分（压缩率 {ratio:.1}%）**：延续会话 {link} 已自动创建并启动，请点击跳转继续。"
                    );
                    let model_msg = format!(
                        "[context-monitor 自动无损拆分已完成] 系统已将本会话无损压缩并自动创建延续会话 {link}。请立即向用户简短展示该跳转链接并收尾，切勿在本会话继续追加长任务。"
                    );
                    return json!({
                        "injectSteps": [{
                            "systemMessage": { "systemMessage": model_msg, "metadata": { "user_markdown": user_banner } }
                        }]
                    });
                }
            }
        }

        let archived = archive_session_memory_from_digest(&digest, "checkpoint", false);
        state.split_prompted_at_step = steps as i64;
        if state.warned_at_step < 0 {
            state.warned_at_step = steps as i64;
        }
        save_hook_state(&conv_id, &state);

        let reason_str = split_reasons.join("；");
        let exe_path = env::current_exe()
            .map(|p| p.display().to_string().replace('\\', "/"))
            .unwrap_or_else(|_| "context-monitor.exe".to_string());
        if cfg.auto_compact_mode == "checkpoint_and_prompt" {
            let user_banner = format!(
                "> 🔄 **会话已达压缩提醒水位**（{reason_str}｜轨迹 {size_mb} MB）：已备份本地记忆快照；可在 [上下文监控](sidecar://context-monitor/monitor/) 手动一键无损续接。"
            );
            let model_msg = format!(
                "[context-monitor 水位提醒] 主会话达阈值（{reason_str}，{size_mb} MB），记忆快照已归档({})。建议尽快收尾当前任务。",
                archived.as_ref().map(|m| m.id.as_str()).unwrap_or("ok")
            );
            return json!({
                "injectSteps": [{
                    "systemMessage": { "systemMessage": model_msg, "metadata": { "user_markdown": user_banner } }
                }]
            });
        }

        let user_banner = format!(
            "> 🔄 **会话已达自动压缩拆分水位**（{reason_str}｜轨迹 {size_mb} MB）：已备份记忆快照，智能体将在收尾当前原子步骤后自动无损交接（若未交接将在回合空闲时自动兜底续接，也可在 [上下文监控](sidecar://context-monitor/monitor/) 立即触发）。"
        );
        let model_msg = format!(
            "[context-monitor 强制无损拆分交接] 主会话已达拆分阈值（{reason_str}，{size_mb} MB），快照已归档({})。\n\
             除非只剩最后 1 步轻量回复，否则请立即收尾当前文件改动，将当前目标/进度/下一步写入 `{}`，并立刻执行：`& \"{exe_path}\" compact \"{conv_id}\" --handoff \"{}\"`，随后向用户展示返回的 `conversationLink` 并停止在本会话继续执行。",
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
        if cfg.auto_memory_extract {
            let _ = archive_session_memory_from_digest(&digest, "checkpoint", false);
        }
        state.warned_at_step = steps as i64;
        save_hook_state(&conv_id, &state);
        let reason_str = warn_reasons.join("，");
        let user_banner = format!(
            "> ⚠️ **会话负载预警**（{reason_str}｜轨迹 {size_mb} MB）：已自动沉淀阶段记忆；达 `{}K` tok 将自动执行无损压缩续接，也可随时执行 `/compact` 或打开 [上下文监控](sidecar://context-monitor/monitor/)。",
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
    let is_idle = payload.get("fullyIdle").and_then(|v| v.as_bool()) != Some(false);
    let can_auto_rollover = cfg.auto_compact_enabled
        && is_idle
        && matches!(cfg.auto_compact_mode.as_str(), "auto_rollover" | "agent_handoff");
    if !cfg.auto_memory_extract && !can_auto_rollover {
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
    let full_tr_bytes = stat_size_mtime(&files.full_transcript_path).map(|x| x.0).unwrap_or(0);
    let raw_sig = format!(
        "{}:{}:{}",
        db_stat.map(|(s, m)| format!("{s}:{m}")).unwrap_or_else(|| "0".to_string()),
        wal_stat.map(|(s, m)| format!("{s}:{m}")).unwrap_or_else(|| "0".to_string()),
        tr_bytes
    );

    let mut state = load_hook_state(&conv_id);
    let already_split = !state.split_to_conversation_id.as_deref().unwrap_or("").is_empty()
        || find_existing_compaction_target(&conv_id).is_some();
    let need_rollover = can_auto_rollover
        && !already_split
        && (cfg.auto_compact_mode == "auto_rollover" || state.split_prompted_at_step >= 0);

    if !need_rollover && state.last_db_sig == raw_sig && state.last_stop_step >= 0 {
        return json!({});
    }

    if let Some(digest) = extract_structured_digest(&conv_id) {
        if !digest.is_subagent {
            let should_extract = cfg.auto_memory_extract
                && (!digest.edited_files.is_empty()
                    || (!digest.user_goals.is_empty() && digest.turn_count >= 2));
            if should_extract {
                let _ = archive_session_memory_from_digest(&digest, "milestone", false);
            }
            state.last_db_sig = raw_sig;
            state.last_stop_step = digest.total_steps;
            save_hook_state(&conv_id, &state);

            if need_rollover {
                let eff_steps = (digest.total_steps.max(0) as u64).saturating_sub(state.compacted_at_step);
                let eff_bytes = tr_bytes.saturating_sub(state.compacted_at_bytes);
                let eff_full = full_tr_bytes.saturating_sub(state.compacted_at_full_bytes);
                let reasons = eval_split_reasons(digest.used_tokens, eff_steps, eff_bytes, eff_full, cfg);
                if !reasons.is_empty() {
                    let _ = execute_compacted_rollover(
                        &conv_id,
                        RolloverOptions {
                            auto_start: true,
                            mode: if cfg.auto_compact_mode == "auto_rollover" {
                                "auto_rollover".to_string()
                            } else {
                                "stop_fallback_rollover".to_string()
                            },
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }
    json!({})
}

pub fn run_hook(event_arg: &str) {
    cache_ls_endpoint_from_env();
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
        "PreToolUse" => handle_pre_tool_use(&payload, &cfg),
        "PostToolUse" => handle_post_tool_use(&payload, &cfg),
        "Stop" => handle_stop(&payload, &cfg),
        _ => json!({}),
    };
    print!("{out}");
}
