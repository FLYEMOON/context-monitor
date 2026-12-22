mod collector;
mod compactor;
mod hooks;
mod proto;
mod server;
mod storage;
mod token_saver;

use collector::{collect_conversation_snapshot, list_local_conversations};
use compactor::{
    archive_session_memory, build_compacted_capsule, execute_compacted_rollover, RolloverOptions,
};
use serde_json::json;
use std::env;
use storage::{
    clear_local_cache, delete_memory, get_local_cache_stats, get_memory_summary_stats,
    get_token_savings_stats, load_monitor_config, prune_memories, reset_token_savings,
    save_monitor_config, search_memories, upsert_memory, UpsertMemoryInput,
};

fn get_flag(args: &[String], name: &str, fallback: &str) -> String {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .filter(|v| !v.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| fallback.to_string())
}

fn print_help() {
    println!(
        "Context, Memory & Auto-Split Hub (context-monitor v3.2.0)\n\n\
         用法:\n  \
           context-monitor --cli [conv_id] [--json]       查看当前会话监控摘要\n  \
           context-monitor --list                         列出最近本地会话\n  \
           context-monitor saver [status|balanced|aggressive|off]\n  \
           context-monitor savings [--conv <id>] [--reset]\n  \
           context-monitor outline <file> [--max <N>] [--json]\n  \
           context-monitor map [dir] [--query <kw>] [--max-files <N>] [--max-syms <N>] [--json]\n  \
           context-monitor compact [conv_id] [--handoff <path>] [--preview|--dry-run|--force]\n  \
           context-monitor memory [add|search|extract|prune|delete]\n  \
           context-monitor cache [stats|prune|clear [--reset]]\n  \
           context-monitor --serve [port]                 独立模式启动 Web 面板"
    );
}

fn fmt_k(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

fn run_cli(args: &[String]) {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "memory" => {
            let action = args.get(1).map(|s| s.as_str()).unwrap_or("list");
            match action {
                "add" | "save" => {
                    let cwd = env::current_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "global".to_string());
                    let pinned = if args.iter().any(|a| a == "--pin") {
                        Some(true)
                    } else if args.iter().any(|a| a == "--unpin") {
                        Some(false)
                    } else {
                        None
                    };
                    let res = upsert_memory(UpsertMemoryInput {
                        id: get_flag(args, "--id", ""),
                        workspace_key: get_flag(args, "--workspace", &cwd),
                        kind: get_flag(args, "--kind", "decision"),
                        title: get_flag(args, "--title", ""),
                        content: get_flag(args, "--content", ""),
                        tags: get_flag(args, "--tags", ""),
                        pinned,
                        source_conv_id: env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default(),
                    });
                    match res {
                        Ok(m) => println!("{}", serde_json::to_string_pretty(&json!({ "ok": true, "memory": m })).unwrap()),
                        Err(e) => {
                            eprintln!("{e}");
                            std::process::exit(1);
                        }
                    }
                }
                "extract" => {
                    let def = env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
                    let cid = get_flag(args, "--conv", &def);
                    let m = archive_session_memory(&cid, "checkpoint", args.iter().any(|a| a == "--pin"));
                    println!("{}", serde_json::to_string_pretty(&json!({ "ok": m.is_some(), "memory": m })).unwrap());
                }
                "prune" => {
                    let mut r = prune_memories(&json!({}));
                    r["ok"] = json!(true);
                    println!("{}", serde_json::to_string_pretty(&r).unwrap());
                }
                "delete" => {
                    let mut id = get_flag(args, "--id", "");
                    if id.is_empty() {
                        if let Some(arg) = args.get(2) {
                            if !arg.starts_with("--") {
                                id = arg.clone();
                            }
                        }
                    }
                    println!("{}", json!({ "ok": !id.is_empty() && delete_memory(&id), "id": id }));
                }
                _ => {
                    let query = if action == "search" {
                        let mut parts = Vec::new();
                        let mut skip_next = false;
                        for a in args.iter().skip(2) {
                            if skip_next {
                                skip_next = false;
                                continue;
                            }
                            if matches!(a.as_str(), "--workspace" | "--kind" | "--query") {
                                skip_next = true;
                                continue;
                            }
                            if a.starts_with("--") {
                                continue;
                            }
                            parts.push(a.clone());
                        }
                        parts.join(" ")
                    } else {
                        get_flag(args, "--query", "")
                    };
                    let ws = if args.iter().any(|a| a == "--all") {
                        String::new()
                    } else {
                        get_flag(args, "--workspace", "")
                    };
                    let kind = get_flag(args, "--kind", "");
                    let list = search_memories(&query, &ws, &kind, 25, true);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "stats": get_memory_summary_stats(&ws),
                            "memories": list
                        }))
                        .unwrap()
                    );
                }
            }
        }
        "savings" => {
            if args.iter().any(|a| a == "--reset") {
                println!("{}", serde_json::to_string_pretty(&reset_token_savings()).unwrap());
            } else {
                let def = env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
                let cid = get_flag(args, "--conv", &def);
                println!("{}", serde_json::to_string_pretty(&get_token_savings_stats(&cid)).unwrap());
            }
        }
        "saver" => {
            let action = args.get(1).map(|s| s.as_str()).unwrap_or("status");
            match action {
                "off" | "balanced" | "aggressive" => {
                    let cfg = save_monitor_config(&json!({ "tokenSaverProfile": action }));
                    println!("{}", serde_json::to_string_pretty(&json!({ "ok": true, "profile": cfg.token_saver_profile, "config": cfg })).unwrap());
                }
                _ => {
                    let cfg = load_monitor_config();
                    let def = env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
                    println!("{}", serde_json::to_string_pretty(&json!({
                        "enabled": cfg.token_saver_enabled,
                        "profile": cfg.token_saver_profile,
                        "config": cfg,
                        "savings": get_token_savings_stats(&def)
                    })).unwrap());
                }
            }
        }
        "outline" => {
            let mut target = String::new();
            let mut skip_next = false;
            for a in args.iter().skip(1) {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if a == "--max" {
                    skip_next = true;
                    continue;
                }
                if !a.starts_with("--") {
                    target = a.clone();
                    break;
                }
            }
            if target.is_empty() {
                eprintln!("用法: context-monitor outline <file> [--max <N>] [--json]");
                std::process::exit(1);
            }
            let max_entries: usize = get_flag(args, "--max", "80").parse().unwrap_or(80);
            let cfg = load_monitor_config();
            let path = std::path::Path::new(&target);
            match token_saver::get_or_build_file_outline(path, &cfg) {
                Some((outline, from_cache)) => {
                    if args.iter().any(|a| a == "--json") {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "path": path.display().to_string(),
                                "fromCache": from_cache,
                                "outline": outline
                            }))
                            .unwrap()
                        );
                    } else {
                        print!(
                            "{}",
                            token_saver::format_file_outline_markdown(path, &outline, from_cache, max_entries)
                        );
                    }
                }
                None => {
                    eprintln!("无法提取文件大纲（文件不存在、为二进制或超过 4MB）: {target}");
                    std::process::exit(1);
                }
            }
        }
        "map" => {
            let mut dir_arg = String::new();
            let mut skip_next = false;
            for a in args.iter().skip(1) {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if matches!(a.as_str(), "--query" | "-q" | "--max-files" | "--max-syms") {
                    skip_next = true;
                    continue;
                }
                if !a.starts_with("--") && a != "-q" {
                    dir_arg = a.clone();
                    break;
                }
            }
            let root = if dir_arg.is_empty() {
                env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            } else {
                std::path::PathBuf::from(dir_arg)
            };
            if !root.exists() {
                eprintln!("目标路径不存在: {}", root.display());
                std::process::exit(1);
            }
            let query = {
                let q1 = get_flag(args, "--query", "");
                if q1.is_empty() {
                    get_flag(args, "-q", "")
                } else {
                    q1
                }
            };
            let max_files: usize = get_flag(args, "--max-files", "40").parse().unwrap_or(40);
            let max_syms: usize = get_flag(args, "--max-syms", "12").parse().unwrap_or(12);
            let cfg = load_monitor_config();
            let res = token_saver::build_workspace_symbol_map(&root, &query, max_files, max_syms, &cfg);
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                print!("{}", res["markdown"].as_str().unwrap_or(""));
            }
        }
        "cache" => {
            let action = args.get(1).map(|s| s.as_str()).unwrap_or("stats");
            if action == "clear" || action == "prune" {
                let mode = if action == "prune" {
                    "expired"
                } else if args.iter().any(|a| a == "--reset") {
                    "reset_all"
                } else {
                    "all"
                };
                println!("{}", serde_json::to_string_pretty(&clear_local_cache(mode)).unwrap());
            } else {
                println!("{}", serde_json::to_string_pretty(&get_local_cache_stats()).unwrap());
            }
        }
        "compact" | "split" => {
            let def = env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
            let mut cid = get_flag(args, "--conv", "");
            if cid.is_empty() {
                let mut skip_next = false;
                for a in args.iter().skip(1) {
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    if matches!(a.as_str(), "--handoff" | "--title" | "--model" | "--project-id" | "--conv") {
                        skip_next = true;
                        continue;
                    }
                    if !a.starts_with("--") {
                        cid = a.clone();
                        break;
                    }
                }
            }
            if cid.is_empty() {
                cid = def;
            }
            let handoff = get_flag(args, "--handoff", "");
            if args.iter().any(|a| a == "--preview") {
                match build_compacted_capsule(&cid, &handoff) {
                    Ok(cap) => println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "beforeTokens": cap.digest.used_tokens,
                            "afterTokens": cap.capsule_tokens,
                            "compressionRatioPct": (cap.compression_ratio_pct * 10.0).round() / 10.0,
                            "capsulePath": cap.capsule_path,
                            "markdown": cap.markdown
                        }))
                        .unwrap()
                    ),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            let def_proj = env::var("ANTIGRAVITY_PROJECT_ID").unwrap_or_default();
            let res = execute_compacted_rollover(
                &cid,
                RolloverOptions {
                    handoff_path: handoff.clone(),
                    custom_title: get_flag(args, "--title", ""),
                    custom_model: get_flag(args, "--model", ""),
                    custom_project_id: get_flag(args, "--project-id", &def_proj),
                    archive_old: if args.iter().any(|a| a == "--archive-old") { Some(true) } else { None },
                    auto_start: !args.iter().any(|a| a == "--no-auto-start"),
                    force: args.iter().any(|a| a == "--force"),
                    dry_run: args.iter().any(|a| a == "--dry-run"),
                    mode: if handoff.is_empty() { "cli_rollover" } else { "agent_handoff" }.to_string(),
                },
            );
            match res {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            if args.iter().any(|a| a == "--list") {
                let list = list_local_conversations(20, "");
                println!("{}", serde_json::to_string_pretty(&json!({ "conversations": list })).unwrap());
                return;
            }
            let def = env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
            let id_arg = args
                .iter()
                .find(|a| !a.starts_with("--") && a.as_str() != "--cli")
                .cloned()
                .unwrap_or(def);
            let snap = collect_conversation_snapshot(&id_arg);
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&snap).unwrap());
                return;
            }
            if snap.get("found").and_then(|v| v.as_bool()) != Some(true) {
                eprintln!("[context-monitor] {}", snap.get("error").and_then(|v| v.as_str()).unwrap_or("未找到会话"));
                std::process::exit(1);
            }
            let w = &snap["window"];
            let p = &snap["performance"];
            let cs = &snap["cacheStats"];
            let ms = &snap["memorySummary"];
            println!("=== 上下文与记忆缓存监控 ({}) [Rust] ===", snap["title"].as_str().unwrap_or(""));
            println!("会话 ID   : {}", snap["conversationId"].as_str().unwrap_or(""));
            println!("当前模型  : {}", snap["modelLabel"].as_str().unwrap_or(""));
            println!(
                "窗口占用  : {:.1}% ({} / {} | 剩余 {}) [{}]",
                w["usagePct"].as_f64().unwrap_or(0.0),
                fmt_k(w["usedTokens"].as_u64().unwrap_or(0)),
                fmt_k(w["budgetTokens"].as_u64().unwrap_or(1_000_000)),
                fmt_k(w["remainingTokens"].as_u64().unwrap_or(0)),
                w["statusBadge"].as_str().unwrap_or("")
            );
            println!(
                "缓存/轮次 : Prompt缓存 {:.1}% · 轮次 {} · 压缩 {} · 估算 ${:.2}",
                w["cacheHitPct"].as_f64().unwrap_or(0.0),
                w["turnCount"].as_u64().unwrap_or(0),
                w["compactionCount"].as_u64().unwrap_or(0),
                w["estimatedCostUsd"].as_f64().unwrap_or(0.0)
            );
            println!(
                "生成性能  : 流式 {:.1} tok/s (中位 {:.1} · 总吞吐 {:.1}) · TTFT {:.2}s · 思考占比 {:.1}%",
                p["latestTokPerSec"].as_f64().unwrap_or(0.0),
                p["medianTokPerSec"].as_f64().unwrap_or(0.0),
                p["endToEndTokPerSec"].as_f64().unwrap_or(0.0),
                p["latestTtftSec"].as_f64().unwrap_or(0.0),
                p["thinkingSharePct"].as_f64().unwrap_or(0.0)
            );
            println!(
                "本地记忆  : 共 {} 条 (置顶 {} · 累计召回 {} 次)",
                ms["totalEntries"].as_i64().unwrap_or(0),
                ms["pinnedEntries"].as_i64().unwrap_or(0),
                ms["totalRecalls"].as_i64().unwrap_or(0)
            );
            println!(
                "本地缓存  : {} 项 ({:.1} KB) · 命中率 {:.1}%",
                cs["totalEntries"].as_i64().unwrap_or(0),
                cs["diskBytes"].as_u64().unwrap_or(0) as f64 / 1024.0,
                cs["hitRatePct"].as_f64().unwrap_or(0.0)
            );
            let ts = &snap["tokenSavings"];
            println!(
                "Token节流 : 档位 {} · 直省 {} tok (估算复利 {} tok · ~${:.3}) · 优化 {} 次",
                ts["profile"].as_str().unwrap_or("off"),
                fmt_k(ts["totalDirectSavedTokens"].as_u64().unwrap_or(0)),
                fmt_k(ts["estCompoundedSavedTokens"].as_u64().unwrap_or(0)),
                ts["estSavedUsd"].as_f64().unwrap_or(0.0),
                ts["totalEvents"].as_u64().unwrap_or(0)
            );
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    compactor::cache_ls_endpoint_from_env();

    if args.iter().any(|a| matches!(a.as_str(), "--help" | "-h" | "help")) {
        print_help();
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--hook") {
        let ev = args.get(pos + 1).map(|s| s.as_str()).unwrap_or("");
        hooks::run_hook(ev);
        return;
    }

    if let Some(first) = args.first() {
        if matches!(
            first.as_str(),
            "SessionStart" | "PreInvocation" | "PreToolUse" | "PostToolUse" | "Stop"
        ) {
            hooks::run_hook(first);
            return;
        }
    }

    if args.iter().any(|a| a == "--cli" || a == "--list")
        || matches!(
            args.first().map(|s| s.as_str()),
            Some("memory" | "cache" | "compact" | "split" | "savings" | "saver" | "outline" | "map")
        )
    {
        let filtered: Vec<String> = args.into_iter().filter(|a| a != "--cli").collect();
        run_cli(&filtered);
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--serve") {
        let port = args
            .get(pos + 1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if let Err(e) = server::run_http_server(port, false) {
            eprintln!("[context-monitor] standalone server error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Default: Antigravity Sidecar mode
    let port: u16 = env::var("ANTIGRAVITY_SIDECAR_WEB_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if let Err(e) = server::run_http_server(port, true) {
        eprintln!("[context-monitor] sidecar server error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compactor::decode_chunked_bytes;
    use crate::proto::{
        decode_proto_lenient, extract_json_string_field_lenient, parse_gen_usage_fast,
    };
    use crate::storage::{normalize_workspace_key, sha256_hex, MonitorConfig};
    use std::sync::{Mutex, MutexGuard};

    static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct IsolatedStoreGuard {
        _lock: MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }

    impl IsolatedStoreGuard {
        fn new(tag: &str) -> Self {
            let lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = env::temp_dir().join(format!(
                "cm_rs_{tag}_{}_{}",
                std::process::id(),
                crate::storage::now_ms()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            env::set_var("CONTEXT_MONITOR_STORE_DIR", &dir);
            Self { _lock: lock, dir }
        }
    }

    impl Drop for IsolatedStoreGuard {
        fn drop(&mut self) {
            env::remove_var("CONTEXT_MONITOR_STORE_DIR");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn test_sha256_and_workspace_key() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            normalize_workspace_key(r#"["file:///D%3A/Harness/SmartHSAi"]"#),
            "d:/Harness/SmartHSAi"
        );
        assert_eq!(normalize_workspace_key("outside-of-project"), "global");
    }

    #[test]
    fn test_proto_gen_usage() {
        fn enc(mut v: u64, o: &mut Vec<u8>) {
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                o.push(b);
                if v == 0 {
                    break;
                }
            }
        }
        let mut inner = Vec::new();
        inner.push(2 << 3);
        enc(1200, &mut inner);
        inner.push(3 << 3);
        enc(300, &mut inner);
        inner.push(5 << 3);
        enc(5000, &mut inner);

        let mut mid = Vec::new();
        mid.push((4 << 3) | 2);
        enc(inner.len() as u64, &mut mid);
        mid.extend_from_slice(&inner);

        let mut outer = Vec::new();
        outer.push((1 << 3) | 2);
        enc(mid.len() as u64, &mut outer);
        outer.extend_from_slice(&mid);

        assert_eq!(parse_gen_usage_fast(&outer), 6500);
    }

    #[test]
    fn test_memory_fts5_isolated_temp_dir() {
        let _guard = IsolatedStoreGuard::new("fts5");

        let saved = upsert_memory(UpsertMemoryInput {
            id: String::new(),
            workspace_key: "D:\\Demo\\RustApp".to_string(),
            kind: "decision".to_string(),
            title: "零依赖 Rust 侧车架构".to_string(),
            content: "使用 rusqlite FTS5 实现中文二元组混合检索".to_string(),
            tags: "rust,sqlite".to_string(),
            pinned: Some(true),
            source_conv_id: "conv-test-1".to_string(),
        })
        .unwrap();
        assert_eq!(saved.pinned, 1);

        let found = search_memories("中文二元组", "d:/Demo/RustApp", "", 10, true);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, saved.id);

        assert!(delete_memory(&saved.id));
    }

    #[test]
    fn test_token_saver_semantic_compressors() {
        use crate::token_saver::{compress_tool_output, strip_ansi_and_progress};

        let noisy = "\x1b[32mCompiling\x1b[0m foo\nloading 10%\rloading 50%\rDone 100%\n";
        let cleaned = strip_ansi_and_progress(noisy);
        assert!(cleaned.contains("Compiling foo"));
        assert!(cleaned.contains("Done 100%"));
        assert!(!cleaned.contains("\x1b["));

        let mut cargo_out = String::new();
        for i in 0..80 {
            cargo_out.push_str(&format!("   Compiling crate_dep_{i} v0.1.{i} (C:/registry/src/crate_dep_{i})\n"));
        }
        cargo_out.push_str("error[E0425]: cannot find value `missing_var` in this scope\n");
        cargo_out.push_str(" --> src/main.rs:42:5\n");
        cargo_out.push_str("test result: FAILED. 10 passed; 1 failed;\n");

        let res = compress_tool_output("run_command", "cargo test", &cargo_out, 2400, Some("C:/tmp/raw.log"));
        assert!(res.applied);
        assert!(res.saved_tokens > 300);
        assert!(res.compressed.contains("[cargo 摘要]"));
        assert!(res.compressed.contains("error[E0425]"));
        assert!(res.compressed.contains("test result: FAILED"));
        assert!(res.compressed.contains("C:/tmp/raw.log"));

        let mut dir_out = String::new();
        for i in 0..120 {
            dir_out.push_str(&format!("C:\\workspace\\project\\src\\mod_{}\\file_{i}.rs  12345\n", i % 4));
        }
        let res_dir = compress_tool_output("run_command", "Get-ChildItem", &dir_out, 2400, None);
        assert!(res_dir.applied);
        assert!(res_dir.compressed.contains("[目录/文件列表摘要]"));
        assert!(res_dir.saved_tokens > 400);

        let short = "Command exited with code 0.\nOK\n";
        let res_short = compress_tool_output("run_command", "echo ok", short, 2400, None);
        assert!(!res_short.applied);
        assert_eq!(res_short.compressed, short);
    }

    #[test]
    fn test_hooks_read_cap_dedup_invalidate_and_memory_gate() {
        use crate::hooks::{handle_post_tool_use, handle_pre_tool_use, handle_session_start};
        use crate::storage::MonitorConfig;

        let guard = IsolatedStoreGuard::new("hooks_cap");
        let tmp = &guard.dir;

        let big_file = tmp.join("big_module.rs");
        let mut content = String::new();
        for i in 1..=600 {
            content.push_str(&format!("pub fn func_{i}() -> usize {{ /* filler line for token estimation */ {i} }}\n"));
        }
        std::fs::write(&big_file, &content).unwrap();
        let big_path = big_file.display().to_string();

        let cfg = MonitorConfig::default();
        assert_eq!(cfg.token_saver_profile, "balanced");

        // 1. PreToolUse unbounded read_file caps to StartLine=1, EndLine=350
        let pre_payload = json!({
            "conversationId": "conv-saver-1",
            "stepIdx": 10,
            "toolCall": { "id": "t1", "name": "read_file", "args": { "Path": big_path } }
        });
        let pre_out = handle_pre_tool_use(&pre_payload, &cfg);
        assert_eq!(pre_out["decision"], "allow");
        assert_eq!(pre_out["overwrite"]["StartLine"], 1);
        assert_eq!(pre_out["overwrite"]["EndLine"], 350);

        // 2. PostToolUse even with ORIGINAL un-rewritten args records exact [1, 350] and attaches outline
        let read_payload_1 = json!({
            "conversationId": "conv-saver-1",
            "stepIdx": 10,
            "toolCall": { "id": "t1", "name": "read_file", "args": { "Path": big_path } }
        });
        let post1 = handle_post_tool_use(&read_payload_1, &cfg);
        let post1_out = post1["overwriteResult"].as_str().unwrap_or("");
        assert!(post1_out.contains("未读区间索引 L351-L600"), "expected outline on capped read: {post1_out}");
        assert!(post1_out.contains("L351: pub fn func_351()"));

        // 2b. Subsequent read of L351-L600 MUST NOT be falsely deduplicated!
        let read_tail = json!({
            "conversationId": "conv-saver-1",
            "stepIdx": 11,
            "toolCall": { "id": "t1b", "name": "read_file", "args": { "Path": big_path, "StartLine": 351, "EndLine": 600 } }
        });
        let post_tail = handle_post_tool_use(&read_tail, &cfg);
        assert!(post_tail.get("overwriteResult").is_none(), "tail read must not be blocked by L1-350 dedup");

        // 3. Second identical PostToolUse read_file L1-350 hits dedup
        let read_payload_2 = json!({
            "conversationId": "conv-saver-1",
            "stepIdx": 14,
            "toolCall": { "id": "t2", "name": "read_file", "args": { "Path": big_path, "StartLine": 1, "EndLine": 350 } }
        });
        let post2 = handle_post_tool_use(&read_payload_2, &cfg);
        let dedup_msg = post2["overwriteResult"].as_str().unwrap_or("");
        assert!(dedup_msg.contains("去重命中"));

        // 4. edit_file invalidates tracker; subsequent read_file passes through cleanly
        let edit_payload = json!({
            "conversationId": "conv-saver-1",
            "stepIdx": 15,
            "toolCall": { "id": "t3", "name": "edit_file", "args": { "Path": big_path } }
        });
        let _ = handle_post_tool_use(&edit_payload, &cfg);
        let read_payload_3 = json!({
            "conversationId": "conv-saver-1",
            "stepIdx": 16,
            "toolCall": { "id": "t4", "name": "read_file", "args": { "Path": big_path, "StartLine": 1, "EndLine": 350 } }
        });
        let post3 = handle_post_tool_use(&read_payload_3, &cfg);
        assert!(post3.get("overwriteResult").is_none());

        // 5. Strict memory gate filters unpinned cross-project milestone in ephemeral scratch dir
        let _ = upsert_memory(UpsertMemoryInput {
            id: String::new(),
            workspace_key: "global".to_string(),
            kind: "milestone".to_string(),
            title: "Unrelated Old Project Milestone".to_string(),
            content: "x".repeat(800),
            tags: String::new(),
            pinned: Some(false),
            source_conv_id: "old-conv".to_string(),
        });
        let sess_payload = json!({
            "conversationId": "conv-saver-1",
            "cwd": "C:/Users/test/.gemini/antigravity/brain/abc/scratch",
            "lastUserInput": "帮我修一下登录按钮样式"
        });
        let sess_out = handle_session_start(&sess_payload, &cfg);
        let injected = sess_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or("");
        assert!(!injected.contains("Unrelated Old Project Milestone"));
        assert!(injected.contains("Token Saver"));

        // 5b. Duplicate SessionStart on same conversation must be a no-op (KV-Cache safe)
        let sess_out2 = handle_session_start(&sess_payload, &cfg);
        assert!(sess_out2.get("injectSteps").is_none());

        // 6. Verify ledger recorded savings
        let stats = get_token_savings_stats("conv-saver-1");
        assert!(stats["totalDirectSavedTokens"].as_i64().unwrap_or(0) > 1000);
        assert!(stats["totalEvents"].as_i64().unwrap_or(0) >= 2);
    }

    #[test]
    fn test_token_saver_v311_compressors_and_fixes() {
        use crate::hooks::{handle_post_tool_use, handle_pre_tool_use, handle_session_start};
        use crate::storage::MonitorConfig;
        use crate::token_saver::compress_tool_output;

        let mut items = Vec::new();
        for i in 0..40 {
            items.push(json!({
                "id": format!("mem_{i}"),
                "title": format!("Entry {i} verbose title padding"),
                "content": "a".repeat(260)
            }));
        }
        let pretty_json = format!(
            "Command exited with code 0.\n\nCommand output:\n{}\n",
            serde_json::to_string_pretty(&json!({ "memories": items })).unwrap()
        );
        let jres = compress_tool_output("run_command", "memory search", &pretty_json, 2400, None);
        assert!(jres.applied);
        assert_eq!(jres.kind, "json");
        assert!(jres.compressed.contains("__omitted__"));
        assert!(jres.compressed.contains("\"memories\""));
        assert!(jres.saved_tokens > 1000);

        let mut git_log = String::new();
        for i in 0..35 {
            git_log.push_str(&format!(
                "commit {i:040x}\nAuthor: Dev <dev@example.com>\nDate:   Tue Dec 22 21:00:00 2026 +0800\n\n    feat(core): optimize step {i} caching and token usage metrics\n\n"
            ));
        }
        let gres = compress_tool_output("run_command", "git log -n 35", &git_log, 2200, None);
        assert!(gres.applied);
        assert_eq!(gres.kind, "git_log");
        assert!(gres.compressed.contains("[git log 摘要] 共 35 个提交"));

        let mut rg_out = String::new();
        for f in 0..6 {
            for l in 1..=15 {
                rg_out.push_str(&format!(
                    "C:\\repo\\src\\mod_{f}.rs:{l}: pub fn helper_{l}() {{ /* matching line text */ }}\n"
                ));
            }
        }
        let sres = compress_tool_output("run_command", "rg helper", &rg_out, 2200, None);
        assert!(sres.applied);
        assert_eq!(sres.kind, "search_hits");
        assert!(sres.compressed.contains("[搜索命中摘要] 6 个文件，共 90 条匹配"));
        assert!(sres.compressed.contains("mod_5.rs"));

        let mut gen_out = String::new();
        gen_out.push_str("header line\nCommand exited with code 0.\n");
        for i in 0..160 {
            gen_out.push_str(&format!("normal output noise line number {i} with padding text\n"));
        }
        gen_out.push_str("error[E0308]: real mismatch error\n");
        for i in 0..80 {
            gen_out.push_str(&format!("trailing normal line {i} with extra padding text\n"));
        }
        let nres = compress_tool_output("run_command", "custom", &gen_out, 2200, None);
        assert!(nres.applied);
        assert!(nres.compressed.contains("error[E0308]"));
        assert!(!nres.compressed.contains("L2: Command exited with code 0."));

        let guard = IsolatedStoreGuard::new("v311");
        let tmp = &guard.dir;

        let _ = upsert_memory(UpsertMemoryInput {
            id: String::new(),
            workspace_key: "global".to_string(),
            kind: "milestone".to_string(),
            title: "[会话沉淀] SmartHSAi Swarm 070053b8".to_string(),
            content: "【核心目标与请求脉络】 - # 本地无损压缩延续上下文（源自 SmartHSAi Swarm）".to_string(),
            tags: "自动沉淀".to_string(),
            pinned: Some(false),
            source_conv_id: "070053b8-aaaa-bbbb-cccc-1234567890ab".to_string(),
        });
        let cfg = MonitorConfig {
            max_inject_tokens: 800,
            ..Default::default()
        };
        let handoff_prompt = "# 本地无损压缩延续上下文（源自 [Old](conversation://626733e6-093c-4f68-b498-ac5749ea11b5) · `626733e6`）\n\n## 核心目标与指令\n- 让这个插件实现减少Gemini TOKEN消耗\n";
        let sess_out = handle_session_start(
            &json!({
                "conversationId": "conv-v311",
                "cwd": "C:/Users/test/.gemini/antigravity/brain/xyz/scratch",
                "lastUserInput": handoff_prompt
            }),
            &cfg,
        );
        let injected = sess_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or("");
        assert!(!injected.contains("SmartHSAi"), "leaked unrelated milestone: {injected}");

        let src_file = tmp.join("large_lib.rs");
        let mut src = String::new();
        for i in 1..=520 {
            if i == 420 {
                src.push_str("pub fn target_needle_fn(x: usize) -> usize {\n");
            } else {
                src.push_str(&format!("let filler_{i} = \"padding line for cap trigger {i}\";\n"));
            }
        }
        std::fs::write(&src_file, &src).unwrap();
        let src_path = src_file.display().to_string();

        let pre = handle_pre_tool_use(
            &json!({
                "conversationId": "conv-v311",
                "stepIdx": 21,
                "toolCall": { "id": "r1", "name": "read_file", "args": { "Path": src_path } }
            }),
            &cfg,
        );
        assert_eq!(pre["overwrite"]["EndLine"], 350);

        let post = handle_post_tool_use(
            &json!({
                "conversationId": "conv-v311",
                "stepIdx": 21,
                "toolCall": { "id": "r1", "name": "read_file", "args": { "Path": src_path, "StartLine": 1, "EndLine": 350 } }
            }),
            &cfg,
        );
        let outlined = post["overwriteResult"].as_str().unwrap_or("");
        assert!(outlined.contains("未读区间索引 L351-L520"), "missing outline: {}", &outlined[outlined.len().saturating_sub(240)..]);
        assert!(outlined.contains("L420: pub fn target_needle_fn"));
    }

    #[test]
    fn test_v32_regression_suite_compressors_proto_storage() {
        use crate::token_saver::{check_unbounded_read_cap, compress_tool_output};

        // 1. PowerShell Get-ChildItem | Format-Table with timestamps MUST NOT be misclassified as search_hits!
        let mut ps_dir = String::from("FullName                                                    LastWriteTime\n--------                                                    -------------\n");
        for i in 0..80 {
            ps_dir.push_str(&format!(
                "C:\\Users\\demo\\workspace\\crates\\mod_{}\\file_{i}.rs          2026/12/22 20:{:02}:{:02}\n",
                i % 5,
                i % 60,
                (i * 7) % 60
            ));
        }
        let dres = compress_tool_output("run_command", "Get-ChildItem | Format-Table", &ps_dir, 2200, None);
        assert!(dres.applied);
        assert_ne!(dres.kind, "search_hits", "timestamps must never trigger search_hits: {}", dres.compressed);
        assert_eq!(dres.kind, "dir_list");
        assert!(dres.compressed.contains("[目录/文件列表摘要]"));

        // 2. Cargo test panic + assertion diff (>15 lines) must be fully preserved
        let mut cargo_panic = String::new();
        for i in 0..85 {
            cargo_panic.push_str(&format!("   Compiling dep_workspace_crate_{i} v0.1.{i} (C:/registry/src/dep_{i})\n"));
        }
        cargo_panic.push_str("running 20 tests\n");
        for i in 0..19 {
            cargo_panic.push_str(&format!("test tests::case_{i} ... ok\n"));
        }
        cargo_panic.push_str("test tests::case_fail ... FAILED\n\nfailures:\n\n---- tests::case_fail stdout ----\n");
        cargo_panic.push_str("thread 'tests::case_fail' panicked at src/lib.rs:99:9:\n");
        for i in 0..18 {
            cargo_panic.push_str(&format!("  context line {i}\n"));
        }
        cargo_panic.push_str("assertion `left == right` failed\n  left: 42\n right: 99\n");
        cargo_panic.push_str("test result: FAILED. 19 passed; 1 failed;\n");
        let cres = compress_tool_output("run_command", "cargo test", &cargo_panic, 2400, None);
        assert!(cres.applied);
        assert_eq!(cres.kind, "cargo");
        assert!(cres.compressed.contains("left: 42"));
        assert!(cres.compressed.contains("right: 99"));

        // 3. Single ultra-long minified line must still compress cleanly under budget
        let long_line = format!("const data = \"{}\";", "x".repeat(40_000));
        let lres = compress_tool_output("run_command", "cat bundle.min.js", &long_line, 2000, None);
        assert!(lres.applied);
        assert!(lres.compressed.chars().count() < 2600);

        // 4. Chunked HTTP decoder must handle multibyte UTF-8 split across chunk boundary without panic!
        let zh = "中文测试🚀跨块切片";
        let zb = zh.as_bytes();
        let split = 4; // intentionally cuts inside 2nd Chinese char
        let mut chunked = Vec::new();
        chunked.extend_from_slice(format!("{:x};ext=1\r\n", split).as_bytes());
        chunked.extend_from_slice(&zb[..split]);
        chunked.extend_from_slice(b"\r\n");
        chunked.extend_from_slice(format!("{:x}\r\n", zb.len() - split).as_bytes());
        chunked.extend_from_slice(&zb[split..]);
        chunked.extend_from_slice(b"\r\n0\r\n\r\n");
        let decoded = decode_chunked_bytes(&chunked);
        assert_eq!(String::from_utf8(decoded).unwrap(), zh);

        // 5. Protobuf decoder must preserve Emoji-bearing text & truncated text
        let emoji_msg = "🚀 请帮我优化 context-monitor 插件性能！";
        let mut pb = vec![(1 << 3) | 2, emoji_msg.len() as u8];
        pb.extend_from_slice(emoji_msg.as_bytes());
        let val = decode_proto_lenient(&pb, 3, true);
        assert_eq!(val["1"].as_str(), Some(emoji_msg));

        // 6. Lenient JSON path extraction works on truncated >1KB write_file args
        let trunc_args = format!(r#"{{"Path":"C:\\repo\\src\\app.rs","Content":"{}"#, "a".repeat(2000));
        assert_eq!(
            extract_json_string_field_lenient(&trunc_args, &["Path", "TargetFile"]).as_deref(),
            Some(r"C:\repo\src\app.rs")
        );

        // 7. Isolated storage tests: PDF not capped, kind="auto" filter, profile + override order
        let guard = IsolatedStoreGuard::new("v32_reg");
        let pdf_file = guard.dir.join("spec.pdf");
        let mut pdf_bytes = b"%PDF-1.7\n".to_vec();
        for i in 0..800 {
            pdf_bytes.extend_from_slice(format!("{i} 0 obj << /Type /Page >> endobj\n").as_bytes());
        }
        std::fs::write(&pdf_file, &pdf_bytes).unwrap();
        let cfg = MonitorConfig::default();
        assert!(
            check_unbounded_read_cap(&json!({ "Path": pdf_file.display().to_string() }), &cfg).is_none(),
            "PDF file must never be line-capped"
        );

        let _ = upsert_memory(UpsertMemoryInput {
            id: String::new(),
            workspace_key: "c:/demo/proj".to_string(),
            kind: "checkpoint".to_string(),
            title: "自动检查点快照".to_string(),
            content: "测试 auto 筛选命中 checkpoint".to_string(),
            tags: "auto".to_string(),
            pinned: Some(false),
            source_conv_id: "conv-auto-1".to_string(),
        })
        .unwrap();
        let auto_hits = search_memories("", "c:/demo/proj", "auto", 10, true);
        assert_eq!(auto_hits.len(), 1);
        assert_eq!(auto_hits[0].kind, "checkpoint");

        let patched = save_monitor_config(&json!({
            "tokenSaverProfile": "aggressive",
            "splitTokens": 220000
        }));
        assert_eq!(patched.token_saver_profile, "aggressive");
        assert_eq!(patched.split_tokens, 220_000, "explicit splitTokens must override profile default");

        let agg = save_monitor_config(&json!({ "tokenSaverProfile": "aggressive" }));
        assert_eq!(agg.split_tokens, 180_000);
        assert_eq!(agg.warn_tokens, 140_000);

        let bal = save_monitor_config(&json!({ "tokenSaverProfile": "balanced" }));
        assert_eq!(bal.split_tokens, 300_000);
        assert_eq!(bal.warn_tokens, 225_000);
        assert_eq!(bal.cooldown_steps, 60);
        assert_eq!(bal.split_steps, 450);
        assert_eq!(bal.min_tokens_for_step_split, 150_000);
        assert_eq!(bal.auto_compact_mode, "agent_handoff");
    }

    #[test]
    fn test_v32_autosplit_model_alias_and_zero_spam_after_split() {
        use crate::compactor::{load_hook_state, resolve_model_alias};
        use crate::storage::{find_existing_compaction_target, record_compaction_event};

        // 1. Model alias must prefer raw model_id over human display label with spaces/parens
        assert_eq!(
            resolve_model_alias("gemini-4-neon", "Gemini Neon (High)", "pro"),
            "gemini-4-neon"
        );
        assert_eq!(
            resolve_model_alias("", "Gemini Neon (High)", "pro"),
            "pro"
        );
        assert_eq!(
            resolve_model_alias("gemini-2.5-flash", "Gemini 2.5 Flash", "pro"),
            "flash"
        );

        // 2. compaction_history lookup must detect already-split sessions even when kv_state is empty
        let _guard = IsolatedStoreGuard::new("autosplit_nospam");
        let conv_id = "conv-already-split-9999";
        let new_id = "conv-new-child-8888";
        record_compaction_event(conv_id, new_id, "agent_handoff", 265210, 1200, "mem_1", "preview");
        let found = find_existing_compaction_target(conv_id);
        assert_eq!(found.as_ref().map(|x| x.0.as_str()), Some(new_id));
        let st = load_hook_state(conv_id);
        assert!(st.split_to_conversation_id.is_none());
    }

    #[test]
    fn test_v33_outline_cache_and_workspace_symbol_map() {
        use crate::storage::MonitorConfig;
        use crate::token_saver::{
            build_capped_read_with_outline, build_workspace_symbol_map, get_or_build_file_outline,
        };
        use std::fs;

        let guard = IsolatedStoreGuard::new("outline_symmap");
        let cfg = MonitorConfig::default();

        // Build a synthetic mini workspace with ignored dirs (target, node_modules)
        let ws = guard.dir.join("mini_repo");
        let src = ws.join("src");
        let ignored = ws.join("target").join("debug");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&ignored).unwrap();

        let main_rs = src.join("lib.rs");
        let mut big_code = String::from("pub struct AlphaEngine {\n    pub count: usize,\n}\n\n");
        for i in 0..160 {
            big_code.push_str(&format!("// padding line {i}\n"));
        }
        big_code.push_str("pub fn compute_delta(a: i64, b: i64) -> i64 {\n    a - b\n}\n");
        fs::write(&main_rs, &big_code).unwrap();
        fs::write(ignored.join("generated.rs"), "pub fn should_be_ignored() {}\n").unwrap();
        fs::write(
            src.join("helper.ts"),
            "export interface TokenBudget { max: number }\nexport async function formatBudget(x: number) {\n  return x;\n}\n",
        )
        .unwrap();

        // 1. First outline parse populates SQLite outline_rs cache; second read hits cache
        let (o1, hit1) = get_or_build_file_outline(&main_rs, &cfg).expect("outline1");
        assert!(!hit1, "first outline build should miss cache");
        assert!(o1.entries.iter().any(|e| e.sig.contains("compute_delta")));

        let (o2, hit2) = get_or_build_file_outline(&main_rs, &cfg).expect("outline2");
        assert!(hit2, "second outline read should hit SQLite outline_rs cache");
        assert_eq!(o1.entries.len(), o2.entries.len());

        // Non-canonical equivalent path must hit the same SQLite cache key
        let non_canon = src.join("..").join("src").join("lib.rs");
        let (_, hit_alias) = get_or_build_file_outline(&non_canon, &cfg).expect("outline_alias");
        assert!(hit_alias, "non-canonical path should share outline_rs cache key");

        // 2. Capped read reuses cached outline and exposes unread anchor with cache marker
        let capped = build_capped_read_with_outline(&main_rs, 1, 80, &cfg).expect("capped read");
        assert!(capped.contains("Showing lines 1-80"));
        assert!(capped.contains("缓存命中"));
        assert!(capped.contains("compute_delta"));

        // 3. Modifying file changes size/mtime -> cache automatically invalidates & rebuilds
        let mut updated = big_code.clone();
        updated.push_str("\npub fn newly_added_symbol() {}\n");
        fs::write(&main_rs, &updated).unwrap();
        let (o3, hit3) = get_or_build_file_outline(&main_rs, &cfg).expect("outline3");
        assert!(!hit3, "modified file must invalidate outline cache");
        assert!(o3.entries.iter().any(|e| e.sig.contains("newly_added_symbol")));

        // 4. Workspace symbol map skips target/ and reuses outline_rs cache on repeat queries
        let m1 = build_workspace_symbol_map(&ws, "", 20, 10, &cfg);
        assert_eq!(m1["filesScanned"].as_u64(), Some(2));
        let md1 = m1["markdown"].as_str().unwrap_or("");
        assert!(md1.contains("lib.rs"));
        assert!(md1.contains("helper.ts"));
        assert!(!md1.contains("should_be_ignored"));

        let m2 = build_workspace_symbol_map(&ws, "formatBudget", 20, 10, &cfg);
        assert_eq!(m2["cacheHits"].as_u64(), Some(2), "second map run should hit 100% cache");
        assert_eq!(m2["filesMatched"].as_u64(), Some(1));
        assert!(m2["markdown"].as_str().unwrap_or("").contains("formatBudget"));
    }

    #[test]
    fn test_v33_all_five_enhancements() {
        use crate::compactor::{
            build_compacted_capsule_from_digest, load_hook_state, unwrap_continuation_goals,
            SessionDigest,
        };
        use crate::server::handle_api_route;
        use crate::storage::{
            cleanup_legacy_state_files, get_store_dir, search_memories, upsert_memory,
            MonitorConfig, UpsertMemoryInput,
        };
        use crate::token_saver::{compress_tool_output, get_or_build_file_outline};
        use std::fs;

        let guard = IsolatedStoreGuard::new("v33_five");
        let cfg = MonitorConfig::default();

        // 1a. Unwrap nested continuation boilerplate without losing real goals
        let nested = "# 本地无损压缩延续上下文（源自 [Demo (Part 2)](conversation://abc) · `abc`）\n\n\
            > 原会话负载：`140.8K / 1.00M` (14.1%, 共 27 轮)。\n\n\
            ## 核心目标与指令\n\
            - # 本地无损压缩延续上下文（源自 [Demo](conversation://old)）\n\
            - 实现工作区符号地图\n\
            - 优化自动拆分策略\n\n\
            ## 已改动文件\n\
            - `src/main.rs`\n";
        let goals = unwrap_continuation_goals(nested);
        assert_eq!(goals, vec!["实现工作区符号地图", "优化自动拆分策略"]);

        // 1b. Auto fallback capsule includes assistant summary, recent commands, and recent errors
        let digest = SessionDigest {
            conversation_id: "conv-v33-test".to_string(),
            title: "插件优化 (Part 2)".to_string(),
            project_id: String::new(),
            workspace_key: "c:/demo/proj".to_string(),
            model_id: "pro".to_string(),
            model_label: "Pro".to_string(),
            is_subagent: false,
            used_tokens: 260_000,
            turn_count: 18,
            total_steps: 90,
            transcript_bytes: 200_000,
            full_transcript_bytes: 320_000,
            default_handoff_path: guard.dir.join("handoff.md").display().to_string(),
            user_goals: goals.clone(),
            edited_files: vec!["src/storage.rs".to_string()],
            recent_commands: vec!["cargo test -p context-monitor".to_string()],
            last_assistant_summary: "已完成批量事务改造，10 个单元测试全部通过。".to_string(),
            recent_errors: vec!["Step #44: lock timeout".to_string()],
        };
        let cap = build_compacted_capsule_from_digest(digest, "", false).expect("capsule");
        assert!(cap.markdown.contains("## 最近进展摘要"));
        assert!(cap.markdown.contains("已完成批量事务改造"));
        assert!(cap.markdown.contains("## 最近执行命令"));
        assert!(cap.markdown.contains("cargo test -p context-monitor"));
        assert!(cap.markdown.contains("## 最近异常/告警"));

        // 1c. Part 1 / Part 2 auto-milestones merge into one record instead of piling up duplicates
        upsert_memory(UpsertMemoryInput {
            id: String::new(),
            workspace_key: "c:/demo/proj".to_string(),
            kind: "milestone".to_string(),
            title: "插件优化 (aaaaaaaa)".to_string(),
            content: "目标: 旧进展".to_string(),
            tags: "auto,milestone".to_string(),
            pinned: Some(false),
            source_conv_id: "aaaaaaaa-1111".to_string(),
        })
        .unwrap();
        upsert_memory(UpsertMemoryInput {
            id: String::new(),
            workspace_key: "c:/demo/proj".to_string(),
            kind: "milestone".to_string(),
            title: "插件优化 (Part 2) (bbbbbbbb)".to_string(),
            content: "目标: 最新进展".to_string(),
            tags: "auto,milestone".to_string(),
            pinned: Some(false),
            source_conv_id: "bbbbbbbb-2222".to_string(),
        })
        .unwrap();
        let mems = search_memories("", "c:/demo/proj", "milestone", 10, false);
        assert_eq!(mems.len(), 1, "Part 1 & Part 2 auto milestones should merge");
        assert!(mems[0].content.contains("最新进展"));

        // 3. Legacy hook_state_*.json migrated to SQLite kv_state & cleaned from disk
        let legacy_hs = get_store_dir().join("hook_state_legacy99.json");
        let legacy_rt = get_store_dir().join("read_tracker_legacy99.json");
        fs::write(&legacy_hs, r#"{"peakTokens":188000,"warnedAtStep":42}"#).unwrap();
        fs::write(&legacy_rt, r#"{"reads":[]}"#).unwrap();
        let cleaned = cleanup_legacy_state_files();
        assert_eq!(cleaned, 2);
        assert!(!legacy_hs.exists());
        assert!(!legacy_rt.exists());
        let migrated = load_hook_state("legacy99");
        assert_eq!(migrated.peak_tokens, 188_000);
        assert_eq!(migrated.warned_at_step, 42);

        // 4a. Fenced MCP JSON unwrapping & indented DOM/tree snapshot folding
        let big_items: Vec<String> = (0..60)
            .map(|i| format!(r#"{{"id":{i},"name":"node_{i}","desc":"long filler text payload number {i}"}}"#))
            .collect();
        let fenced_mcp = format!("MCP result:\n```json\n{{\"items\":[{}]}}\n```", big_items.join(","));
        let r_json = compress_tool_output("call_mcp_tool", "mcp", &fenced_mcp, 1400, None);
        assert!(r_json.applied && r_json.kind == "json", "expected json compressor, got {}", r_json.kind);

        let mut dom_tree = String::from("uid=1_0 RootWebArea \"Dashboard\"\n");
        for i in 0..80 {
            dom_tree.push_str(&format!(
                "      uid=1_{} StaticText \"repetitive list item number {} with extra verbose details\"\n",
                i + 1,
                i
            ));
        }
        dom_tree.push_str("  uid=1_99 button \"Save Settings\" focused\n");
        let r_tree = compress_tool_output("call_mcp_tool", "take_snapshot", &dom_tree, 1400, None);
        assert!(r_tree.applied && r_tree.kind == "tree_snapshot", "expected tree_snapshot, got {}", r_tree.kind);
        assert!(r_tree.compressed.contains("Save Settings"));

        // 4b. Extended outline languages (.ps1, .vue, .sql, .json)
        let ws = guard.dir.join("lang_ws");
        fs::create_dir_all(&ws).unwrap();
        let ps1 = ws.join("deploy.ps1");
        let vue = ws.join("App.vue");
        let sql = ws.join("schema.sql");
        let jsf = ws.join("config.json");
        fs::write(&ps1, "function Deploy-Plugin {\n  Write-Host 'ok'\n}\n").unwrap();
        fs::write(&vue, "<template><div/></template>\n<script setup>\nexport function initPanel() {}\n</script>\n").unwrap();
        fs::write(&sql, "CREATE TABLE memories (id TEXT);\nCREATE INDEX idx_mem ON memories(id);\n").unwrap();
        fs::write(&jsf, "{\n  \"autoCompactMode\": \"agent_handoff\",\n  \"splitTokens\": 300000\n}\n").unwrap();

        let (o_ps1, _) = get_or_build_file_outline(&ps1, &cfg).expect("ps1");
        let (o_vue, _) = get_or_build_file_outline(&vue, &cfg).expect("vue");
        let (o_sql, _) = get_or_build_file_outline(&sql, &cfg).expect("sql");
        let (o_json, _) = get_or_build_file_outline(&jsf, &cfg).expect("json");
        assert!(o_ps1.entries.iter().any(|e| e.sig.contains("Deploy-Plugin")));
        assert!(o_vue.entries.iter().any(|e| e.sig.contains("initPanel")));
        assert!(o_sql.entries.iter().any(|e| e.sig.contains("CREATE TABLE memories")));
        assert!(o_json.entries.iter().any(|e| e.sig.contains("autoCompactMode")));

        // 5. Server /api/map & /api/hub runtime version check
        let map_resp = handle_api_route(
            "/api/map",
            "GET",
            &json!({ "dir": ws.display().to_string(), "query": "Deploy-Plugin" }),
            "",
            false,
        )
        .expect("route")
        .expect("ok");
        assert_eq!(map_resp["filesMatched"].as_u64(), Some(1));
        assert!(map_resp["markdown"].as_str().unwrap_or("").contains("Deploy-Plugin"));

        let hub_resp = handle_api_route("/api/hub", "GET", &json!({}), "", false)
            .expect("hub route")
            .expect("hub ok");
        assert_eq!(hub_resp["runtime"]["version"].as_str(), Some("3.3.0"));
    }
}
