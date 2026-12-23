use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::reader::{Reader, ReaderContext};
use super::shared::{
    MAX_READER_FILE_BYTES, ReaderResult, ReaderWarning, as_string, date_parse_ms, file_mtime_iso,
    file_stem_name, finite_number, is_record, list_files, optional_cell, parse_timestamp_to_iso,
    read_json, read_text_file, reparse_iso, required_cell,
};
use crate::types::{TokenCounts, UsageEvent};

const TURN_FIGURES_MARKER: &str = "\"agent_turn_figures\"";

/// The droid reader wired into the harness registry.
pub struct DroidReader;

impl Reader for DroidReader {
    fn harness_id(&self) -> &'static str {
        "droid"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let root = droid_sessions_root(ctx.env("DROID_SESSIONS_DIR"), ctx.home());
        read_droid(&root)
    }
}

/// Resolve the droid sessions root.
pub fn droid_sessions_root(override_dir: Option<&str>, home: &Path) -> PathBuf {
    if let Some(v) = override_dir
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    home.join(".factory").join("sessions")
}

fn normalize_model(model: &str) -> String {
    // strip a leading "custom:" then remove any "[...]" bracketed segments
    let without_custom = strip_prefix_custom(model);
    let without_brackets = remove_brackets(&without_custom);
    let trimmed = without_brackets.trim();
    // replace runs of "." and whitespace with "-"
    let mut collapsed = String::with_capacity(trimmed.len());
    let mut prev_dash = false;
    for c in trimmed.chars() {
        if c == '.' || c.is_whitespace() {
            if !prev_dash {
                collapsed.push('-');
            }
            prev_dash = true;
        } else {
            collapsed.push(c);
            prev_dash = false;
        }
    }
    // collapse consecutive dashes, strip leading/trailing dash, lowercase
    let mut result = String::with_capacity(collapsed.len());
    let mut last_dash = false;
    for c in collapsed.chars() {
        if c == '-' {
            if !last_dash {
                result.push('-');
            }
            last_dash = true;
        } else {
            result.push(c);
            last_dash = false;
        }
    }
    result.trim_matches('-').to_lowercase()
}

fn strip_prefix_custom(model: &str) -> String {
    model.strip_prefix("custom:").unwrap_or(model).to_owned()
}

fn remove_brackets(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    let mut depth = 0usize;
    for c in model.chars() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
            }
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Extracts `Model:\s*([^"\\[]+)` from a `.jsonl` transcript and normalizes it.
fn model_from_jsonl_text(content: &str) -> Option<String> {
    let idx = content.find("Model:")?;
    let after = &content[idx + "Model:".len()..];
    let after = after.trim_start_matches([' ', '\t']);
    // capture group [^"\\[]+ : up to (but excluding) '"', '\\', or '['
    let end = after.find(['"', '\\', '[']).unwrap_or(after.len());
    let captured = &after[..end];
    Some(normalize_model(captured))
}

fn provider_model(provider: Option<&str>) -> String {
    match provider.map(str::to_lowercase).as_deref() {
        Some("anthropic") | Some("claude") => "claude-unknown".to_owned(),
        Some("openai") => "gpt-unknown".to_owned(),
        Some("google") | Some("gemini") => "gemini-unknown".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn has_subagent_tag(raw: &Value) -> bool {
    raw.get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| {
            tags.iter()
                .any(|t| t.get("name").and_then(Value::as_str) == Some("subagent"))
        })
}

fn finite_number_of(usage: &Value, key: &str) -> u64 {
    usage
        .get(key)
        .and_then(finite_number)
        .unwrap_or(0.0)
        .max(0.0) as u64
}

fn parse_strict_tokens(usage: &Value) -> Option<TokenCounts> {
    if !is_record(usage) {
        return None;
    }
    let input = required_cell(usage.get("inputTokens"))?;
    let output = required_cell(usage.get("outputTokens"))?;
    let cache_read = optional_cell(usage.get("cacheReadTokens"))?;
    let cache_write = optional_cell(usage.get("cacheCreationTokens"))?;
    let reasoning = optional_cell(usage.get("thinkingTokens"))?;
    Some(TokenCounts {
        input,
        output,
        cache_read,
        cache_write,
        cache_write1h: None,
        reasoning,
    })
}

fn add_tokens_saturating(acc: &mut TokenCounts, add: &TokenCounts) {
    acc.input = acc.input.saturating_add(add.input);
    acc.output = acc.output.saturating_add(add.output);
    acc.cache_read = acc.cache_read.saturating_add(add.cache_read);
    acc.cache_write = acc.cache_write.saturating_add(add.cache_write);
    acc.reasoning = acc.reasoning.saturating_add(add.reasoning);
}

fn saturating_sub_tokens(total: &TokenCounts, accounted: &TokenCounts) -> TokenCounts {
    TokenCounts {
        input: total.input.saturating_sub(accounted.input),
        output: total.output.saturating_sub(accounted.output),
        cache_read: total.cache_read.saturating_sub(accounted.cache_read),
        cache_write: total.cache_write.saturating_sub(accounted.cache_write),
        cache_write1h: None,
        reasoning: total.reasoning.saturating_sub(accounted.reasoning),
    }
}

fn has_any_tokens(t: &TokenCounts) -> bool {
    t.input > 0 || t.output > 0 || t.cache_read > 0 || t.cache_write > 0 || t.reasoning > 0
}

#[derive(Default)]
struct SessionFiles {
    settings: Option<String>,
    jsonl: Option<String>,
}

struct SidecarData {
    session_id: Option<String>,
    timestamp: String,
    modified: i64,
    model: Option<String>,
    provider_lock: Option<String>,
    subagent: bool,
    tokens: TokenCounts,
}

#[derive(Deserialize)]
struct JsonlStamp {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    timestamp: Option<Value>,
    #[serde(rename = "turnId")]
    turn_id: Option<String>,
    #[serde(rename = "answerMessageId")]
    answer_message_id: Option<String>,
}

struct OutcomeMeta {
    timestamp: Option<String>,
    answer_message_id: Option<String>,
}

struct RawFigure {
    line_no: usize,
    value: Value,
    prev_ts: Option<String>,
    next_ts: Option<String>,
}

struct ParsedJsonl {
    session_start_id: Option<String>,
    msg_ts_by_id: HashMap<String, String>,
    outcomes_by_turn: HashMap<String, OutcomeMeta>,
    figures: Vec<RawFigure>,
}

fn parse_sidecar(
    file: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Option<SidecarData> {
    let raw = match read_json(file) {
        Some(v) => v,
        None => {
            skipped.push(file.to_owned());
            warnings.push(ReaderWarning {
                message: format!("skipping unreadable droid session {file}\n"),
            });
            return None;
        }
    };
    let usage = if is_record(&raw) {
        raw.get("tokenUsage")
    } else {
        None
    };
    let usage = match usage {
        Some(u) if is_record(u) => u,
        _ => {
            skipped.push(file.to_owned());
            warnings.push(ReaderWarning {
                message: format!("skipping malformed droid session {file}\n"),
            });
            return None;
        }
    };
    let input = usage.get("inputTokens").and_then(finite_number);
    let output = usage.get("outputTokens").and_then(finite_number);
    let (input, output) = match (input, output) {
        (Some(i), Some(o)) => (i, o),
        _ => {
            skipped.push(file.to_owned());
            warnings.push(ReaderWarning {
                message: format!("skipping malformed droid session {file}\n"),
            });
            return None;
        }
    };
    let session_id = raw
        .get("session_id")
        .and_then(as_string)
        .or_else(|| raw.get("id").and_then(as_string));
    let mtime_iso = file_mtime_iso(file);
    let timestamp = raw
        .get("providerLockTimestamp")
        .and_then(as_string)
        .as_deref()
        .and_then(reparse_iso)
        .unwrap_or_else(|| mtime_iso.clone());
    let modified = date_parse_ms(&mtime_iso).unwrap_or(0);
    let model = raw.get("model").and_then(as_string);
    let provider_lock = raw.get("providerLock").and_then(as_string);
    let subagent = has_subagent_tag(&raw);
    let tokens = TokenCounts {
        input: input.max(0.0) as u64,
        output: output.max(0.0) as u64,
        cache_read: finite_number_of(usage, "cacheReadTokens"),
        cache_write: finite_number_of(usage, "cacheCreationTokens"),
        cache_write1h: None,
        reasoning: finite_number_of(usage, "thinkingTokens"),
    };
    Some(SidecarData {
        session_id,
        timestamp,
        modified,
        model,
        provider_lock,
        subagent,
        tokens,
    })
}

/// Scans a `.jsonl` transcript known to contain `TURN_FIGURES_MARKER`, parsing
/// full JSON only for `agent_turn_figures` lines so large tool-output messages
/// avoid full DOM allocation.
fn scan_jsonl_for_figures(
    jsonl_path: &str,
    content: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> ParsedJsonl {
    let mut session_start_id = None;
    let mut msg_ts_by_id = HashMap::new();
    let mut outcomes_by_turn = HashMap::new();
    let mut figures: Vec<RawFigure> = Vec::new();
    let mut last_ts: Option<String> = None;
    let mut pending_next_ts: Vec<usize> = Vec::new();

    for (idx, raw_line) in content.split('\n').enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        if line.contains(TURN_FIGURES_MARKER) {
            match serde_json::from_str::<Value>(line) {
                Ok(value) => {
                    if value.get("type").and_then(Value::as_str) == Some("agent_turn_figures") {
                        let fig_idx = figures.len();
                        let prev_ts = last_ts.clone();
                        if prev_ts.is_none() {
                            pending_next_ts.push(fig_idx);
                        }
                        figures.push(RawFigure {
                            line_no,
                            value,
                            prev_ts,
                            next_ts: None,
                        });
                        continue;
                    }
                    // Substring appeared inside a non-figure record (e.g. message text).
                    record_stamp_from_value(
                        &value,
                        &mut session_start_id,
                        &mut msg_ts_by_id,
                        &mut outcomes_by_turn,
                        &mut last_ts,
                        &mut figures,
                        &mut pending_next_ts,
                    );
                }
                Err(_) => {
                    let loc = format!("{jsonl_path}:{line_no}");
                    warnings.push(ReaderWarning {
                        message: format!("skipping malformed droid turn figure {loc}\n"),
                    });
                    skipped.push(loc);
                }
            }
            continue;
        }

        let Ok(stamp) = serde_json::from_str::<JsonlStamp>(line) else {
            continue;
        };
        let parsed_ts = stamp.timestamp.as_ref().and_then(parse_timestamp_to_iso);
        if let Some(ts) = &parsed_ts {
            last_ts = Some(ts.clone());
            for fig_idx in pending_next_ts.drain(..) {
                figures[fig_idx].next_ts = Some(ts.clone());
            }
        }
        match stamp.kind.as_deref() {
            Some("session_start") => {
                if session_start_id.is_none() {
                    session_start_id = stamp.id.filter(|s| !s.is_empty());
                }
            }
            Some("agent_turn_outcome") => {
                if let Some(tid) = stamp.turn_id.filter(|s| !s.is_empty()) {
                    outcomes_by_turn.insert(
                        tid,
                        OutcomeMeta {
                            timestamp: parsed_ts,
                            answer_message_id: stamp.answer_message_id.filter(|s| !s.is_empty()),
                        },
                    );
                }
            }
            _ => {
                if let (Some(id), Some(ts)) = (stamp.id.filter(|s| !s.is_empty()), parsed_ts) {
                    msg_ts_by_id.insert(id, ts);
                }
            }
        }
    }

    ParsedJsonl {
        session_start_id,
        msg_ts_by_id,
        outcomes_by_turn,
        figures,
    }
}

fn record_stamp_from_value(
    value: &Value,
    session_start_id: &mut Option<String>,
    msg_ts_by_id: &mut HashMap<String, String>,
    outcomes_by_turn: &mut HashMap<String, OutcomeMeta>,
    last_ts: &mut Option<String>,
    figures: &mut [RawFigure],
    pending_next_ts: &mut Vec<usize>,
) {
    let parsed_ts = value.get("timestamp").and_then(parse_timestamp_to_iso);
    if let Some(ts) = &parsed_ts {
        *last_ts = Some(ts.clone());
        for fig_idx in pending_next_ts.drain(..) {
            figures[fig_idx].next_ts = Some(ts.clone());
        }
    }
    match value.get("type").and_then(Value::as_str) {
        Some("session_start") => {
            if session_start_id.is_none() {
                *session_start_id = value
                    .get("id")
                    .and_then(as_string)
                    .filter(|s| !s.is_empty());
            }
        }
        Some("agent_turn_outcome") => {
            if let Some(tid) = value
                .get("turnId")
                .and_then(as_string)
                .filter(|s| !s.is_empty())
            {
                outcomes_by_turn.insert(
                    tid,
                    OutcomeMeta {
                        timestamp: parsed_ts,
                        answer_message_id: value
                            .get("answerMessageId")
                            .and_then(as_string)
                            .filter(|s| !s.is_empty()),
                    },
                );
            }
        }
        _ => {
            if let (Some(id), Some(ts)) = (
                value
                    .get("id")
                    .and_then(as_string)
                    .filter(|s| !s.is_empty()),
                parsed_ts,
            ) {
                msg_ts_by_id.insert(id, ts);
            }
        }
    }
}

fn resolve_figure_timestamp(
    fig: &RawFigure,
    parsed: &ParsedJsonl,
    turn_id: Option<&str>,
    fallback_ts: &str,
) -> String {
    if let Some(ts) = fig.value.get("timestamp").and_then(parse_timestamp_to_iso) {
        return ts;
    }
    let outcome = turn_id.and_then(|tid| parsed.outcomes_by_turn.get(tid));
    if let Some(ts) = outcome.and_then(|o| o.timestamp.as_ref()) {
        return ts.clone();
    }
    if let Some(ts) = &fig.prev_ts {
        return ts.clone();
    }
    if let Some(ts) = outcome
        .and_then(|o| o.answer_message_id.as_ref())
        .and_then(|mid| parsed.msg_ts_by_id.get(mid))
    {
        return ts.clone();
    }
    if let Some(ts) = &fig.next_ts {
        return ts.clone();
    }
    fallback_ts.to_owned()
}

struct FigureContext<'a> {
    jsonl_path: &'a str,
    session_id: &'a str,
    fallback_model: &'a str,
    fallback_ts: &'a str,
    subagent: bool,
}

fn parse_figure_events(
    ctx: &FigureContext<'_>,
    parsed: &ParsedJsonl,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> (Vec<UsageEvent>, TokenCounts) {
    let mut events = Vec::new();
    let mut sum_tokens = TokenCounts::default();
    let mut turn_key_counts: HashMap<String, usize> = HashMap::new();

    for fig in &parsed.figures {
        let Some(figures_obj) = fig.value.get("figures").filter(|v| is_record(v)) else {
            let loc = format!("{}:{}", ctx.jsonl_path, fig.line_no);
            warnings.push(ReaderWarning {
                message: format!("skipping malformed droid turn figure {loc}\n"),
            });
            skipped.push(loc);
            continue;
        };
        let Some(token_usage) = figures_obj.get("tokenUsage").filter(|v| is_record(v)) else {
            let loc = format!("{}:{}", ctx.jsonl_path, fig.line_no);
            warnings.push(ReaderWarning {
                message: format!("skipping malformed droid turn figure {loc}\n"),
            });
            skipped.push(loc);
            continue;
        };

        let raw_turn_id = fig
            .value
            .get("turnId")
            .and_then(as_string)
            .filter(|s| !s.is_empty());
        let timestamp =
            resolve_figure_timestamp(fig, parsed, raw_turn_id.as_deref(), ctx.fallback_ts);

        let base_turn_key = raw_turn_id
            .clone()
            .unwrap_or_else(|| format!("line-{}", fig.line_no));
        let count = turn_key_counts.entry(base_turn_key.clone()).or_insert(0);
        *count += 1;
        let turn_key = if *count == 1 {
            base_turn_key
        } else {
            format!("{base_turn_key}#{}", *count)
        };

        match token_usage.get("byModel") {
            Some(Value::Object(map)) if !map.is_empty() => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut per_model: Vec<(&str, TokenCounts, Option<u64>)> =
                    Vec::with_capacity(keys.len());
                let mut malformed = false;
                for raw_model in keys {
                    let entry = &map[raw_model];
                    let Some(tokens) = parse_strict_tokens(entry) else {
                        malformed = true;
                        break;
                    };
                    let calls = entry
                        .get("modelCalls")
                        .and_then(|v| required_cell(Some(v)))
                        .filter(|&c| c > 0);
                    per_model.push((raw_model.as_str(), tokens, calls));
                }
                if malformed {
                    let loc = format!("{}:{}", ctx.jsonl_path, fig.line_no);
                    warnings.push(ReaderWarning {
                        message: format!("skipping malformed droid turn figure {loc}\n"),
                    });
                    skipped.push(loc);
                    continue;
                }
                for (i, (raw_model, tokens, calls)) in per_model.into_iter().enumerate() {
                    let normalized = normalize_model(raw_model);
                    let model = if normalized.is_empty() {
                        ctx.fallback_model.to_owned()
                    } else {
                        normalized
                    };
                    add_tokens_saturating(&mut sum_tokens, &tokens);
                    events.push(UsageEvent {
                        harness: "droid".to_owned(),
                        timestamp: timestamp.clone(),
                        session_id: ctx.session_id.to_owned(),
                        message_id: format!("turn:{turn_key}:{raw_model}"),
                        // Only the first model split carries turn=true so multi-model
                        // turns never inflate user-turn counts in rollups.
                        turn: i == 0,
                        subagent: ctx.subagent,
                        model,
                        tokens,
                        calls,
                        cost_usd: None,
                        workspace: None,
                        title: None,
                    });
                }
            }
            None | Some(Value::Null) | Some(Value::Object(_)) => {
                let Some(tokens) = parse_strict_tokens(token_usage) else {
                    let loc = format!("{}:{}", ctx.jsonl_path, fig.line_no);
                    warnings.push(ReaderWarning {
                        message: format!("skipping malformed droid turn figure {loc}\n"),
                    });
                    skipped.push(loc);
                    continue;
                };
                add_tokens_saturating(&mut sum_tokens, &tokens);
                events.push(UsageEvent {
                    harness: "droid".to_owned(),
                    timestamp,
                    session_id: ctx.session_id.to_owned(),
                    message_id: format!("turn:{turn_key}"),
                    turn: true,
                    subagent: ctx.subagent,
                    model: ctx.fallback_model.to_owned(),
                    tokens,
                    calls: None,
                    cost_usd: None,
                    workspace: None,
                    title: None,
                });
            }
            Some(_) => {
                let loc = format!("{}:{}", ctx.jsonl_path, fig.line_no);
                warnings.push(ReaderWarning {
                    message: format!("skipping malformed droid turn figure {loc}\n"),
                });
                skipped.push(loc);
            }
        }
    }

    (events, sum_tokens)
}

struct Entry {
    events: Vec<UsageEvent>,
    modified: i64,
}

/// Read all droid usage events.
pub fn read_droid(root: &Path) -> ReaderResult {
    let mut by_stem: BTreeMap<String, SessionFiles> = BTreeMap::new();
    for file in list_files(root, |name| {
        name.ends_with(".settings.json") || name.ends_with(".jsonl")
    }) {
        if let Some(stem) = file.strip_suffix(".settings.json").map(str::to_owned) {
            by_stem.entry(stem).or_default().settings = Some(file);
        } else if let Some(stem) = file.strip_suffix(".jsonl").map(str::to_owned) {
            by_stem.entry(stem).or_default().jsonl = Some(file);
        }
    }

    let mut by_session: HashMap<String, Entry> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();

    for (stem, files) in by_stem {
        let sidecar = files
            .settings
            .as_deref()
            .and_then(|f| parse_sidecar(f, &mut skipped, &mut warnings));

        let jsonl_text = files
            .jsonl
            .as_deref()
            .and_then(|f| read_text_file(f, MAX_READER_FILE_BYTES));

        let has_marker = jsonl_text
            .as_deref()
            .is_some_and(|t| t.contains(TURN_FIGURES_MARKER));

        if sidecar.is_none() && !has_marker {
            continue;
        }

        let parsed_jsonl = if has_marker {
            let jp = files.jsonl.as_deref().unwrap();
            let jt = jsonl_text.as_deref().unwrap();
            Some(scan_jsonl_for_figures(jp, jt, &mut skipped, &mut warnings))
        } else {
            None
        };

        let stem_name = file_stem_name(&format!("{stem}.jsonl"));
        let session_id = sidecar
            .as_ref()
            .and_then(|s| s.session_id.clone())
            .or_else(|| {
                parsed_jsonl
                    .as_ref()
                    .and_then(|p| p.session_start_id.clone())
            })
            .unwrap_or(stem_name);

        let modified = sidecar.as_ref().map(|s| s.modified).unwrap_or_else(|| {
            files
                .jsonl
                .as_deref()
                .and_then(|f| date_parse_ms(&file_mtime_iso(f)))
                .unwrap_or(0)
        });

        if let Some(prior) = by_session.get(&session_id)
            && prior.modified > modified
        {
            continue;
        }

        let resolved_model = sidecar
            .as_ref()
            .and_then(|s| s.model.as_deref())
            .map(normalize_model)
            .or_else(|| jsonl_text.as_deref().and_then(model_from_jsonl_text))
            .unwrap_or_else(|| {
                provider_model(sidecar.as_ref().and_then(|s| s.provider_lock.as_deref()))
            });

        let subagent = sidecar.as_ref().is_some_and(|s| s.subagent);
        let fallback_ts = sidecar
            .as_ref()
            .map(|s| s.timestamp.clone())
            .unwrap_or_else(|| {
                files
                    .jsonl
                    .as_deref()
                    .map(file_mtime_iso)
                    .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
            });

        let mut session_events = Vec::new();
        let mut sum_fig = TokenCounts::default();

        if let Some(parsed) = &parsed_jsonl
            && !parsed.figures.is_empty()
        {
            let fig_ctx = FigureContext {
                jsonl_path: files.jsonl.as_deref().unwrap(),
                session_id: &session_id,
                fallback_model: &resolved_model,
                fallback_ts: &fallback_ts,
                subagent,
            };
            let (fig_events, fig_sum) =
                parse_figure_events(&fig_ctx, parsed, &mut skipped, &mut warnings);
            session_events = fig_events;
            sum_fig = fig_sum;
        }

        if session_events.is_empty() {
            if let Some(sc) = sidecar {
                session_events.push(UsageEvent {
                    harness: "droid".to_owned(),
                    timestamp: sc.timestamp,
                    session_id: session_id.clone(),
                    message_id: session_id.clone(),
                    turn: false,
                    subagent,
                    model: resolved_model,
                    tokens: sc.tokens,
                    calls: None,
                    cost_usd: None,
                    workspace: None,
                    title: None,
                });
            }
        } else if let Some(sc) = sidecar {
            // Preserve pre-figure cumulative usage (or in-progress unfigured calls)
            // without double-counting the turns already emitted from agent_turn_figures.
            let residual = saturating_sub_tokens(&sc.tokens, &sum_fig);
            if has_any_tokens(&residual) {
                session_events.push(UsageEvent {
                    harness: "droid".to_owned(),
                    timestamp: sc.timestamp,
                    session_id: session_id.clone(),
                    message_id: format!("{session_id}:residual"),
                    turn: false,
                    subagent,
                    model: resolved_model,
                    tokens: residual,
                    calls: None,
                    cost_usd: None,
                    workspace: None,
                    title: None,
                });
            }
        }

        if session_events.is_empty() {
            continue;
        }

        if by_session
            .insert(
                session_id.clone(),
                Entry {
                    events: session_events,
                    modified,
                },
            )
            .is_none()
        {
            order.push(session_id);
        }
    }

    // sort by modified ascending (stable within equal keys via insertion order)
    let mut entries: Vec<Entry> = order
        .into_iter()
        .filter_map(|k| by_session.remove(&k))
        .collect();
    entries.sort_by(|a, b| a.modified.cmp(&b.modified));
    let events = entries.into_iter().flat_map(|e| e.events).collect();
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::shared::scratch_dir;
    use super::read_droid;

    #[test]
    fn false_positive_marker_in_message_falls_back_to_sidecar() {
        let dir = scratch_dir("droid-false-pos");
        fs::write(
            dir.join("sess.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-23T15:09:10.123Z","tokenUsage":{"inputTokens":184696,"outputTokens":14296,"cacheReadTokens":231196,"cacheCreationTokens":0,"thinkingTokens":491}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("sess.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"sess"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-23T15:09:12.000Z","message":{"role":"user","content":[{"type":"text","text":"inspect \"agent_turn_figures\" semantics"}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert!(res.skipped.is_empty());
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].message_id, "sess");
        assert_eq!(res.events[0].tokens.input, 184696);
        assert_eq!(res.events[0].timestamp, "2026-12-23T15:09:10.123Z");
    }

    #[test]
    fn figure_timestamp_uses_explicit_then_prev_then_answer_then_next_then_sidecar() {
        let dir = scratch_dir("droid-ts-order");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-22T01:00:00.000Z","tokenUsage":{"inputTokens":40,"outputTokens":4}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"s"}"#,
                "\n",
                // Before any timestamped message: falls back to next_ts.
                r#"{"type":"agent_turn_figures","turnId":"t-next","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                // Explicit timestamp on figure wins over prev_ts.
                r#"{"type":"agent_turn_figures","turnId":"t-explicit","timestamp":"2026-12-22T11:00:00.000Z","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                // Preceding message timestamp wins over following message timestamp.
                r#"{"type":"agent_turn_figures","turnId":"t-prev","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"message","id":"m2","timestamp":"2026-12-23T09:00:00.000Z"}"#,
                "\n",
                // Duplicate turnId gets disambiguated.
                r#"{"type":"agent_turn_figures","turnId":"t-prev","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 4);
        assert_eq!(res.events[0].message_id, "turn:t-next");
        assert_eq!(res.events[0].timestamp, "2026-12-22T10:00:00.000Z");
        assert_eq!(res.events[1].message_id, "turn:t-explicit");
        assert_eq!(res.events[1].timestamp, "2026-12-22T11:00:00.000Z");
        assert_eq!(res.events[2].message_id, "turn:t-prev");
        assert_eq!(res.events[2].timestamp, "2026-12-22T10:00:00.000Z");
        assert_eq!(res.events[3].message_id, "turn:t-prev#2");
        assert_eq!(res.events[3].timestamp, "2026-12-23T09:00:00.000Z");
    }

    #[test]
    fn standalone_jsonl_with_figures_works_without_settings() {
        let dir = scratch_dir("droid-jsonl-only");
        fs::write(
            dir.join("solo.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"solo-id"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-23T12:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t1","figures":{"tokenUsage":{"inputTokens":100,"outputTokens":20,"byModel":{"gemini-4-neon":{"inputTokens":100,"outputTokens":20,"modelCalls":2}}}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty());
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].session_id, "solo-id");
        assert_eq!(res.events[0].model, "gemini-4-neon");
        assert_eq!(res.events[0].timestamp, "2026-12-23T12:00:00.000Z");
        assert_eq!(res.events[0].calls, Some(2));
    }

    #[test]
    fn all_malformed_figures_fall_back_to_sidecar_with_diagnostic() {
        let dir = scratch_dir("droid-all-bad-fig");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"claude-opus-5-5","providerLockTimestamp":"2026-12-22T12:00:00.000Z","tokenUsage":{"inputTokens":77,"outputTokens":11}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            "{\"type\":\"agent_turn_figures\",\"turnId\":\"bad\",\"figures\":{\"tokenUsage\":{\"inputTokens\":\"oops\",\"outputTokens\":1}}}\n",
        )
        .unwrap();

        let res = read_droid(&dir);
        assert_eq!(res.warnings.len(), 1);
        assert_eq!(res.skipped.len(), 1);
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].message_id, "s");
        assert_eq!(res.events[0].tokens.input, 77);
        assert_eq!(res.events[0].tokens.output, 11);
    }
}
