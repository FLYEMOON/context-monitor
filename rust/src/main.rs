mod collector;
mod compactor;
mod hooks;
mod proto;
mod server;
mod storage;

use collector::{collect_conversation_snapshot, list_local_conversations};
use compactor::{
    archive_session_memory, build_compacted_capsule, execute_compacted_rollover, RolloverOptions,
};
use serde_json::json;
use std::env;
use storage::{
    clear_local_cache, delete_memory, get_local_cache_stats, get_memory_summary_stats,
    prune_memories, search_memories, upsert_memory, UpsertMemoryInput,
};

fn get_flag(args: &[String], name: &str, fallback: &str) -> String {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| fallback.to_string())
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
                    let id = args.get(2).cloned().unwrap_or_else(|| get_flag(args, "--id", ""));
                    println!("{}", json!({ "ok": delete_memory(&id), "id": id }));
                }
                _ => {
                    let query = if action == "search" {
                        args.iter()
                            .skip(2)
                            .filter(|s| !s.starts_with("--"))
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(" ")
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
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    if let Some(pos) = args.iter().position(|a| a == "--hook") {
        let ev = args.get(pos + 1).map(|s| s.as_str()).unwrap_or("");
        hooks::run_hook(ev);
        return;
    }

    if let Some(first) = args.first() {
        if matches!(first.as_str(), "SessionStart" | "PreInvocation" | "Stop") {
            hooks::run_hook(first);
            return;
        }
    }

    if args.iter().any(|a| a == "--cli" || a == "--list")
        || matches!(
            args.first().map(|s| s.as_str()),
            Some("memory" | "cache" | "compact" | "split")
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
    use crate::proto::parse_gen_usage_fast;
    use crate::storage::{normalize_workspace_key, sha256_hex};

    #[test]
    fn test_sha256_and_workspace_key() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            normalize_workspace_key(r#"["file:///D%3A/Projects/DemoApp"]"#),
            "d:/Projects/DemoApp"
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
        let tmp = env::temp_dir().join(format!("cm_rs_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        env::set_var("CONTEXT_MONITOR_STORE_DIR", &tmp);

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
        let _ = std::fs::remove_dir_all(&tmp);
        env::remove_var("CONTEXT_MONITOR_STORE_DIR");
    }
}
