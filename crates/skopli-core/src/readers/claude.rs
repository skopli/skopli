use std::fs::File;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::reader::{Reader, ReaderContext};
use super::shared::{
    ByteLines, EpochUnit, ReaderResult, ReaderWarning, as_string, dir_exists, epoch_to_iso_unit,
    finite_number, is_record, list_files, map_chunks, non_object_methods, normalize_workspace,
};
use crate::types::{TokenCounts, UsageEvent, ValidatedIgnoredAny};

/// The claude reader wired into the harness registry. Resolves its roots from
/// the `ReaderContext` via `claude_roots` (env override `CLAUDE_CONFIG_DIR`,
/// else the two `~/.claude` defaults), then delegates to
/// `read_claude_transcripts`.
pub struct ClaudeReader;

impl Reader for ClaudeReader {
    fn harness_id(&self) -> &'static str {
        "claude"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let roots = claude_roots(ctx.env("CLAUDE_CONFIG_DIR"), ctx.home());
        read_claude_transcripts_cached(&roots, "claude", ctx.usage_cache_dir())
    }

    fn read_with_cache_roots(&self, ctx: &ReaderContext, roots: &[PathBuf]) -> ReaderResult {
        let files: Vec<String> = roots
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        read_claude_files_cached(&files, "claude", ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        claude_transcript_files(&claude_roots(ctx.env("CLAUDE_CONFIG_DIR"), ctx.home()))
    }
}

/// Resolve claude data roots. `CLAUDE_CONFIG_DIR` (comma-split, trimmed,
/// non-empty parts) wins; otherwise the two default `~/.claude` locations.
///
/// `config_dir` is the `CLAUDE_CONFIG_DIR` override, `home` is the home dir.
pub fn claude_roots(config_dir: Option<&str>, home: &Path) -> Vec<PathBuf> {
    if let Some(override_val) = config_dir
        && !override_val.is_empty()
    {
        return override_val
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    vec![home.join(".claude"), home.join(".config").join("claude")]
}

fn claude_transcript_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in roots {
        let projects = root.join("projects");
        if dir_exists(&projects) {
            files.extend(
                list_files(&projects, |name| name.ends_with(".jsonl"))
                    .into_iter()
                    .map(PathBuf::from),
            );
        }
    }
    files
}

/// The row kind: Claude Code writes it as `type`; CodeBuddy writes
/// `type: "message"` and keeps the role in a top-level `role`, and writes a
/// tool-call step as `type: "function_call"`, an assistant row with that
/// request's usage and no `role`.
fn row_role(line: &ClaudeLine) -> Option<&str> {
    match line.kind.as_ref().and_then(Value::as_str) {
        Some("message") => line.role.as_ref().and_then(Value::as_str),
        Some("function_call") => Some("assistant"),
        other => other,
    }
}

fn user_content_is_human(content: Option<&ContentValue>) -> bool {
    match content {
        Some(ContentValue::Array { has_tool_result }) => !has_tool_result,
        _ => true,
    }
}

/// True when a `user`-type line represents a human turn (not a tool result).
fn is_human_user_line(line: &ClaudeLine) -> bool {
    if row_role(line) != Some("user") {
        return false;
    }
    match &line.message {
        Some(ClaudeMessageValue::Object(message)) => {
            user_content_is_human(message.content.as_ref())
        }
        _ => true,
    }
}

#[derive(PartialEq, Eq)]
enum LineRole {
    User,
    Assistant,
    Other,
}

struct ParseOutcome {
    event: Option<UsageEvent>,
    role: LineRole,
    malformed: bool,
}

/// Parse a single transcript row into an optional event + role + malformed flag.
fn parse_line(
    parsed: &ClaudeLine,
    file: &str,
    index: usize,
    prev_was_user: bool,
    harness: &str,
) -> ParseOutcome {
    if is_human_user_line(parsed) {
        return ParseOutcome {
            event: None,
            role: LineRole::User,
            malformed: false,
        };
    }
    if row_role(parsed) != Some("assistant") {
        return ParseOutcome {
            event: None,
            role: LineRole::Other,
            malformed: false,
        };
    }
    let message = match &parsed.message {
        Some(ClaudeMessageValue::Object(message)) => message,
        _ => {
            return ParseOutcome {
                event: None,
                role: LineRole::Assistant,
                malformed: true,
            };
        }
    };
    let usage = match &message.usage {
        Some(u) if is_record(u) => u,
        _ => {
            return ParseOutcome {
                event: None,
                role: LineRole::Assistant,
                malformed: true,
            };
        }
    };
    let provider = match &parsed.provider_data {
        Some(ProviderDataValue::Object(provider)) => Some(provider),
        _ => None,
    };
    let model_value = match &message.model {
        Some(value) => Some(value),
        None => provider.and_then(|p| p.model.as_ref()),
    };
    let model = model_value.and_then(as_string_val);
    // "<synthetic>" marks locally fabricated assistant rows with no API usage
    if model.as_deref() == Some("<synthetic>") {
        return ParseOutcome {
            event: None,
            role: LineRole::Assistant,
            malformed: false,
        };
    }
    // Claude Code writes an ISO string, CodeBuddy an epoch in milliseconds.
    let timestamp = parsed.timestamp.as_ref().and_then(|t| match t {
        Value::Number(_) => epoch_to_iso_unit(t, EpochUnit::Ms),
        _ => as_string_val(t),
    });
    let input = usage.get("input_tokens").and_then(finite_val);
    let output = usage.get("output_tokens").and_then(finite_val);
    // present-but-not-finite -> None (malformed); absent -> Some(0)
    let cache_read = match usage.get("cache_read_input_tokens") {
        None => Some(0.0),
        Some(v) => finite_number(v),
    };
    let cache_write = match usage.get("cache_creation_input_tokens") {
        None => Some(0.0),
        Some(v) => finite_number(v),
    };
    // a missing or malformed 1h split only loses the rate refinement, not
    // usage, so it stays absent (all writes 5m) instead of rejecting the record
    let raw_write1h = match usage.get("cache_creation") {
        Some(c) if is_record(c) => c.get("ephemeral_1h_input_tokens").and_then(finite_number),
        _ => None,
    };
    let cache_write1h = raw_write1h.filter(|&n| n >= 0.0);
    let reasoning = match usage.get("output_tokens_details") {
        None | Some(Value::Null) => Some(0.0),
        Some(details) if is_record(details) => {
            optional_nonneg_finite(details.get("thinking_tokens"))
        }
        Some(_) => None,
    };

    let (model, timestamp, input, output, cache_read, cache_write, reasoning) = match (
        model,
        timestamp,
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
    ) {
        (Some(m), Some(t), Some(i), Some(o), Some(cr), Some(cw), Some(r)) => {
            (m, t, i, o, cr, cw, r)
        }
        _ => {
            return ParseOutcome {
                event: None,
                role: LineRole::Assistant,
                malformed: true,
            };
        }
    };
    let reasoning = reasoning.max(0.0).min(output.max(0.0));
    // When the provider answered in OpenAI chat shape, CodeBuddy copies
    // `prompt_tokens` (which includes the cached prefix) into `input_tokens`;
    // the raw usage kept next to it says so, and the cached part is booked once.
    let openai_source = provider
        .and_then(|p| p.raw_usage.as_ref())
        .is_some_and(|usage| {
            matches!(
                usage,
                RawUsageValue::Object {
                    has_prompt_tokens: true
                }
            )
        });
    let input = if openai_source {
        (input - cache_read).max(0.0)
    } else {
        input
    };

    let message_id = message
        .id
        .as_ref()
        .and_then(as_string_val)
        .or_else(|| parsed.request_id.as_ref().and_then(as_string_val))
        .or_else(|| parsed.uuid.as_ref().and_then(as_string_val))
        .or_else(|| parsed.id.as_ref().and_then(as_string_val))
        .unwrap_or_else(|| format!("{file}:{index}"));

    let cost_usd = parsed.cost_usd.as_ref().and_then(finite_number);
    let workspace = parsed.cwd.as_ref().and_then(normalize_workspace);

    let event = UsageEvent {
        harness: harness.to_owned(),
        timestamp,
        session_id: parsed
            .session_id
            .as_ref()
            .and_then(as_string_val)
            .unwrap_or_else(|| file.to_owned()),
        message_id,
        turn: prev_was_user,
        subagent: parsed.is_sidechain.as_ref() == Some(&Value::Bool(true)),
        model,
        tokens: TokenCounts {
            input: input as u64,
            output: (output - reasoning).max(0.0) as u64,
            cache_read: cache_read as u64,
            cache_write: cache_write as u64,
            cache_write1h: cache_write1h.map(|n| n as u64),
            reasoning: reasoning as u64,
        },
        calls: None,
        cost_usd,
        workspace,
        title: None,
    };
    ParseOutcome {
        event: Some(event),
        role: LineRole::Assistant,
        malformed: false,
    }
}

fn as_string_val(v: &Value) -> Option<String> {
    as_string(v)
}

fn finite_val(v: &Value) -> Option<f64> {
    finite_number(v)
}

fn optional_nonneg_finite(value: Option<&Value>) -> Option<f64> {
    match value {
        None | Some(Value::Null) => Some(0.0),
        Some(v) => finite_number(v).filter(|n| *n >= 0.0),
    }
}

enum ContentTypeValue {
    Object { kind: Option<Value> },
    NonObject,
}

impl<'de> serde::Deserialize<'de> for ContentTypeValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ContentTypeVisitor)
    }
}

struct ContentTypeVisitor;

impl<'de> serde::de::Visitor<'de> for ContentTypeVisitor {
    type Value = ContentTypeValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a content part")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut kind = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => kind = Some(map.next_value::<Value>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(ContentTypeValue::Object { kind })
    }

    non_object_methods!(ContentTypeValue::NonObject);
}

enum ContentValue {
    Array { has_tool_result: bool },
    Other,
}

impl<'de> serde::Deserialize<'de> for ContentValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ContentVisitor)
    }
}

struct ContentVisitor;

impl<'de> serde::de::Visitor<'de> for ContentVisitor {
    type Value = ContentValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("message content")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut has_tool_result = false;
        while let Some(part) = seq.next_element::<ContentTypeValue>()? {
            if let ContentTypeValue::Object { kind } = part {
                has_tool_result |= kind.as_ref().and_then(Value::as_str) == Some("tool_result");
            }
        }
        Ok(ContentValue::Array { has_tool_result })
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(ContentValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while map
            .next_entry::<ValidatedIgnoredAny, ValidatedIgnoredAny>()?
            .is_some()
        {}
        Ok(ContentValue::Other)
    }
}

#[allow(clippy::large_enum_variant)]
enum ClaudeLineValue {
    Object(ClaudeLine),
    NonObject,
}

impl<'de> serde::Deserialize<'de> for ClaudeLineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ClaudeLineVisitor)
    }
}

struct ClaudeLineVisitor;

impl<'de> serde::de::Visitor<'de> for ClaudeLineVisitor {
    type Value = ClaudeLineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a transcript line")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut line = ClaudeLine::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => line.kind = Some(map.next_value::<Value>()?),
                "role" => line.role = Some(map.next_value::<Value>()?),
                "timestamp" => line.timestamp = Some(map.next_value::<Value>()?),
                "sessionId" => line.session_id = Some(map.next_value::<Value>()?),
                "costUSD" => line.cost_usd = Some(map.next_value::<Value>()?),
                "cwd" => line.cwd = Some(map.next_value::<Value>()?),
                "isSidechain" => line.is_sidechain = Some(map.next_value::<Value>()?),
                "requestId" => line.request_id = Some(map.next_value::<Value>()?),
                "uuid" => line.uuid = Some(map.next_value::<Value>()?),
                "id" => line.id = Some(map.next_value::<Value>()?),
                "message" => line.message = Some(map.next_value::<ClaudeMessageValue>()?),
                "providerData" => line.provider_data = Some(map.next_value::<ProviderDataValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(ClaudeLineValue::Object(line))
    }

    non_object_methods!(ClaudeLineValue::NonObject);
}

#[derive(Default)]
struct ClaudeLine {
    kind: Option<Value>,
    role: Option<Value>,
    timestamp: Option<Value>,
    session_id: Option<Value>,
    cost_usd: Option<Value>,
    cwd: Option<Value>,
    is_sidechain: Option<Value>,
    request_id: Option<Value>,
    uuid: Option<Value>,
    id: Option<Value>,
    message: Option<ClaudeMessageValue>,
    provider_data: Option<ProviderDataValue>,
}

enum ClaudeMessageValue {
    Object(ClaudeMessage),
    Other,
}

impl<'de> serde::Deserialize<'de> for ClaudeMessageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ClaudeMessageVisitor)
    }
}

struct ClaudeMessageVisitor;

impl<'de> serde::de::Visitor<'de> for ClaudeMessageVisitor {
    type Value = ClaudeMessageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a message object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut message = ClaudeMessage::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "id" => message.id = Some(map.next_value::<Value>()?),
                "model" => message.model = Some(map.next_value::<Value>()?),
                "usage" => message.usage = Some(map.next_value::<Value>()?),
                "content" => message.content = Some(map.next_value::<ContentValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(ClaudeMessageValue::Object(message))
    }

    non_object_methods!(ClaudeMessageValue::Other);
}

#[derive(Default)]
struct ClaudeMessage {
    id: Option<Value>,
    model: Option<Value>,
    usage: Option<Value>,
    content: Option<ContentValue>,
}

enum RawUsageValue {
    Object { has_prompt_tokens: bool },
    Other,
}

impl<'de> serde::Deserialize<'de> for RawUsageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(RawUsageVisitor)
    }
}

struct RawUsageVisitor;

impl<'de> serde::de::Visitor<'de> for RawUsageVisitor {
    type Value = RawUsageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("raw provider usage")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut has_prompt_tokens = false;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            has_prompt_tokens |= key.as_ref() == "prompt_tokens";
            map.next_value::<ValidatedIgnoredAny>()?;
        }
        Ok(RawUsageValue::Object { has_prompt_tokens })
    }

    non_object_methods!(RawUsageValue::Other);
}

enum ProviderDataValue {
    Object(ProviderData),
    Other,
}

impl<'de> serde::Deserialize<'de> for ProviderDataValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ProviderDataVisitor)
    }
}

struct ProviderDataVisitor;

impl<'de> serde::de::Visitor<'de> for ProviderDataVisitor {
    type Value = ProviderDataValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("provider data")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut provider = ProviderData::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "model" => provider.model = Some(map.next_value::<Value>()?),
                "rawUsage" => provider.raw_usage = Some(map.next_value::<RawUsageValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(ProviderDataValue::Object(provider))
    }

    non_object_methods!(ProviderDataValue::Other);
}

#[derive(Default)]
struct ProviderData {
    model: Option<Value>,
    raw_usage: Option<RawUsageValue>,
}

fn read_claude_file(file: &str, harness: &str) -> ReaderResult {
    let mut out = ReaderResult::default();
    let unreadable = |out: &mut ReaderResult| {
        out.events.clear();
        out.skipped.clear();
        out.warnings.clear();
        out.warnings.push(ReaderWarning {
            message: format!("skipping unreadable file {file}\n"),
        });
        out.skipped.push(file.to_owned());
    };
    let handle = match File::open(file) {
        Ok(handle) => handle,
        Err(_) => {
            unreadable(&mut out);
            return out;
        }
    };
    let mut reader = ByteLines::new(handle);
    let mut index = 0usize;
    let mut prev_was_user = false;
    let mut malformed_assistant = Vec::new();
    loop {
        let raw_bytes = match reader.next_line() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(_) => {
                unreadable(&mut out);
                return out;
            }
        };
        let text = match std::str::from_utf8(raw_bytes) {
            Ok(text) => text,
            Err(_) => {
                unreadable(&mut out);
                return out;
            }
        };
        let line_index = index;
        index += 1;
        let raw = text.trim();
        if raw.is_empty() {
            continue;
        }
        let line = match serde_json::from_str::<ClaudeLineValue>(raw) {
            Ok(ClaudeLineValue::Object(line)) => line,
            Ok(ClaudeLineValue::NonObject) => continue,
            Err(_) => {
                let loc = format!("{file}:{}", line_index + 1);
                out.warnings.push(ReaderWarning {
                    message: format!("skipping malformed line {loc}\n"),
                });
                out.skipped.push(loc);
                continue;
            }
        };
        let outcome = parse_line(&line, file, line_index, prev_was_user, harness);
        match outcome.role {
            LineRole::User => prev_was_user = true,
            LineRole::Assistant => prev_was_user = false,
            LineRole::Other => {}
        }
        if outcome.malformed {
            malformed_assistant.push(format!("{file}:{}", line_index + 1));
        }
        if let Some(event) = outcome.event {
            out.events.push(event);
        }
    }
    for location in malformed_assistant {
        out.warnings.push(ReaderWarning {
            message: format!("skipping malformed assistant record {location}\n"),
        });
        out.skipped.push(location);
    }
    out
}

/// Read all Claude-Code-style transcript usage events from the given roots. For
/// each root, walk `projects/`, read each `.jsonl`, track user->assistant turn
/// state, warn+skip malformed assistant records, and dedup globally per-harness
/// on `messageId` (first occurrence wins). `harness` parameterizes the emitted
/// event's harness literal so CodeBuddy Code (a Claude Code transcript clone)
/// can reuse this reader by swapping its home dir and id.
pub fn read_claude_transcripts(roots: &[PathBuf], harness: &str) -> ReaderResult {
    read_claude_transcripts_cached(roots, harness, None)
}

fn read_claude_files_cached(
    files: &[String],
    harness: &str,
    cache_dir: Option<&Path>,
) -> ReaderResult {
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let parts = map_chunks(files, |chunk| {
        let mut part = ReaderResult::default();
        for file in chunk {
            let file_part =
                super::cache::read_source_file_with_cache(file, harness, cache_dir, || {
                    read_claude_file(file, harness)
                });
            part.events.extend(file_part.events);
            part.skipped.extend(file_part.skipped);
            part.warnings.extend(file_part.warnings);
        }
        part
    });
    for part in parts {
        skipped.extend(part.skipped);
        warnings.extend(part.warnings);
        for event in part.events {
            // global (per-harness) dedup: `claude --resume` copies history
            // into new session files, so the same message id across
            // sessions is a replay. Chunks are contiguous and merged in
            // sorted file order, so first-occurrence ordering is unchanged.
            if seen.insert(event.message_id.clone()) {
                events.push(event);
            }
        }
    }
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

pub fn read_claude_transcripts_cached(
    roots: &[PathBuf],
    harness: &str,
    cache_dir: Option<&Path>,
) -> ReaderResult {
    let files: Vec<String> = claude_transcript_files(roots)
        .into_iter()
        .map(|file| file.to_string_lossy().into_owned())
        .collect();
    read_claude_files_cached(&files, harness, cache_dir)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{ClaudeReader, LineRole, claude_transcript_files, parse_line};
    use crate::readers::reader::{Reader, ReaderContext};
    use crate::readers::shared::scratch_dir;

    fn assistant_with_usage(usage: Value) -> super::ParseOutcome {
        let line = json!({
            "type": "assistant",
            "timestamp": "2026-12-22T10:00:00.000Z",
            "sessionId": "s",
            "message": {
                "id": "msg-1",
                "model": "claude-opus-5-5",
                "usage": usage,
            }
        });
        let text = serde_json::to_string(&line).unwrap();
        let super::ClaudeLineValue::Object(line) = serde_json::from_str(&text).unwrap() else {
            panic!("test row must be an object");
        };
        parse_line(&line, "session.jsonl", 0, true, "claude")
    }

    fn usage_with_details(details: Value) -> Value {
        json!({
            "input_tokens": 100,
            "output_tokens": 50,
            "cache_read_input_tokens": 7,
            "cache_creation_input_tokens": 3,
            "output_tokens_details": details,
        })
    }

    #[test]
    fn cache_snapshot_does_not_pick_up_later_files() {
        let scratch = scratch_dir("claude-cache-snapshot");
        let root = scratch.join(".claude");
        let projects = root.join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        let first = projects.join("first.jsonl");
        std::fs::write(&first, "not-json\n").unwrap();
        let roots = claude_transcript_files(&[root]);
        let second = projects.join("second.jsonl");
        std::fs::write(&second, "not-json\n").unwrap();

        let reader = ClaudeReader;
        let ctx = ReaderContext::new(&*scratch);
        let result = reader.read_with_cache_roots(&ctx, &roots);
        assert_eq!(result.skipped.len(), 1);
        assert!(result.skipped[0].contains("first.jsonl"));
    }

    #[test]
    fn thinking_tokens_split_out_of_billed_output() {
        let outcome = assistant_with_usage(usage_with_details(json!({"thinking_tokens": 20})));
        assert!(matches!(outcome.role, LineRole::Assistant));
        assert!(!outcome.malformed);
        let event = outcome.event.expect("valid usage event");
        assert_eq!(event.tokens.input, 100);
        assert_eq!(event.tokens.output, 30);
        assert_eq!(event.tokens.reasoning, 20);
        assert_eq!(event.tokens.output + event.tokens.reasoning, 50);
        assert_eq!(event.tokens.cache_read, 7);
        assert_eq!(event.tokens.cache_write, 3);
    }

    #[test]
    fn null_thinking_details_are_absent_not_malformed() {
        for details in [Value::Null, json!({"thinking_tokens": null})] {
            let outcome = assistant_with_usage(usage_with_details(details));
            assert!(!outcome.malformed);
            let event = outcome.event.expect("valid usage event");
            assert_eq!(event.tokens.output, 50);
            assert_eq!(event.tokens.reasoning, 0);
        }
    }

    #[test]
    fn malformed_thinking_details_reject_the_record() {
        for details in [
            json!("bad"),
            json!({"thinking_tokens": "bad"}),
            json!({"thinking_tokens": -5}),
        ] {
            let outcome = assistant_with_usage(usage_with_details(details));
            assert!(outcome.event.is_none());
            assert!(outcome.malformed);
        }
    }

    #[test]
    fn thinking_tokens_clamp_to_the_billed_output_total() {
        let outcome = assistant_with_usage(usage_with_details(json!({"thinking_tokens": 80})));
        assert!(!outcome.malformed);
        let event = outcome.event.expect("valid usage event");
        assert_eq!(event.tokens.output, 0);
        assert_eq!(event.tokens.reasoning, 50);
        assert_eq!(event.tokens.output + event.tokens.reasoning, 50);
    }
    #[test]
    fn present_nonstrings_message_model_suppresses_provider_fallback() {
        let text = r#"{
            "type":"assistant",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "providerData":{"model":"fallback"},
            "message":{
                "role":"assistant",
                "id":"m",
                "model":123,
                "usage":{"input_tokens":1,"output_tokens":2}
            }
        }"#;
        let super::ClaudeLineValue::Object(line) = serde_json::from_str(text).unwrap() else {
            panic!("assistant row must deserialize");
        };
        let outcome = parse_line(&line, "session.jsonl", 0, false, "claude");
        assert!(outcome.event.is_none());
        assert!(outcome.malformed);
    }

    #[test]
    fn escaped_prompt_tokens_key_selects_openai_input_shape() {
        let text = r#"{
            "type":"assistant",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "providerData":{"rawUsage":{"\u0070rompt_tokens":10}},
            "message":{
                "role":"assistant",
                "id":"m",
                "model":"model",
                "usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":7}
            }
        }"#;
        let super::ClaudeLineValue::Object(line) = serde_json::from_str(text).unwrap() else {
            panic!("assistant row must deserialize");
        };
        let outcome = parse_line(&line, "session.jsonl", 0, false, "claude");
        let event = outcome.event.expect("valid usage event");
        assert_eq!(event.tokens.input, 3);
    }

    #[test]
    fn object_message_content_is_tolerated() {
        let assistant = json!({
            "type": "assistant",
            "timestamp": "2026-01-01T00:00:00.000Z",
            "message": {
                "role": "assistant",
                "id": "m",
                "model": "model",
                "content": {"x": 1},
                "usage": {"input_tokens": 1, "output_tokens": 2}
            }
        });
        let text = serde_json::to_string(&assistant).unwrap();
        let super::ClaudeLineValue::Object(line) = serde_json::from_str(&text).unwrap() else {
            panic!("assistant row must deserialize");
        };
        let outcome = parse_line(&line, "session.jsonl", 0, false, "claude");
        assert!(outcome.event.is_some());

        let user = json!({
            "type": "user",
            "message": {"role": "user", "content": {"x": 1}}
        });
        let text = serde_json::to_string(&user).unwrap();
        let super::ClaudeLineValue::Object(line) = serde_json::from_str(&text).unwrap() else {
            panic!("user row must deserialize");
        };
        let outcome = parse_line(&line, "session.jsonl", 0, false, "claude");
        assert!(matches!(outcome.role, LineRole::User));
    }

    #[test]
    fn tool_result_is_not_human_even_after_a_nonobject_content_part() {
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": [1, {"type": 1}, {"type": "tool_result"}]}
        });
        let text = serde_json::to_string(&line).unwrap();
        let super::ClaudeLineValue::Object(line) = serde_json::from_str(&text).unwrap() else {
            panic!("test row must be an object");
        };
        let outcome = parse_line(&line, "session.jsonl", 0, false, "claude");
        assert!(matches!(outcome.role, LineRole::Other));
    }
}
