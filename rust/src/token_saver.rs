use crate::storage::{
    cache_get_with_cfg, cache_set_with_cfg, estimate_tokens_simple, kv_state_update,
    normalize_workspace_key, stat_size_mtime, CacheBatchSession, MonitorConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

// ---------------------------------------------------------------------------
// 1. ANSI / Terminal Noise Stripping & Semantic Output Compression
// ---------------------------------------------------------------------------

pub fn strip_ansi_and_progress(raw: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if (0x40..=0x7e).contains(&b) {
                        break;
                    }
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }
        // Push valid UTF-8 char
        if let Some(ch) = raw[i..].chars().next() {
            clean.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }

    // Handle carriage-return progress bar overwrites per line
    let mut lines = Vec::new();
    for line in clean.split('\n') {
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        if stripped.contains('\r') {
            if let Some(last) = stripped.rsplit('\r').find(|s| !s.trim().is_empty()) {
                lines.push(last.trim_end());
            }
        } else {
            lines.push(stripped.trim_end());
        }
    }
    lines.join("\n")
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CompressionResult {
    pub compressed: String,
    pub original_chars: usize,
    pub compressed_chars: usize,
    pub original_tokens: i64,
    pub compressed_tokens: i64,
    pub saved_tokens: i64,
    pub applied: bool,
    pub kind: &'static str,
}

fn has_nonzero_exit_code(low: &str) -> bool {
    for marker in ["exit code ", "exited with code ", "exit_code=", "returncode "] {
        if let Some(pos) = low.find(marker) {
            let rest = low[pos + marker.len()..].trim_start();
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            if let Ok(code) = num.parse::<i64>() {
                if code != 0 {
                    return true;
                }
            }
        }
    }
    false
}

fn is_important_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    if low.contains("command exited with code 0")
        || low.contains("exited with code 0")
        || low.contains("exit code 0")
        || low.contains("exit_code=0")
    {
        return false;
    }
    if has_nonzero_exit_code(&low) {
        return true;
    }
    let zero_false_pos = (low.contains("0 failed") && !low.contains("error"))
        || (low.contains("0 error") && !low.contains("failed"));
    if zero_false_pos {
        return false;
    }
    low.contains("error[")
        || low.contains("error:")
        || low.contains(" error ")
        || low.starts_with("error")
        || low.contains("failed")
        || low.contains("failure")
        || low.contains("panic")
        || low.contains("exception")
        || low.contains("traceback")
        || low.contains("fatal")
        || low.contains("denied")
        || low.contains("warning:")
        || low.contains("test result:")
        || low.contains("assertion")
        || line.trim_start().starts_with("--> ")
        || line.trim_start().starts_with("FAILED")
}

fn collapse_consecutive_duplicates(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    let mut empty_run = 0usize;
    while i < lines.len() {
        let cur = lines[i];
        if cur.trim().is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !out.is_empty() {
                out.push(String::new());
            }
            i += 1;
            continue;
        }
        empty_run = 0;
        let mut count = 1usize;
        while i + count < lines.len() && lines[i + count] == cur {
            count += 1;
        }
        if count >= 3 {
            out.push(format!("{cur}  [×{count}]"));
        } else {
            for _ in 0..count {
                out.push(cur.to_string());
            }
        }
        i += count;
    }
    out
}

fn compress_cargo_lines(lines: &[&str]) -> Option<String> {
    let mut compiling_count = 0usize;
    let mut downloading_count = 0usize;
    let mut ok_tests = 0usize;
    let mut kept = Vec::new();
    let mut in_error_block = 0usize;

    for &line in lines {
        let trimmed = line.trim_start();
        let low = trimmed.to_ascii_lowercase();
        if trimmed.starts_with("Compiling ")
            || trimmed.starts_with("Checking ")
            || trimmed.starts_with("Fresh ")
            || trimmed.starts_with("Blocking ")
            || trimmed.starts_with("Updating ")
            || trimmed.starts_with("Locking ")
            || trimmed.starts_with("Adding ")
        {
            compiling_count += 1;
            in_error_block = 0;
            continue;
        }
        if trimmed.starts_with("Downloading ") || trimmed.starts_with("Downloaded ") {
            downloading_count += 1;
            in_error_block = 0;
            continue;
        }
        if trimmed.starts_with("test ") && trimmed.ends_with("... ok") {
            ok_tests += 1;
            continue;
        }
        if trimmed.starts_with("error")
            || trimmed.starts_with("warning:")
            || trimmed.contains("FAILED")
            || low.contains("panicked at")
            || low.contains("assertion")
            || trimmed.starts_with("failures:")
            || (trimmed.starts_with("---- ") && trimmed.ends_with("stdout ----"))
        {
            in_error_block = 50;
            kept.push(line.to_string());
            continue;
        }
        if in_error_block > 0 {
            kept.push(line.to_string());
            in_error_block = in_error_block.saturating_sub(1);
            continue;
        }
        if trimmed.starts_with("Finished ")
            || trimmed.starts_with("Running ")
            || trimmed.starts_with("test result:")
            || is_important_line(line)
        {
            kept.push(line.to_string());
        }
    }

    if compiling_count + downloading_count + ok_tests < 4 {
        return None;
    }
    let mut header = Vec::new();
    if downloading_count > 0 {
        header.push(format!("下载/依赖 {downloading_count} 项"));
    }
    if compiling_count > 0 {
        header.push(format!("编译/检查 {compiling_count} 个 crate"));
    }
    if ok_tests > 0 {
        header.push(format!("通过测试 {ok_tests} 项"));
    }
    let mut out = format!("[cargo 摘要] {}\n", header.join(" · "));
    out.push_str(&kept.join("\n"));
    Some(out)
}

fn compress_git_diff_lines(lines: &[&str], max_chars: usize) -> Option<String> {
    if !lines.iter().any(|l| l.starts_with("diff --git ")) {
        return None;
    }
    let mut files: Vec<(String, usize, usize)> = Vec::new();
    let mut cur_file = String::new();
    let mut cur_add = 0usize;
    let mut cur_del = 0usize;
    let mut hunks = Vec::new();
    let mut hunk_chars = 0usize;
    let hunk_budget = max_chars.saturating_mul(65) / 100;

    for &line in lines {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if !cur_file.is_empty() {
                files.push((cur_file.clone(), cur_add, cur_del));
            }
            cur_file = rest
                .split_whitespace()
                .last()
                .unwrap_or(rest)
                .trim_start_matches("b/")
                .to_string();
            cur_add = 0;
            cur_del = 0;
            if hunk_chars < hunk_budget {
                let hdr = format!("=== {cur_file} ===");
                hunk_chars += hdr.len() + 1;
                hunks.push(hdr);
            }
            continue;
        }
        if line.starts_with("index ") || line.starts_with("--- ") || line.starts_with("+++ ") {
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            cur_add += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            cur_del += 1;
        }
        if hunk_chars < hunk_budget
            && (line.starts_with("@@ ") || line.starts_with('+') || line.starts_with('-'))
        {
            let truncated = if line.len() > 220 {
                let s: String = line.chars().take(200).collect();
                format!("{s}…")
            } else {
                line.to_string()
            };
            hunk_chars += truncated.len() + 1;
            hunks.push(truncated);
        }
    }
    if !cur_file.is_empty() {
        files.push((cur_file, cur_add, cur_del));
    }

    let total_add: usize = files.iter().map(|x| x.1).sum();
    let total_del: usize = files.iter().map(|x| x.2).sum();
    let mut out = format!(
        "[git diff 摘要] {} 个文件 (+{} / -{})\n",
        files.len(),
        total_add,
        total_del
    );
    for (f, a, d) in files.iter().take(24) {
        out.push_str(&format!("  {f} (+{a}/-{d})\n"));
    }
    if files.len() > 24 {
        out.push_str(&format!("  ... 其余 {} 个文件已省略\n", files.len() - 24));
    }
    if !hunks.is_empty() {
        out.push_str("\n--- 关键变更片段 ---\n");
        out.push_str(&hunks.join("\n"));
    }
    Some(out)
}

fn extract_listing_path(line: &str) -> Option<&str> {
    let t = line.trim();
    if t.is_empty()
        || t.starts_with("//")
        || t.starts_with("http://")
        || t.starts_with("https://")
        || parse_search_hit_line(t).is_some()
    {
        return None;
    }
    // PowerShell Format-Table / Get-ChildItem row: split by 2+ spaces to preserve paths with single spaces
    let first_col = t.split("  ").next().unwrap_or(t).trim();
    if first_col.contains('\\') || first_col.contains('/') {
        // Reject pure date strings like `2026/12/22` or `12/22/2026`
        let is_date = first_col.len() <= 10
            && first_col
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'/' || b == b'-');
        if !is_date {
            return Some(first_col);
        }
    }
    // Check for Windows drive path anywhere at start of a PowerShell listing column
    for seg in t.split("  ") {
        let s = seg.trim();
        if s.len() >= 3
            && s.as_bytes()[0].is_ascii_alphabetic()
            && s.as_bytes()[1] == b':'
            && matches!(s.as_bytes()[2], b'\\' | b'/')
        {
            return Some(s);
        }
    }
    None
}

fn compress_path_listing(lines: &[&str]) -> Option<String> {
    let non_empty: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.len() < 35 {
        return None;
    }
    let mut path_like = 0usize;
    for l in &non_empty {
        if extract_listing_path(l).is_some() {
            path_like += 1;
        }
    }
    if path_like * 100 / non_empty.len() < 65 {
        return None;
    }

    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    let mut samples: Vec<String> = Vec::new();
    for (idx, line) in non_empty.iter().enumerate() {
        let token = extract_listing_path(line).unwrap_or(line);
        let norm = token.replace('\\', "/");
        let dir = norm
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_else(|| ".".to_string());
        *dir_counts.entry(dir).or_insert(0) += 1;
        if idx < 18 || idx + 8 >= non_empty.len() {
            samples.push((*line).to_string());
        } else if idx == 18 {
            samples.push(format!(
                "... [已折叠中间 {} 行路径条目] ...",
                non_empty.len().saturating_sub(26)
            ));
        }
    }

    let mut top_dirs: Vec<(String, usize)> = dir_counts.into_iter().collect();
    top_dirs.sort_by_key(|a| std::cmp::Reverse(a.1));

    let mut out = format!(
        "[目录/文件列表摘要] 共 {} 条，分布于 {} 个目录\n主要目录分布:\n",
        non_empty.len(),
        top_dirs.len()
    );
    for (dir, cnt) in top_dirs.iter().take(10) {
        out.push_str(&format!("  {cnt:>4} 条 | {dir}\n"));
    }
    out.push_str("首尾样本:\n");
    out.push_str(&samples.join("\n"));
    Some(out)
}

fn truncate_single_long_line(line: &str, max_chars: usize) -> String {
    let total = line.chars().count();
    if total <= max_chars || max_chars < 64 {
        return line.to_string();
    }
    let head_n = (max_chars * 45) / 100;
    let tail_n = (max_chars * 35) / 100;
    let head: String = line.chars().take(head_n).collect();
    let tail: String = line.chars().skip(total.saturating_sub(tail_n)).collect();
    let omitted = total.saturating_sub(head_n + tail_n);
    format!("{head} ... [单行折叠 {omitted} 字符] ... {tail}")
}

fn smart_head_anchor_tail(lines: &[String], max_chars: usize) -> String {
    let joined = lines.join("\n");
    if joined.chars().count() <= max_chars {
        return joined;
    }

    // Handle single ultra-long line (e.g. minified JS / single-line JSON) safely
    if lines.len() <= 2 {
        let cap_per_line = (max_chars / lines.len().max(1)).max(200);
        return lines
            .iter()
            .map(|l| truncate_single_long_line(l, cap_per_line))
            .collect::<Vec<_>>()
            .join("\n");
    }

    let mut important_idxs = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if is_important_line(line) {
            important_idxs.push(i);
        }
    }

    let head_budget = (max_chars * 30) / 100;
    let tail_budget = (max_chars * 30) / 100;
    let anchor_budget = max_chars.saturating_sub(head_budget + tail_budget + 180);

    let mut picked: HashSet<usize> = HashSet::new();
    let mut head_lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    for (i, l) in lines.iter().enumerate() {
        let l_chars = l.chars().count();
        if used + l_chars + 1 > head_budget {
            if head_lines.is_empty() {
                head_lines.push(truncate_single_long_line(l, head_budget));
                picked.insert(i);
            }
            break;
        }
        used += l_chars + 1;
        picked.insert(i);
        head_lines.push(l.clone());
    }

    let mut tail_lines: Vec<String> = Vec::new();
    used = 0;
    for (i, l) in lines.iter().enumerate().rev() {
        if picked.contains(&i) {
            break;
        }
        let l_chars = l.chars().count();
        if used + l_chars + 1 > tail_budget {
            if tail_lines.is_empty() {
                tail_lines.push(truncate_single_long_line(l, tail_budget));
                picked.insert(i);
            }
            break;
        }
        used += l_chars + 1;
        picked.insert(i);
        tail_lines.push(l.clone());
    }
    tail_lines.reverse();

    let mut anchor_lines = Vec::new();
    used = 0;
    for &idx in &important_idxs {
        if picked.contains(&idx) {
            continue;
        }
        let l = truncate_single_long_line(&lines[idx], 260);
        let entry = format!("L{}: {l}", idx + 1);
        let entry_chars = entry.chars().count();
        if used + entry_chars + 1 > anchor_budget {
            break;
        }
        used += entry_chars + 1;
        picked.insert(idx);
        anchor_lines.push(entry);
    }

    let omitted = lines.len().saturating_sub(picked.len());
    let mut out = String::with_capacity(max_chars + 256);
    out.push_str(&head_lines.join("\n"));
    if omitted > 0 || !anchor_lines.is_empty() {
        out.push_str(&format!("\n\n... [已折叠中间 {omitted} 行冗余输出"));
        if !anchor_lines.is_empty() {
            out.push_str(&format!("，提取 {} 条关键告警/错误行", anchor_lines.len()));
        }
        out.push_str("] ...\n");
        if !anchor_lines.is_empty() {
            out.push_str(&anchor_lines.join("\n"));
            out.push('\n');
        }
        out.push('\n');
    } else if !tail_lines.is_empty() {
        out.push('\n');
    }
    if !tail_lines.is_empty() {
        out.push_str(&tail_lines.join("\n"));
    }
    out
}

fn compact_json_value(v: &Value, array_keep: usize, max_str_chars: usize, depth: usize) -> Value {
    if depth >= 8 {
        return match v {
            Value::Array(a) => json!([format!("…({} items)", a.len())]),
            Value::Object(m) => json!({ "__omitted_keys__": m.len() }),
            _ => v.clone(),
        };
    }
    match v {
        Value::String(s) => {
            let char_len = s.chars().count();
            if char_len > max_str_chars {
                let head: String = s.chars().take(max_str_chars).collect();
                Value::String(format!("{head}…(+{} chars)", char_len - max_str_chars))
            } else {
                v.clone()
            }
        }
        Value::Array(arr) => {
            if arr.len() > array_keep + 2 {
                let mut out = Vec::with_capacity(array_keep + 2);
                for item in arr.iter().take(array_keep) {
                    out.push(compact_json_value(item, array_keep, max_str_chars, depth + 1));
                }
                let omitted = arr.len() - array_keep - 1;
                out.push(json!({ "__omitted__": omitted }));
                if let Some(last) = arr.last() {
                    out.push(compact_json_value(last, array_keep, max_str_chars, depth + 1));
                }
                Value::Array(out)
            } else {
                Value::Array(
                    arr.iter()
                        .map(|item| compact_json_value(item, array_keep, max_str_chars, depth + 1))
                        .collect(),
                )
            }
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            let max_keys = 32usize;
            for (i, (k, val)) in map.iter().enumerate() {
                if i >= max_keys {
                    out.insert("__omitted_keys__".to_string(), json!(map.len() - max_keys));
                    break;
                }
                out.insert(
                    k.clone(),
                    compact_json_value(val, array_keep, max_str_chars, depth + 1),
                );
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

fn split_cmd_wrapper_and_json(raw: &str) -> (&str, &str, &str) {
    let mut prefix = "";
    let mut body = raw;
    if let Some(idx) = body.find("Command output:\n") {
        if idx <= 120 {
            let split_at = idx + "Command output:\n".len();
            prefix = &body[..split_at];
            body = &body[split_at..];
        }
    }
    let mut suffix = "";
    if let Some(idx) = body.rfind("\n--- stderr ---") {
        suffix = &body[idx..];
        body = &body[..idx];
    }
    let trimmed = body.trim();
    // Unwrap fenced ```json ... ``` blocks commonly returned by MCP tools
    if let Some(fence_pos) = trimmed.find("```json") {
        if fence_pos <= 240 {
            let after_fence = &trimmed[fence_pos + "```json".len()..];
            let after_nl = after_fence.trim_start_matches(['\r', '\n']);
            if let Some(end_fence) = after_nl.rfind("```") {
                let inner = after_nl[..end_fence].trim();
                if (inner.starts_with('{') && inner.ends_with('}'))
                    || (inner.starts_with('[') && inner.ends_with(']'))
                {
                    return (prefix, inner, suffix);
                }
            }
        }
    }
    // Unwrap short MCP/header preamble before top-level JSON object/array
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        if let Some(pos) = trimmed.find(['{', '[']) {
            if pos <= 200 {
                let candidate = trimmed[pos..].trim();
                let matching = (candidate.starts_with('{') && candidate.ends_with('}'))
                    || (candidate.starts_with('[') && candidate.ends_with(']'));
                if matching {
                    return (&trimmed[..pos], candidate, suffix);
                }
            }
        }
    }
    (prefix, trimmed, suffix)
}

fn is_high_signal_tree_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("error")
        || low.contains("exception")
        || low.contains("failed")
        || low.contains("warning")
        || low.contains("rootwebarea")
        || low.contains("dialog")
        || low.contains("alert")
        || low.contains("button")
        || low.contains("textbox")
        || low.contains("input")
        || low.contains("focused")
        || low.contains("selected")
        || low.contains("active")
        || low.contains("maincamera")
        || low.contains("canvas")
}

fn compress_indented_tree_output(lines: &[&str], max_chars: usize) -> Option<String> {
    if lines.len() < 45 {
        return None;
    }
    let non_empty: Vec<&str> = lines.iter().copied().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.len() < 40 {
        return None;
    }
    let mut indented_count = 0usize;
    let mut tree_marker_count = 0usize;
    let mut total_indent = 0usize;
    for l in &non_empty {
        let indent = l.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        if indent >= 2 {
            indented_count += 1;
            total_indent += indent;
        }
        let t = l.trim_start();
        if t.starts_with("uid=")
            || t.starts_with("- ")
            || t.starts_with("├─")
            || t.starts_with("└─")
            || t.starts_with("<")
        {
            tree_marker_count += 1;
        }
    }
    let avg_indent = total_indent / non_empty.len().max(1);
    let is_tree = indented_count * 100 >= non_empty.len() * 45
        && (tree_marker_count >= 15 || avg_indent >= 4);
    if !is_tree {
        return None;
    }

    let mut out = Vec::with_capacity(64);
    out.push(format!(
        "[结构化树/快照折叠] 共 {} 行节点（保留浅层骨架与交互/关键节点）",
        non_empty.len()
    ));
    let mut out_chars = out[0].chars().count();
    let mut skipped_run = 0usize;
    let mut last_indent_kept = 0usize;
    let mut same_indent_streak = 0usize;
    let budget = max_chars.saturating_sub(140).max(900);

    for (idx, &line) in non_empty.iter().enumerate() {
        let indent = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        let is_edge = idx < 5 || idx + 4 >= non_empty.len();
        let high_sig = is_high_signal_tree_line(line);
        let shallow = indent <= 2;

        let keep = if is_edge || shallow {
            same_indent_streak = 0;
            true
        } else if high_sig {
            same_indent_streak = 0;
            indent <= 10
        } else if indent == last_indent_kept {
            same_indent_streak += 1;
            same_indent_streak <= 2
        } else {
            same_indent_streak = 1;
            indent <= 4
        };

        if keep {
            if skipped_run > 0 {
                let marker = format!("  ... [已折叠 {skipped_run} 个深层/同级节点]");
                out_chars += marker.chars().count() + 1;
                out.push(marker);
                skipped_run = 0;
            }
            let capped = truncate_single_long_line(line, 160);
            if out_chars + capped.chars().count() + 1 > budget && idx + 4 < non_empty.len() {
                skipped_run += non_empty.len() - idx - 3;
                break;
            }
            out_chars += capped.chars().count() + 1;
            out.push(capped);
            last_indent_kept = indent;
        } else {
            skipped_run += 1;
        }
    }
    if skipped_run > 0 {
        out.push(format!("  ... [已折叠 {skipped_run} 个深层/同级节点]"));
        for &tail in non_empty.iter().rev().take(2).rev() {
            out.push(truncate_single_long_line(tail, 160));
        }
    }
    let joined = out.join("\n");
    let orig_chars: usize = lines.iter().map(|l| l.chars().count() + 1).sum();
    if joined.chars().count() * 100 >= orig_chars * 78 {
        return None;
    }
    Some(joined)
}

fn compress_json_output(raw: &str, max_chars: usize) -> Option<String> {
    let (prefix, body, suffix) = split_cmd_wrapper_and_json(raw);
    if !((body.starts_with('{') && body.ends_with('}'))
        || (body.starts_with('[') && body.ends_with(']')))
    {
        return None;
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    // Stage 1: lossless whitespace minification (saves ~30-50% tokens with zero data loss)
    let minified = serde_json::to_string(&parsed).ok()?;
    let budget = max_chars.max(1200);
    if minified.chars().count() <= budget {
        return Some(format!("{prefix}{minified}{suffix}"));
    }
    // Stage 2: progressively compact large arrays & ultra-long strings while keeping valid JSON
    for (keep, str_cap) in [(3usize, 220usize), (2, 140), (1, 96)] {
        let compacted = compact_json_value(&parsed, keep, str_cap, 0);
        let serialized = serde_json::to_string(&compacted).ok()?;
        if serialized.chars().count() <= budget + 400 {
            return Some(format!("{prefix}[JSON 压缩] {serialized}{suffix}"));
        }
        if keep == 1 {
            // Hard-cap ultra-deep / wide JSON so it can never bypass max_chars
            let capped = truncate_single_long_line(&serialized, budget);
            return Some(format!("{prefix}[JSON 压缩] {capped}{suffix}"));
        }
    }
    None
}

fn compress_git_log_lines(lines: &[&str], max_chars: usize) -> Option<String> {
    let commit_count = lines
        .iter()
        .filter(|l| l.starts_with("commit ") && l.len() >= 14)
        .count();
    if commit_count < 4 {
        return None;
    }
    let mut entries = Vec::new();
    let mut cur_hash = String::new();
    let mut cur_date = String::new();
    let mut cur_msg = String::new();
    let flush = |h: &mut String, d: &mut String, m: &mut String, out: &mut Vec<String>| {
        if !h.is_empty() {
            let line = if d.is_empty() {
                format!("{h} | {m}")
            } else {
                format!("{h} | {d} | {m}")
            };
            out.push(line);
            h.clear();
            d.clear();
            m.clear();
        }
    };
    for &line in lines {
        if let Some(rest) = line.strip_prefix("commit ") {
            flush(&mut cur_hash, &mut cur_date, &mut cur_msg, &mut entries);
            cur_hash = rest.split_whitespace().next().unwrap_or(rest).chars().take(8).collect();
        } else if let Some(rest) = line.strip_prefix("Date:") {
            cur_date = rest.trim().chars().take(16).collect();
        } else if line.starts_with("Author:") || line.starts_with("Merge:") {
            continue;
        } else if cur_msg.is_empty() && !line.trim().is_empty() {
            cur_msg = line.trim().chars().take(120).collect();
        }
    }
    flush(&mut cur_hash, &mut cur_date, &mut cur_msg, &mut entries);
    if entries.len() < 4 {
        return None;
    }
    let total = entries.len();
    let mut out = format!("[git log 摘要] 共 {total} 个提交\n");
    for e in entries {
        if out.len() + e.len() + 1 > max_chars.saturating_sub(64) {
            out.push_str(&format!("... 其余提交已折叠（共 {total} 条）"));
            break;
        }
        out.push_str(&e);
        out.push('\n');
    }
    Some(out.trim_end().to_string())
}

fn parse_search_hit_line(line: &str) -> Option<(String, String)> {
    // Match strict `path:line:content` while respecting Windows drive prefix `C:\...`
    // and rejecting timestamps (`2026/12/22 20:13:38`), URLs (`http://host:8080/...`),
    // IP:port logs, and tabular columns separated by multiple spaces.
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let search_start = if trimmed.len() >= 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && matches!(trimmed.as_bytes()[2], b'\\' | b'/')
    {
        3
    } else {
        0
    };
    let rel = &trimmed[search_start..];
    let first_colon = rel.find(':')?;
    let file = trimmed[..search_start + first_colon].trim();
    if file.is_empty()
        || file.len() > 240
        || file.contains("  ")
        || file.contains('\t')
        || file.contains("://")
        || file.ends_with("http")
        || file.ends_with("https")
        || (!file.contains('/') && !file.contains('\\') && !file.contains('.'))
    {
        return None;
    }
    // Reject date/time prefixes where the file part ends with ` HH` after a date or whitespace
    if let Some(last_tok) = file.split_whitespace().last() {
        if file.contains(' ')
            && last_tok.len() <= 2
            && last_tok.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
    }
    // Reject bare IPv4 addresses (e.g. `127.0.0.1:8080:...`)
    if file.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    // Reject lines where filename segment has no valid file extension and no path separator
    let base = file.rsplit(['/', '\\']).next().unwrap_or(file);
    if base.is_empty() || base.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let after = &rel[first_colon + 1..];
    let line_end = after.find(':')?;
    let line_num = &after[..line_end];
    if line_num.is_empty()
        || line_num.len() > 7
        || !line_num.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ln_val = line_num.parse::<u64>().ok()?;
    if ln_val == 0 {
        return None;
    }
    // Reject `HH:MM:SS` timestamp patterns (e.g. `20:13:38` where line_num is 2 digits and rest starts with 2 digits)
    let after_second = &after[line_end + 1..];
    if line_num.len() == 2
        && after_second.len() >= 2
        && after_second.as_bytes()[0].is_ascii_digit()
        && after_second.as_bytes()[1].is_ascii_digit()
        && (after_second.len() == 2
            || matches!(after_second.as_bytes()[2], b' ' | b'.' | b',' | b'\t'))
    {
        return None;
    }

    let snippet: String = after_second.trim().chars().take(120).collect();
    Some((file.replace('\\', "/"), format!("L{line_num}: {snippet}")))
}

fn compress_search_hits(lines: &[&str], max_chars: usize) -> Option<String> {
    let non_empty: Vec<&str> = lines.iter().copied().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.len() < 35 {
        return None;
    }
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    let mut matched = 0usize;
    for line in &non_empty {
        if let Some((file, hit)) = parse_search_hit_line(line) {
            matched += 1;
            let entry = grouped.entry(file.clone()).or_insert_with(|| {
                order.push(file);
                Vec::new()
            });
            entry.push(hit);
        }
    }
    if matched * 100 / non_empty.len() < 65 || grouped.len() < 2 {
        return None;
    }
    let mut out = format!("[搜索命中摘要] {} 个文件，共 {matched} 条匹配\n", order.len());
    let mut out_chars = out.chars().count();
    for file in &order {
        let hits = &grouped[file];
        let mut block = format!("=== {file} ({} 处) ===\n", hits.len());
        for h in hits.iter().take(3) {
            block.push_str(&format!("  {h}\n"));
        }
        if hits.len() > 3 {
            block.push_str(&format!("  ... 其余 {} 处已折叠\n", hits.len() - 3));
        }
        let block_chars = block.chars().count();
        if out_chars + block_chars > max_chars.saturating_sub(80) {
            out.push_str(&format!("... 其余文件已折叠（共 {} 个文件）", order.len()));
            break;
        }
        out.push_str(&block);
        out_chars += block_chars;
    }
    Some(out.trim_end().to_string())
}

fn compress_test_lines(lines: &[&str]) -> Option<String> {
    let mut passed = 0usize;
    let mut kept = Vec::new();
    let mut in_fail_block = 0usize;
    for &line in lines {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        let is_pass_line = (low.starts_with("test ") && low.ends_with("... ok"))
            || t.starts_with("✓ ")
            || t.starts_with("PASS ")
            || (t.contains("::") && t.ends_with(" PASSED"));
        if is_pass_line && !low.contains("failed") && !low.contains("error") {
            passed += 1;
            continue;
        }
        if low.contains("failed")
            || low.contains("error")
            || low.contains("panicked")
            || low.contains("assertion")
            || low.contains("traceback")
            || low.starts_with("fail ")
            || low.starts_with("failures:")
            || t.starts_with("× ")
        {
            in_fail_block = 40;
            kept.push(line.to_string());
            continue;
        }
        if in_fail_block > 0 {
            kept.push(line.to_string());
            in_fail_block = in_fail_block.saturating_sub(1);
            continue;
        }
        if low.contains("summary")
            || low.contains("test result:")
            || low.contains("passed,")
            || low.contains("tests:")
            || low.contains("duration")
            || (t.starts_with("===") && t.ends_with("==="))
        {
            kept.push(line.to_string());
        }
    }
    if passed < 6 {
        return None;
    }
    let mut out = format!("[测试摘要] 通过 {passed} 项\n");
    out.push_str(&kept.join("\n"));
    Some(out)
}

pub fn compress_tool_output(
    tool_name: &str,
    hint: &str,
    raw_text: &str,
    max_chars: usize,
    raw_file_hint: Option<&str>,
) -> CompressionResult {
    let orig_chars = raw_text.chars().count();
    let orig_tok = estimate_tokens_simple(raw_text);
    let threshold = max_chars.max(1200);

    // Never double-compress an already-compressed output
    if orig_chars <= threshold || raw_text.contains("[context-monitor 节流压缩") {
        return CompressionResult {
            compressed: raw_text.to_string(),
            original_chars: orig_chars,
            compressed_chars: orig_chars,
            original_tokens: orig_tok,
            compressed_tokens: orig_tok,
            saved_tokens: 0,
            applied: false,
            kind: "passthrough",
        };
    }

    let cleaned = strip_ansi_and_progress(raw_text);
    let raw_lines: Vec<&str> = cleaned.lines().collect();
    let hint_low = format!("{tool_name} {hint}").to_ascii_lowercase();

    let is_cargo_out = raw_lines.iter().take(40).any(|l| {
        let t = l.trim_start();
        t.starts_with("Compiling ")
            || t.starts_with("Checking ")
            || t.starts_with("Running unittests")
            || t.starts_with("Finished ")
    });
    let is_diff_out = raw_lines.iter().take(30).any(|l| l.starts_with("diff --git "));

    // Dispatch cleanly through a single ordered pipeline; specialized compressors fall through on None
    let (kind, candidate) = if is_diff_out {
        if let Some(c) = compress_git_diff_lines(&raw_lines, threshold) {
            ("git_diff", c)
        } else {
            let deduped = collapse_consecutive_duplicates(&raw_lines);
            ("generic", smart_head_anchor_tail(&deduped, threshold))
        }
    } else if let Some(c) = (is_cargo_out || hint_low.contains("cargo"))
        .then(|| compress_cargo_lines(&raw_lines))
        .flatten()
    {
        ("cargo", c)
    } else if let Some(c) = compress_git_log_lines(&raw_lines, threshold) {
        ("git_log", c)
    } else if let Some(c) = compress_json_output(&cleaned, threshold) {
        ("json", c)
    } else if let Some(c) = compress_indented_tree_output(&raw_lines, threshold) {
        ("tree_snapshot", c)
    } else if let Some(c) = compress_path_listing(&raw_lines) {
        ("dir_list", c)
    } else if let Some(c) = compress_search_hits(&raw_lines, threshold) {
        ("search_hits", c)
    } else if let Some(c) = compress_test_lines(&raw_lines) {
        ("test_log", c)
    } else {
        let deduped = collapse_consecutive_duplicates(&raw_lines);
        ("generic", smart_head_anchor_tail(&deduped, threshold))
    };

    // Enforce final cap in case specialized compressor output is still large
    let final_body = if candidate.chars().count() > threshold + 400 {
        let clines: Vec<String> = candidate.lines().map(|s| s.to_string()).collect();
        smart_head_anchor_tail(&clines, threshold)
    } else {
        candidate
    };

    let body_tok = estimate_tokens_simple(&final_body);
    let saved = orig_tok.saturating_sub(body_tok);
    let ratio_pct = if orig_tok > 0 {
        (saved as f64) * 100.0 / (orig_tok as f64)
    } else {
        0.0
    };

    // Guard against low-value rewrites
    if saved < 180 || ratio_pct < 20.0 {
        return CompressionResult {
            compressed: raw_text.to_string(),
            original_chars: orig_chars,
            compressed_chars: orig_chars,
            original_tokens: orig_tok,
            compressed_tokens: orig_tok,
            saved_tokens: 0,
            applied: false,
            kind: "passthrough",
        };
    }

    let final_body_chars = final_body.chars().count();
    let mut footer = format!(
        "\n\n[context-monitor 节流压缩 ({kind}): {:.1}K → {:.1}K chars · 省 ~{} tok ({:.0}%)",
        orig_chars as f64 / 1000.0,
        final_body_chars as f64 / 1000.0,
        saved,
        ratio_pct
    );
    if let Some(path) = raw_file_hint {
        if !path.is_empty() {
            footer.push_str(&format!(" | 完整原文: {}", path.replace('\\', "/")));
        }
    }
    footer.push(']');

    let full_out = format!("{final_body}{footer}");
    let comp_tok = estimate_tokens_simple(&full_out);
    let net_saved = orig_tok.saturating_sub(comp_tok).max(0);
    CompressionResult {
        compressed_chars: full_out.chars().count(),
        compressed: full_out,
        original_chars: orig_chars,
        original_tokens: orig_tok,
        compressed_tokens: comp_tok,
        saved_tokens: net_saved,
        applied: true,
        kind,
    }
}

// ---------------------------------------------------------------------------
// 2. Read Deduplication & Unbounded Large-File Read Guard
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadRecord {
    pub path_key: String,
    pub start_line: u64,
    pub end_line: u64,
    pub byte_offset: u64,
    pub file_size: u64,
    pub file_mtime_ms: u128,
    pub step_idx: i64,
    pub est_tokens: i64,
    #[serde(default)]
    pub dedup_hits: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CappedReadMarker {
    pub step_idx: i64,
    pub path_key: String,
    pub cap_lines: u64,
    #[serde(default)]
    pub saved_tokens: i64,
    #[serde(default)]
    pub total_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ReadTrackerState {
    pub compaction_epoch: u64,
    pub records: Vec<ReadRecord>,
    pub pending_caps: Vec<CappedReadMarker>,
}

fn tracker_kv_key(conv_id: &str) -> String {
    format!("read_tracker:{conv_id}")
}

fn update_read_tracker_atomic<F, R>(conv_id: &str, compaction_epoch: u64, f: F) -> Option<R>
where
    F: FnOnce(&mut ReadTrackerState) -> (bool, R),
{
    if conv_id.is_empty() {
        return None;
    }
    let key = tracker_kv_key(conv_id);
    kv_state_update(&key, |cur_opt| {
        let mut st: ReadTrackerState = cur_opt
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let mut dirty = false;
        if st.compaction_epoch != compaction_epoch {
            st.compaction_epoch = compaction_epoch;
            st.records.clear();
            st.pending_caps.clear();
            dirty = true;
        }
        let (mutated, res) = f(&mut st);
        if dirty || mutated {
            (serde_json::to_string(&st).ok(), res)
        } else {
            (None, res)
        }
    })
}

pub fn is_likely_binary_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff"
            | "mp4" | "mkv" | "mov" | "avi" | "webm" | "mp3" | "wav" | "flac" | "ogg" | "m4a"
            | "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "zst"
            | "exe" | "dll" | "so" | "dylib" | "pdb" | "lib" | "o" | "obj" | "a" | "wasm"
            | "db" | "sqlite" | "sqlite3" | "pb" | "bin" | "dat" | "parquet"
            | "xlsx" | "xls" | "docx" | "doc" | "pptx" | "ppt" | "ttf" | "otf" | "woff" | "woff2"
    )
}

pub fn canonical_path_key(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.ends_with('/') {
        s.pop();
    }
    #[cfg(windows)]
    {
        s = s.to_ascii_lowercase();
    }
    s
}

pub fn extract_read_args(args: &Value) -> Option<(String, u64, u64, u64, bool)> {
    let path = args
        .get("Path")
        .or_else(|| args.get("path"))
        .or_else(|| args.get("AbsolutePath"))
        .and_then(|v| v.as_str())?
        .to_string();
    let has_start = args.get("StartLine").and_then(|v| v.as_u64()).is_some();
    let has_end = args.get("EndLine").and_then(|v| v.as_u64()).is_some();
    let start = args.get("StartLine").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
    let end = args.get("EndLine").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
    let byte_offset = args.get("ByteOffset").and_then(|v| v.as_u64()).unwrap_or(0);
    Some((path, start, end, byte_offset, !has_start && !has_end && byte_offset == 0))
}

pub fn is_exempt_small_config_file(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "skill.md" | "plugin.json" | "hooks.json" | "cargo.toml" | "package.json" | "agents.md" | "gemini.md"
    )
}

/// Read at most `max_scan_bytes` (never loading entire multi-GB files into RAM!) to estimate line count.
pub fn count_file_lines_fast(path: &Path, max_scan_bytes: usize) -> Option<(usize, u64)> {
    if is_likely_binary_extension(path) {
        return None;
    }
    let md = fs::metadata(path).ok()?;
    let size = md.len();
    if size == 0 {
        return Some((0, 0));
    }
    let f = File::open(path).ok()?;
    let to_read = (size as usize).min(max_scan_bytes.max(1024));
    let mut buf = Vec::with_capacity(to_read);
    f.take(to_read as u64).read_to_end(&mut buf).ok()?;
    // Skip binary files (NUL bytes or PDF header magic)
    let sample = &buf[..buf.len().min(512)];
    if sample.contains(&0) || sample.starts_with(b"%PDF-") {
        return None;
    }
    let lines = buf.iter().filter(|&&b| b == b'\n').count() + 1;
    let est_total_lines = if (size as usize) > buf.len() && !buf.is_empty() {
        ((lines as f64) * (size as f64 / buf.len() as f64)).round() as usize
    } else {
        lines
    };
    Some((est_total_lines, size))
}

pub fn check_unbounded_read_cap(args: &Value, cfg: &MonitorConfig) -> Option<(u64, i64, usize)> {
    if !cfg.cap_large_file_reads {
        return None;
    }
    let (path, _start, _end, _off, is_unbounded) = extract_read_args(args)?;
    if !is_unbounded || is_exempt_small_config_file(&path) {
        return None;
    }
    let p = Path::new(&path);
    let (total_lines, size) = count_file_lines_fast(p, 128 * 1024)?;
    let cap = cfg.max_read_lines.clamp(120, 800);
    // Only cap if file meaningfully exceeds cap (e.g. > cap + 60 lines or > 20KB)
    if (total_lines as u64) <= cap + 60 && size < 20_480 {
        return None;
    }
    let capped_bytes = size.min(46_080);
    let kept_ratio = (cap as f64 / (total_lines.max(1) as f64)).min(1.0);
    let saved_bytes = ((capped_bytes as f64) * (1.0 - kept_ratio)).max(0.0);
    let saved_tok = (saved_bytes / 3.6).round() as i64;
    if saved_tok < 220 {
        return None;
    }
    Some((cap, saved_tok, total_lines))
}

pub fn check_or_record_read_dedup(
    conv_id: &str,
    compaction_epoch: u64,
    step_idx: i64,
    args: &Value,
    cfg: &MonitorConfig,
    override_end_line: Option<u64>,
) -> Option<(String, i64, i64)> {
    if !cfg.dedup_file_reads || conv_id.is_empty() {
        return None;
    }
    let (path, start, raw_end, byte_offset, _) = extract_read_args(args)?;
    let p = Path::new(&path);
    if is_likely_binary_extension(p) {
        return None;
    }
    let (file_size, file_mtime_ms) = stat_size_mtime(p)?;
    // Ignore tiny files (< 1.2KB) — not worth deduplicating
    if file_size < 1200 {
        return None;
    }

    // Resolve concrete upper bound so we NEVER record `u64::MAX` or a 46KB-truncated slice as fully read
    let effective_end: u64 = if let Some(cap) = override_end_line {
        cap.max(start)
    } else if raw_end == u64::MAX {
        // Unbounded read: only safe to record if entire file fits safely within read_file's 46KB / 800-line limit
        if file_size > 38_000 {
            return None;
        }
        let (total_lines, _) = count_file_lines_fast(p, 64 * 1024)?;
        if total_lines > 750 {
            return None;
        }
        total_lines.max(start as usize) as u64
    } else {
        // Explicit range: if requested span could hit 46KB byte truncation on a large file, skip recording blindly
        let span = raw_end.saturating_sub(start).saturating_add(1);
        if span > 780 && file_size > 40_000 {
            return None;
        }
        raw_end
    };

    let path_key = canonical_path_key(&path);
    let fname = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&path)
        .to_string();

    update_read_tracker_atomic(conv_id, compaction_epoch, |tracker| {
        // Check if an existing recent record covers [start, effective_end] on unchanged file
        if let Some(prev) = tracker.records.iter_mut().rev().find(|r| {
            r.path_key == path_key
                && r.byte_offset == byte_offset
                && r.file_size == file_size
                && r.file_mtime_ms == file_mtime_ms
                && r.start_line <= start
                && r.end_line >= effective_end
                && step_idx.saturating_sub(r.step_idx) <= 80
                && r.step_idx != step_idx
        }) {
            // Escape hatch: if already deduplicated once and model explicitly insists again with a narrower range, let it through
            let is_narrower_subslice = start > prev.start_line || effective_end < prev.end_line;
            if prev.dedup_hits >= 1 && is_narrower_subslice {
                return (false, None);
            }
            prev.dedup_hits = prev.dedup_hits.saturating_add(1);
            let range_str = format!("L{start}-L{effective_end}");
            let notice = format!(
                "[context-monitor 去重命中] `{fname}` ({range_str}) 自 Step #{} 读取后未发生修改，内容已在上方上下文中，已跳过重复载荷（省 ~{} tok）。若确实需重看请指定更窄的目标行号范围。",
                prev.step_idx, prev.est_tokens
            );
            let notice_tok = estimate_tokens_simple(&notice);
            let saved = prev.est_tokens.saturating_sub(notice_tok).max(0);
            if saved >= 180 {
                return (true, Some((notice, prev.est_tokens, saved)));
            }
            return (false, None);
        }

        // Record concrete read slice
        let span = effective_end.saturating_sub(start).saturating_add(1);
        let effective_bytes = (span.saturating_mul(52)).min(file_size).min(46_080);
        let est_tok = ((effective_bytes as f64) / 3.6).round() as i64;

        tracker.records.push(ReadRecord {
            path_key,
            start_line: start,
            end_line: effective_end,
            byte_offset,
            file_size,
            file_mtime_ms,
            step_idx,
            est_tokens: est_tok,
            dedup_hits: 0,
        });
        if tracker.records.len() > 80 {
            let drop_n = tracker.records.len() - 80;
            tracker.records.drain(0..drop_n);
        }
        (true, None)
    })
    .flatten()
}

pub fn invalidate_read_tracker_path(conv_id: &str, compaction_epoch: u64, args: &Value) {
    if conv_id.is_empty() {
        return;
    }
    let Some(path) = args
        .get("Path")
        .or_else(|| args.get("path"))
        .or_else(|| args.get("TargetFile"))
        .or_else(|| args.get("AbsolutePath"))
        .and_then(|v| v.as_str())
    else {
        return;
    };
    let key = canonical_path_key(path);
    let _ = update_read_tracker_atomic(conv_id, compaction_epoch, |tracker| {
        let before = tracker.records.len();
        tracker.records.retain(|r| r.path_key != key);
        (tracker.records.len() != before, ())
    });
}

pub fn record_pending_read_cap(
    conv_id: &str,
    compaction_epoch: u64,
    step_idx: i64,
    path: &str,
    cap_lines: u64,
    saved_tokens: i64,
    total_lines: usize,
) {
    if conv_id.is_empty() || step_idx < 0 || path.is_empty() {
        return;
    }
    let key = canonical_path_key(path);
    let _ = update_read_tracker_atomic(conv_id, compaction_epoch, |tracker| {
        tracker
            .pending_caps
            .retain(|m| !(m.step_idx == step_idx && m.path_key == key));
        tracker.pending_caps.push(CappedReadMarker {
            step_idx,
            path_key: key,
            cap_lines,
            saved_tokens,
            total_lines,
        });
        if tracker.pending_caps.len() > 24 {
            let drop_n = tracker.pending_caps.len() - 24;
            tracker.pending_caps.drain(0..drop_n);
        }
        (true, ())
    });
}

pub fn take_pending_read_cap(
    conv_id: &str,
    compaction_epoch: u64,
    step_idx: i64,
    path: &str,
) -> Option<CappedReadMarker> {
    if conv_id.is_empty() || path.is_empty() {
        return None;
    }
    let key = canonical_path_key(path);
    update_read_tracker_atomic(conv_id, compaction_epoch, |tracker| {
        if let Some(pos) = tracker
            .pending_caps
            .iter()
            .position(|m| m.step_idx == step_idx && m.path_key == key)
        {
            let marker = tracker.pending_caps.remove(pos);
            (true, Some(marker))
        } else {
            (false, None)
        }
    })
    .flatten()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEntry {
    pub line: usize,
    pub sig: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileOutline {
    pub total_lines: usize,
    pub bytes: u64,
    pub ext: String,
    pub entries: Vec<OutlineEntry>,
}

const OUTLINE_CACHE_NS: &str = "outline_rs";
const MAX_OUTLINE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OUTLINE_ENTRIES_STORED: usize = 2000;

fn is_outline_anchor(ext: &str, line: &str) -> Option<String> {
    let t = line.trim();
    if t.is_empty()
        || t.starts_with("//")
        || t.starts_with("/*")
        || t.starts_with('*')
        || t.starts_with("#!")
    {
        return None;
    }
    let keep = match ext {
        "rs" => {
            t.starts_with("pub fn ")
                || t.starts_with("pub(crate) fn ")
                || t.starts_with("pub(super) fn ")
                || t.starts_with("fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("pub(crate) async fn ")
                || t.starts_with("async fn ")
                || t.starts_with("pub const fn ")
                || t.starts_with("pub unsafe fn ")
                || t.starts_with("pub struct ")
                || t.starts_with("pub(crate) struct ")
                || t.starts_with("struct ")
                || t.starts_with("pub enum ")
                || t.starts_with("enum ")
                || t.starts_with("pub trait ")
                || t.starts_with("trait ")
                || t.starts_with("pub mod ")
                || t.starts_with("mod ")
                || t.starts_with("pub type ")
                || t.starts_with("impl ")
                || t.starts_with("impl<")
        }
        "js" | "ts" | "jsx" | "tsx" | "mjs" | "cjs" => {
            t.starts_with("function ")
                || t.starts_with("async function ")
                || t.starts_with("export function ")
                || t.starts_with("export async function ")
                || t.starts_with("export default ")
                || t.starts_with("export class ")
                || t.starts_with("class ")
                || t.starts_with("export interface ")
                || t.starts_with("interface ")
                || t.starts_with("export type ")
                || t.starts_with("export enum ")
                || ((t.starts_with("export const ") || t.starts_with("const "))
                    && (t.contains("=> {") || t.contains("= async (") || t.contains("= function")))
        }
        "py" => t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class "),
        "go" => t.starts_with("func ") || t.starts_with("type "),
        "cs" | "java" | "kt" => {
            (t.starts_with("public ")
                || t.starts_with("internal ")
                || t.starts_with("protected ")
                || t.starts_with("class ")
                || t.starts_with("interface ")
                || t.starts_with("struct ")
                || t.starts_with("enum ")
                || t.starts_with("record ")
                || t.starts_with("fun "))
                && !t.ends_with(';')
        }
        "c" | "cpp" | "cc" | "h" | "hpp" => {
            t.starts_with("class ")
                || t.starts_with("struct ")
                || t.starts_with("enum ")
                || t.starts_with("namespace ")
                || (t.contains('(')
                    && t.ends_with('{')
                    && !t.starts_with("if ")
                    && !t.starts_with("for ")
                    && !t.starts_with("while ")
                    && !t.starts_with("switch "))
        }
        "md" => t.starts_with("# ") || t.starts_with("## ") || t.starts_with("### "),
        "toml" => t.starts_with('[') && t.ends_with(']') && !t.starts_with("[["),
        "ps1" | "psm1" => {
            let low = t.to_ascii_lowercase();
            low.starts_with("function ")
                || low.starts_with("filter ")
                || low.starts_with("class ")
                || low.starts_with("enum ")
                || low.starts_with("workflow ")
        }
        "vue" | "svelte" => {
            t.starts_with("<script")
                || t.starts_with("<template")
                || t.starts_with("<style")
                || t.starts_with("function ")
                || t.starts_with("async function ")
                || t.starts_with("export function ")
                || t.starts_with("export async function ")
                || t.starts_with("export default ")
                || t.starts_with("export interface ")
                || ((t.starts_with("export const ") || t.starts_with("const "))
                    && (t.contains("=> {") || t.contains("= async (") || t.contains("= function")))
        }
        "sql" => {
            let low = t.to_ascii_lowercase();
            low.starts_with("create table ")
                || low.starts_with("create temp table ")
                || low.starts_with("create view ")
                || low.starts_with("create or replace ")
                || low.starts_with("create index ")
                || low.starts_with("create unique index ")
                || low.starts_with("create function ")
                || low.starts_with("create procedure ")
                || low.starts_with("create trigger ")
                || low.starts_with("alter table ")
        }
        "json" => {
            line.starts_with("  \"")
                && !line.starts_with("   ")
                && t.contains("\":")
        }
        _ => {
            t.starts_with("func ")
                || t.starts_with("type ")
                || t.starts_with("class ")
                || t.starts_with("def ")
        }
    };
    if !keep {
        return None;
    }
    let clean: String = t
        .trim_end_matches('{')
        .trim()
        .chars()
        .take(78)
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn canonical_outline_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.display().to_string();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    normalize_workspace_key(stripped)
}

pub fn get_or_build_file_outline(path: &Path, cfg: &MonitorConfig) -> Option<(FileOutline, bool)> {
    get_or_build_file_outline_with_batch(path, cfg, None)
}

fn get_or_build_file_outline_with_batch(
    path: &Path,
    cfg: &MonitorConfig,
    mut batch: Option<&mut CacheBatchSession>,
) -> Option<(FileOutline, bool)> {
    if is_likely_binary_extension(path) {
        return None;
    }
    let (size, mtime) = stat_size_mtime(path)?;
    if size == 0 || size > MAX_OUTLINE_FILE_BYTES {
        return None;
    }
    let cache_key = canonical_outline_key(path);
    let etag = format!("{size}-{mtime}");

    let cached_val = match batch.as_deref_mut() {
        Some(b) => b.get(OUTLINE_CACHE_NS, &cache_key, &etag),
        None => cache_get_with_cfg(cfg, OUTLINE_CACHE_NS, &cache_key, &etag, true),
    };
    if let Some(cached) = cached_val {
        if let Ok(outline) = serde_json::from_value::<FileOutline>(cached) {
            return Some((outline, true));
        }
    }

    let t0 = Instant::now();
    let raw = fs::read(path).ok()?;
    let sample = &raw[..raw.len().min(512)];
    if sample.contains(&0) || sample.starts_with(b"%PDF-") {
        return None;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = String::from_utf8_lossy(&raw);
    let mut total_lines = 0usize;
    let mut entries = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        total_lines = idx + 1;
        if entries.len() < MAX_OUTLINE_ENTRIES_STORED {
            if let Some(sig) = is_outline_anchor(&ext, line) {
                entries.push(OutlineEntry { line: idx + 1, sig });
            }
        }
    }
    let outline = FileOutline {
        total_lines,
        bytes: size,
        ext,
        entries,
    };
    let compute_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if let Ok(val) = serde_json::to_value(&outline) {
        match batch {
            Some(b) => b.set(OUTLINE_CACHE_NS, &cache_key, &val, &etag, compute_ms.max(0.5)),
            None => cache_set_with_cfg(cfg, OUTLINE_CACHE_NS, &cache_key, &val, &etag, compute_ms.max(0.5)),
        }
    }
    Some((outline, false))
}

pub fn build_capped_read_with_outline(
    path: &Path,
    start_line: u64,
    cap_lines: u64,
    cfg: &MonitorConfig,
) -> Option<String> {
    let (outline, from_cache) = get_or_build_file_outline(path, cfg)?;
    let total = outline.total_lines;
    let start_idx = start_line.saturating_sub(1) as usize;
    let end_idx = (cap_lines as usize).min(total);
    if start_idx >= end_idx || end_idx >= total {
        return None;
    }

    // Stream only the visible [start_line..=end_idx] lines instead of reading the whole file again
    let file = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(16_384, file);
    let mut body = String::with_capacity(16_384);
    body.push_str(&format!("Showing lines {}-{} of {total}\n", start_idx + 1, end_idx));
    let mut buf = Vec::with_capacity(256);
    for ln in 1..=end_idx {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        if ln <= start_idx {
            continue;
        }
        while matches!(buf.last(), Some(b'\n' | b'\r')) {
            buf.pop();
        }
        let line_str = String::from_utf8_lossy(&buf);
        let row = format!("{ln}: {line_str}\n");
        if body.len() + row.len() > 44_000 {
            return None; // Avoid truncating huge single-line/minified content unexpectedly
        }
        body.push_str(&row);
    }

    let mut anchors = Vec::new();
    let mut anchor_chars = 0usize;
    for item in &outline.entries {
        if item.line <= end_idx {
            continue;
        }
        let entry = format!("L{}: {}", item.line, item.sig);
        if anchor_chars + entry.len() + 1 > 950 || anchors.len() >= 20 {
            break;
        }
        anchor_chars += entry.len() + 1;
        anchors.push(entry);
    }

    if anchors.is_empty() {
        body.push_str(&format!(
            "\n[context-monitor 首屏限行: 仅展示 L{}-L{end_idx} / 共 {total} 行；如需后续请按 StartLine/EndLine 精准读取]",
            start_idx + 1
        ));
    } else {
        let cache_tag = if from_cache { " · 缓存命中" } else { "" };
        body.push_str(&format!(
            "\n[context-monitor 未读区间索引 L{}-L{total}{cache_tag} | 可直接跳读目标行段，避免全量翻页]\n{}",
            end_idx + 1,
            anchors.join("\n")
        ));
    }
    Some(body)
}

pub fn format_file_outline_markdown(
    path: &Path,
    outline: &FileOutline,
    from_cache: bool,
    max_entries: usize,
) -> String {
    let cap = max_entries.clamp(5, 200);
    let shown: Vec<String> = outline
        .entries
        .iter()
        .take(cap)
        .map(|e| format!("L{}: {}", e.line, e.sig))
        .collect();
    let omitted = outline.entries.len().saturating_sub(shown.len());
    let mut out = format!(
        "# {} ({} 行 · {} 符号 · {})\n",
        path.display(),
        outline.total_lines,
        outline.entries.len(),
        if from_cache { "缓存命中" } else { "已建索引" }
    );
    if shown.is_empty() {
        out.push_str("(未提取到顶层符号锚点)\n");
    } else {
        out.push_str(&shown.join("\n"));
        out.push('\n');
        if omitted > 0 {
            out.push_str(&format!("... 其余 {omitted} 项已省略\n"));
        }
    }
    out
}

fn is_ignored_map_dir(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "target"
            | "node_modules"
            | "dist"
            | "build"
            | "out"
            | "venv"
            | "__pycache__"
            | "bin"
            | "obj"
            | "vendor"
            | "library"
            | "temp"
            | "logs"
            | "coverage"
            | "packages"
    )
}

fn is_mappable_source_file(path: &Path) -> bool {
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname.ends_with(".min.js")
        || fname.ends_with(".min.css")
        || fname.ends_with(".d.ts")
        || fname == "cargo.lock"
        || fname == "package-lock.json"
    {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "go"
            | "cs"
            | "java"
            | "kt"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "md"
            | "toml"
            | "ps1"
            | "psm1"
            | "vue"
            | "svelte"
            | "sql"
    )
}

fn collect_mappable_files(root: &Path, out: &mut Vec<PathBuf>, max_scan: usize) {
    if out.len() >= max_scan {
        return;
    }
    if root.is_file() {
        if is_mappable_source_file(root) {
            out.push(root.to_path_buf());
        }
        return;
    }
    let Ok(rd) = fs::read_dir(root) else { return };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !is_ignored_map_dir(&name) {
                dirs.push(p);
            }
        } else if ft.is_file() && is_mappable_source_file(&p) {
            files.push(p);
        }
    }
    files.sort();
    dirs.sort();
    for f in files {
        if out.len() >= max_scan {
            return;
        }
        out.push(f);
    }
    for d in dirs {
        if out.len() >= max_scan {
            return;
        }
        collect_mappable_files(&d, out, max_scan);
    }
}

pub fn build_workspace_symbol_map(
    root: &Path,
    query: &str,
    max_files: usize,
    max_symbols_per_file: usize,
    cfg: &MonitorConfig,
) -> Value {
    let t0 = Instant::now();
    let max_files = max_files.clamp(1, 150);
    let max_syms = max_symbols_per_file.clamp(2, 50);
    let q_low = query.trim().to_ascii_lowercase();
    let mut candidates = Vec::new();
    collect_mappable_files(root, &mut candidates, 600);

    let mut cache_hits = 0usize;
    let mut files_indexed = 0usize;
    let mut total_symbols = 0usize;
    let mut matched_files: Vec<(i32, String, usize, Vec<OutlineEntry>, usize)> = Vec::new();

    let mut batch = CacheBatchSession::open(cfg);
    for path in &candidates {
        // Keep symbol map snappy by skipping huge generated files (> 1 MB)
        if stat_size_mtime(path).map(|(s, _)| s).unwrap_or(0) > 1_048_576 {
            continue;
        }
        let Some((outline, from_cache)) =
            get_or_build_file_outline_with_batch(path, cfg, batch.as_mut())
        else {
            continue;
        };
        files_indexed += 1;
        if from_cache {
            cache_hits += 1;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string()
            .replace('\\', "/");
        let rel_display = if rel.is_empty() {
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string()
        } else {
            rel
        };
        let path_hit = !q_low.is_empty() && rel_display.to_ascii_lowercase().contains(&q_low);
        let filtered_entries: Vec<OutlineEntry> = if q_low.is_empty() || path_hit {
            outline.entries.clone()
        } else {
            outline
                .entries
                .iter()
                .filter(|e| e.sig.to_ascii_lowercase().contains(&q_low))
                .cloned()
                .collect()
        };

        if !q_low.is_empty() && !path_hit && filtered_entries.is_empty() {
            continue;
        }
        if q_low.is_empty() && filtered_entries.is_empty() {
            continue;
        }

        let sym_total = filtered_entries.len();
        total_symbols += sym_total;
        let score = if path_hit { 1000 } else { 0 } + (sym_total as i32).min(200);
        matched_files.push((score, rel_display, outline.total_lines, filtered_entries, sym_total));
    }
    if let Some(b) = batch {
        b.flush();
    }

    if !q_low.is_empty() {
        matched_files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    } else {
        matched_files.sort_by(|a, b| a.1.cmp(&b.1));
    }

    let mut md = String::with_capacity(4096);
    let hit_pct = (cache_hits * 100).checked_div(files_indexed).unwrap_or(0);
    md.push_str(&format!(
        "[工作区符号地图 | {} | {} 文件({}命中) | 缓存 {}/{} ({}%) | {:.1}ms{}]\n",
        root.display(),
        files_indexed,
        matched_files.len(),
        cache_hits,
        files_indexed,
        hit_pct,
        t0.elapsed().as_secs_f64() * 1000.0,
        if q_low.is_empty() {
            String::new()
        } else {
            format!(" | 过滤: {query}")
        }
    ));

    let mut shown_files = 0usize;
    let mut json_files = Vec::new();
    const MAX_MAP_CHARS: usize = 6800;

    for (_, rel, total_lines, entries, sym_total) in matched_files.iter().take(max_files) {
        let syms_preview: Vec<String> = entries
            .iter()
            .take(max_syms)
            .map(|e| format!("L{} {}", e.line, e.sig))
            .collect();
        let more = sym_total.saturating_sub(syms_preview.len());
        let mut block = format!("\n## {rel} ({total_lines}行)\n");
        if syms_preview.is_empty() {
            block.push_str("  (仅路径匹配，无顶层符号)\n");
        } else {
            for s in &syms_preview {
                block.push_str("  ");
                block.push_str(s);
                block.push('\n');
            }
            if more > 0 {
                block.push_str(&format!("  ... +{more} 符号\n"));
            }
        }
        if md.len() + block.len() > MAX_MAP_CHARS && shown_files > 0 {
            let rem = matched_files.len().saturating_sub(shown_files);
            md.push_str(&format!(
                "\n... 已达紧凑输出上限，其余 {rem} 个文件已省略（可加 --query <关键词> 精准聚焦）\n"
            ));
            break;
        }
        md.push_str(&block);
        shown_files += 1;
        json_files.push(json!({
            "path": rel,
            "totalLines": total_lines,
            "symbolCount": sym_total,
            "symbols": entries.iter().take(max_syms).collect::<Vec<_>>()
        }));
    }

    if shown_files == 0 {
        md.push_str("(未找到匹配的源码文件或符号)\n");
    }

    let est_tokens = estimate_tokens_simple(&md);
    json!({
        "ok": true,
        "root": root.display().to_string(),
        "query": query,
        "filesScanned": files_indexed,
        "filesMatched": matched_files.len(),
        "filesShown": shown_files,
        "totalSymbols": total_symbols,
        "cacheHits": cache_hits,
        "cacheHitPct": hit_pct,
        "elapsedMs": (t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
        "estTokens": est_tokens,
        "files": json_files,
        "markdown": md
    })
}

// ---------------------------------------------------------------------------
// 5. Static KV-Cache-Friendly Efficiency Prompt (SessionStart)
// ---------------------------------------------------------------------------

pub fn build_efficiency_prompt(profile: &str) -> &'static str {
    match profile {
        "aggressive" => {
            "[Token Saver · 极限省流] 1) 独立读/查工具务必单轮并行批处理，严禁逐个串行；2) 读代码必须带 StartLine/EndLine 精准切片，严禁重复读取未改文件；3) 命令自带精简过滤(-q/Select-Object/只看报错)；4) 回复极简直给结论与改动点，严禁复述已写入代码或长日志。"
        }
        "balanced" => {
            "[Token Saver · 均衡省流] 1) 独立工具尽量并行批量调用以减少上下文重发轮次；2) 大文件优先按行号区间定向读取，避免重复全量重读；3) 终端命令优先过滤冗余日志；4) 回复精炼直给结论，不复述完整代码。"
        }
        _ => "",
    }
}

// ---------------------------------------------------------------------------
// 6. Token Waste Diagnostics (Static Overhead + Dynamic Session Audit)
// ---------------------------------------------------------------------------

pub fn build_token_diagnostics(snap: &Value, cfg: &MonitorConfig) -> Value {
    let mut tips: Vec<Value> = Vec::new();
    let used = snap.pointer("/window/usedTokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let turns = snap.pointer("/window/turnCount").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
    let cache_hit = snap.pointer("/window/cacheHitPct").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let think_share = snap.pointer("/performance/thinkingSharePct").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let fixed = snap.pointer("/breakdown/fixedOverheadTokens").and_then(|v| v.as_i64()).unwrap_or(0);
    let plugins_cnt = snap
        .pointer("/audit/enabledPlugins")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    if used >= 180_000 {
        tips.push(json!({
            "severity": "high",
            "title": "逼近 Gemini 200K 阶梯涨价红线",
            "detail": format!("当前上下文已达 {:.1}K tok；超过 200K 后输入/输出单价翻倍，且每多 1 轮均重发全量历史。建议立即执行无损压缩续接。", used as f64 / 1000.0),
            "estSaveTokens": used.saturating_mul(60) / 100
        }));
    }

    if turns >= 3 && cache_hit < 65.0 {
        tips.push(json!({
            "severity": "warn",
            "title": format!("Prompt 缓存命中率偏低 ({:.1}%)", cache_hit),
            "detail": "Gemini 隐式缓存可降低 75%~90% 输入费用。避免会话中途频繁切换模型或修改系统规则，尽量保持前缀稳定。",
            "estSaveTokens": (used as f64 * 0.45).round() as u64
        }));
    }

    if fixed >= 18_000 {
        tips.push(json!({
            "severity": "warn",
            "title": format!("每轮固定系统/扩展税偏高 ({:.1}K tok)", fixed as f64 / 1000.0),
            "detail": format!("当前已启用 {plugins_cnt} 个插件与常驻规则，按 {turns} 轮会话累计产生 ~{:.1}K 固定输入开销。建议停用不常用插件/MCP 或精简常驻规则。", (fixed as u64 * turns) as f64 / 1000.0),
            "estSaveTokens": (fixed.saturating_sub(12_000).max(0) as u64) * turns.max(5)
        }));
    }

    if think_share >= 55.0 {
        tips.push(json!({
            "severity": "info",
            "title": format!("思考 Token 占比达 {:.1}%", think_share),
            "detail": "思考 Token 按高价 Output 计费。简单查询、日志分析或批量改动建议切至 Flash / Low-Thinking 档位。",
            "estSaveTokens": snap.pointer("/performance/thinkingTokens").and_then(|v| v.as_u64()).unwrap_or(0) / 2
        }));
    }

    // Check top tool bloat
    if let Some(tools) = snap.get("toolStats").and_then(|v| v.as_array()) {
        for t in tools.iter().take(2) {
            let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let res_tok = t.get("resultTokens").and_then(|v| v.as_u64()).unwrap_or(0);
            if res_tok >= 8_000 && matches!(name, "run_command" | "read_file" | "call_mcp_tool") {
                tips.push(json!({
                    "severity": "warn",
                    "title": format!("`{name}` 返回载荷偏大 ({:.1}K tok)", res_tok as f64 / 1000.0),
                    "detail": if cfg.token_saver_enabled {
                        "节流引擎已开启，将自动压缩超长输出并折叠重复读取；建议继续保持「均衡/极限省流」档位。"
                    } else {
                        "当前 Token 节流引擎未开启！启用后可自动语义压缩大输出与重复读，预计直降 60%~85%。"
                    },
                    "estSaveTokens": (res_tok * 65) / 100
                }));
            }
        }
    }

    if !cfg.token_saver_enabled || cfg.token_saver_profile == "off" {
        tips.push(json!({
            "severity": "high",
            "title": "Token 节流引擎当前处于关闭状态",
            "detail": "推荐切换为「均衡省流」档位，自动开启命令语义压缩、重复读去重、大文件首屏限行与精准记忆门控。",
            "estSaveTokens": (used / 3).max(5000)
        }));
    }

    tips.sort_by(|a, b| {
        b.get("estSaveTokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .cmp(&a.get("estSaveTokens").and_then(|v| v.as_u64()).unwrap_or(0))
    });

    json!({
        "profile": cfg.token_saver_profile,
        "enabled": cfg.token_saver_enabled,
        "tips": tips.into_iter().take(5).collect::<Vec<_>>()
    })
}
