use serde_json::{json, Map, Value};
use std::path::Path;

pub fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut res: u64 = 0;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        res |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(res);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

pub fn skip_wire(buf: &[u8], pos: &mut usize, wire: u64) {
    match wire {
        0 => {
            let _ = read_varint(buf, pos);
        }
        1 => *pos = (*pos).saturating_add(8).min(buf.len()),
        2 => {
            if let Some(len) = read_varint(buf, pos) {
                *pos = (*pos).saturating_add(len as usize).min(buf.len());
            } else {
                *pos = buf.len();
            }
        }
        5 => *pos = (*pos).saturating_add(4).min(buf.len()),
        _ => *pos = buf.len(),
    }
}

fn is_printable_text(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    s.chars().all(|c| {
        matches!(c, '\t' | '\n' | '\r')
            || (c >= ' ' && c <= '~')
            || (c >= '\u{00a0}' && c <= '\u{fffc}')
    })
}

fn looks_like_text_prefix(s: &str) -> bool {
    let prefix: String = s.chars().take(36).collect();
    if prefix.is_empty() {
        return true;
    }
    prefix.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '_' | '-' | '.' | '/' | ':' | '\\' | '<' | '>' | '{' | '}' | '[' | ']' | '"' | '\''
                    | ' ' | '\n' | '\t' | '#' | '`' | '*' | '@' | ',' | ';' | '|' | '+' | '=' | '?'
                    | '(' | ')' | '!'
            )
            || ('\u{4e00}'..='\u{9fa5}').contains(&c)
    })
}

fn add_field(out: &mut Map<String, Value>, field: u64, val: Value) {
    let key = field.to_string();
    match out.get_mut(&key) {
        None => {
            out.insert(key, val);
        }
        Some(Value::Array(arr)) => {
            arr.push(val);
        }
        Some(existing) => {
            let prev = existing.take();
            *existing = Value::Array(vec![prev, val]);
        }
    }
}

pub fn decode_proto(buf: &[u8], depth: usize, max_depth: usize, allow_truncated: bool) -> Result<Value, ()> {
    if buf.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let mut pos = 0usize;
    let mut out = Map::new();

    while pos < buf.len() {
        let Some(tag) = read_varint(buf, &mut pos) else {
            if allow_truncated {
                break;
            }
            return Err(());
        };
        let field = tag >> 3;
        let wire = tag & 7;
        if field == 0 {
            if allow_truncated {
                break;
            }
            return Err(());
        }
        match wire {
            0 => {
                let Some(v) = read_varint(buf, &mut pos) else {
                    if allow_truncated {
                        break;
                    }
                    return Err(());
                };
                add_field(&mut out, field, json!(v));
            }
            1 => {
                if pos + 8 > buf.len() {
                    if allow_truncated {
                        break;
                    }
                    return Err(());
                }
                pos += 8;
            }
            2 => {
                let Some(len_u64) = read_varint(buf, &mut pos) else {
                    if allow_truncated {
                        break;
                    }
                    return Err(());
                };
                let len = len_u64 as usize;
                let is_trunc = pos.saturating_add(len) > buf.len();
                if is_trunc && !allow_truncated {
                    return Err(());
                }
                let sub = if is_trunc {
                    &buf[pos..]
                } else {
                    &buf[pos..pos + len]
                };
                pos = if is_trunc { buf.len() } else { pos + len };

                let parsed = if depth < max_depth && !sub.is_empty() && sub.len() < 65536 {
                    decode_proto(sub, depth + 1, max_depth, is_trunc).ok()
                } else {
                    None
                };

                if !is_trunc && len <= 16384 {
                    if let Ok(s) = std::str::from_utf8(sub) {
                        let parsed_empty = parsed
                            .as_ref()
                            .and_then(|v| v.as_object())
                            .map(|m| m.is_empty())
                            .unwrap_or(true);
                        if is_printable_text(s) && (parsed_empty || looks_like_text_prefix(s)) {
                            add_field(&mut out, field, Value::String(s.to_string()));
                            continue;
                        }
                    }
                }

                if let Some(p) = parsed {
                    if p.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                        add_field(&mut out, field, p);
                        continue;
                    }
                }

                if is_trunc {
                    let s = String::from_utf8_lossy(sub);
                    let trimmed = s.trim_end_matches('\u{FFFD}');
                    if trimmed.chars().count() >= 4 && is_printable_text(trimmed) {
                        add_field(&mut out, field, Value::String(trimmed.to_string()));
                        continue;
                    }
                } else {
                    add_field(&mut out, field, json!({ "__byteLen": len }));
                }
            }
            5 => {
                if pos + 4 > buf.len() {
                    if allow_truncated {
                        break;
                    }
                    return Err(());
                }
                pos += 4;
            }
            _ => {
                if allow_truncated {
                    break;
                }
                return Err(());
            }
        }
    }
    Ok(Value::Object(out))
}

pub fn decode_proto_lenient(buf: &[u8], max_depth: usize, allow_truncated: bool) -> Value {
    decode_proto(buf, 0, max_depth, allow_truncated).unwrap_or_else(|_| json!({}))
}

pub fn as_array<'a>(v: Option<&'a Value>) -> Vec<&'a Value> {
    match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(single) => vec![single],
    }
}

pub fn dur_to_sec(v: Option<&Value>) -> f64 {
    let Some(obj) = v.and_then(|x| x.as_object()) else {
        return 0.0;
    };
    let sec = obj.get("1").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let nanos = obj.get("2").and_then(|x| x.as_f64()).unwrap_or(0.0);
    (sec + nanos / 1e9).max(0.0)
}

pub fn parse_gen_usage_fast(buf: &[u8]) -> u64 {
    let mut outer = 0usize;
    while outer < buf.len() {
        let Some(tag) = read_varint(buf, &mut outer) else {
            break;
        };
        if tag == 0 {
            break;
        }
        let field = tag >> 3;
        let wire = tag & 7;
        if field == 1 && wire == 2 {
            let Some(len1) = read_varint(buf, &mut outer) else {
                break;
            };
            let end1 = outer.saturating_add(len1 as usize).min(buf.len());
            let mut mid = outer;
            while mid < end1 {
                let Some(t2) = read_varint(buf, &mut mid) else {
                    break;
                };
                if t2 == 0 {
                    break;
                }
                let f2 = t2 >> 3;
                let w2 = t2 & 7;
                if f2 == 4 && w2 == 2 {
                    let Some(len4) = read_varint(buf, &mut mid) else {
                        break;
                    };
                    let end4 = mid.saturating_add(len4 as usize).min(end1);
                    let mut inner = mid;
                    let mut uncached = 0u64;
                    let mut out_tok = 0u64;
                    let mut cache = 0u64;
                    while inner < end4 {
                        let Some(t3) = read_varint(buf, &mut inner) else {
                            break;
                        };
                        if t3 == 0 {
                            break;
                        }
                        let f3 = t3 >> 3;
                        let w3 = t3 & 7;
                        if w3 == 0 {
                            if let Some(v) = read_varint(buf, &mut inner) {
                                match f3 {
                                    2 => uncached = v,
                                    3 => out_tok = v,
                                    5 => cache = v,
                                    _ => {}
                                }
                            }
                        } else {
                            skip_wire(buf, &mut inner, w3);
                        }
                    }
                    return uncached.saturating_add(cache).saturating_add(out_tok);
                }
                skip_wire(buf, &mut mid, w2);
            }
            outer = end1;
        } else {
            skip_wire(buf, &mut outer, wire);
        }
    }
    0
}

#[derive(Debug, Clone)]
pub struct Step132Head {
    pub call_id: String,
    pub tool_name: String,
    pub args_prefix: String,
    pub declared_arg_bytes: i64,
    pub declared_sig_bytes: i64,
    pub result_prefix: String,
    pub declared_result_bytes: i64,
}

pub fn parse_step132_head_fast(buf: &[u8]) -> Option<Step132Head> {
    if buf.is_empty() {
        return None;
    }
    let mut call_id = String::new();
    let mut tool_name = String::new();
    let mut args_prefix = String::new();
    let mut declared_arg_bytes: i64 = -1;
    let mut declared_sig_bytes: i64 = 0;
    let mut result_prefix = String::new();
    let mut declared_result_bytes: i64 = -1;

    let mut top = 0usize;
    while top < buf.len() {
        let Some(tag) = read_varint(buf, &mut top) else {
            break;
        };
        if tag == 0 {
            break;
        }
        let f = tag >> 3;
        let w = tag & 7;
        if f == 5 && w == 2 {
            let Some(len5) = read_varint(buf, &mut top) else {
                break;
            };
            let end5 = top.saturating_add(len5 as usize).min(buf.len());
            let mut m5 = top;
            while m5 < end5 {
                let Some(t5) = read_varint(buf, &mut m5) else {
                    break;
                };
                if t5 == 0 {
                    break;
                }
                let f5 = t5 >> 3;
                let w5 = t5 & 7;
                if f5 == 4 && w5 == 2 {
                    let Some(len4) = read_varint(buf, &mut m5) else {
                        break;
                    };
                    let end4 = m5.saturating_add(len4 as usize).min(end5);
                    let mut m4 = m5;
                    while m4 < end4 {
                        let Some(t4) = read_varint(buf, &mut m4) else {
                            break;
                        };
                        if t4 == 0 {
                            break;
                        }
                        let f4 = t4 >> 3;
                        let w4 = t4 & 7;
                        if w4 == 2 && matches!(f4, 1 | 2 | 3 | 7) {
                            let Some(l) = read_varint(buf, &mut m4) else {
                                break;
                            };
                            let lu = l as usize;
                            let avail_end = m4.saturating_add(lu).min(buf.len());
                            match f4 {
                                1 => call_id = String::from_utf8_lossy(&buf[m4..avail_end]).into_owned(),
                                2 => tool_name = String::from_utf8_lossy(&buf[m4..avail_end]).into_owned(),
                                3 => {
                                    declared_arg_bytes = l as i64;
                                    let p_end = avail_end.min(m4.saturating_add(1024));
                                    args_prefix = String::from_utf8_lossy(&buf[m4..p_end]).into_owned();
                                }
                                7 => declared_sig_bytes = l as i64,
                                _ => {}
                            }
                            m4 = m4.saturating_add(lu);
                        } else {
                            skip_wire(buf, &mut m4, w4);
                        }
                    }
                    m5 = m5.saturating_add(len4 as usize);
                } else {
                    skip_wire(buf, &mut m5, w5);
                }
            }
            top = top.saturating_add(len5 as usize);
        } else if f == 140 && w == 2 {
            let Some(len140) = read_varint(buf, &mut top) else {
                break;
            };
            let end140 = top.saturating_add(len140 as usize).min(buf.len());
            let mut m140 = top;
            while m140 < end140 {
                let Some(t140) = read_varint(buf, &mut m140) else {
                    break;
                };
                if t140 == 0 {
                    break;
                }
                let f140 = t140 >> 3;
                let w140 = t140 & 7;
                if f140 == 2 && w140 == 2 {
                    let Some(len2) = read_varint(buf, &mut m140) else {
                        break;
                    };
                    let end2 = m140.saturating_add(len2 as usize).min(end140);
                    let mut m2 = m140;
                    while m2 < end2 {
                        let Some(t2) = read_varint(buf, &mut m2) else {
                            break;
                        };
                        if t2 == 0 {
                            break;
                        }
                        let f2 = t2 >> 3;
                        let w2 = t2 & 7;
                        if f2 == 1 && w2 == 2 {
                            let Some(l_out) = read_varint(buf, &mut m2) else {
                                break;
                            };
                            declared_result_bytes = l_out as i64;
                            let avail_end = m2.saturating_add((l_out as usize).min(1024)).min(buf.len());
                            result_prefix = String::from_utf8_lossy(&buf[m2..avail_end]).into_owned();
                            m2 = m2.saturating_add(l_out as usize);
                        } else {
                            skip_wire(buf, &mut m2, w2);
                        }
                    }
                    m140 = m140.saturating_add(len2 as usize);
                } else {
                    skip_wire(buf, &mut m140, w140);
                }
            }
            top = top.saturating_add(len140 as usize);
        } else {
            skip_wire(buf, &mut top, w);
        }
    }

    if tool_name.is_empty() {
        None
    } else {
        Some(Step132Head {
            call_id,
            tool_name,
            args_prefix,
            declared_arg_bytes,
            declared_sig_bytes,
            result_prefix,
            declared_result_bytes,
        })
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct UserMedia {
    pub mime_type: String,
    pub name: String,
    pub path: String,
}

pub fn extract_user_input(p: &Value) -> (String, Vec<UserMedia>) {
    let Some(u) = p.get("19").and_then(|v| v.as_object()) else {
        return (String::new(), Vec::new());
    };
    let from_f3: Vec<&str> = as_array(u.get("3"))
        .into_iter()
        .filter_map(|x| x.get("1").and_then(|s| s.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    let f3_joined = from_f3.join("\n");

    let text = u
        .get("2")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            if !f3_joined.trim().is_empty() {
                Some(f3_joined)
            } else {
                None
            }
        })
        .or_else(|| u.get("1").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();

    let mut media = Vec::new();
    for m in as_array(u.get("9")) {
        let Some(mo) = m.as_object() else { continue };
        let mime_type = mo.get("1").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let name_raw = mo.get("4").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let norm_path = mo
            .get("5")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .replace('\\', "/");
        if !norm_path.is_empty() || !name_raw.is_empty() {
            let name = if !name_raw.is_empty() {
                name_raw
            } else {
                Path::new(&norm_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string()
            };
            media.push(UserMedia {
                mime_type,
                name,
                path: norm_path,
            });
        }
    }
    (text, media)
}

pub struct StepErrorInfo {
    pub error_id: String,
    pub summary: String,
    pub detail: String,
}

pub fn extract_step_error(p: &Value, step_idx: i64) -> Option<StepErrorInfo> {
    let err_obj = p.get("24")?.get("3")?.as_object()?;
    let summary = err_obj.get("1").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let detail = err_obj
        .get("2")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| err_obj.get("9").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()))
        .unwrap_or("")
        .trim()
        .to_string();
    if summary.is_empty() && detail.is_empty() {
        return None;
    }
    let traj_id = p
        .get("5")
        .and_then(|v| v.get("20"))
        .and_then(|v| v.get("1"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let error_id = err_obj
        .get("6")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| {
            if !traj_id.is_empty() {
                format!("{traj_id}-{step_idx}")
            } else {
                String::new()
            }
        });
    Some(StepErrorInfo {
        error_id,
        summary,
        detail,
    })
}
