use std::fs::File;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cache::{CachedFilePayload, cached_reader_result, uncached_reader_result};
use super::reader::{Reader, ReaderContext};
use super::shared::{
    ByteLines, ReaderResult, ReaderWarning, as_number, as_string, basename, dir_exists,
    file_mtime_iso, list_files, map_chunks, non_object_methods, number_text,
};
use crate::types::{TokenCounts, UsageEvent, ValidatedIgnoredAny};

/// The codex reader wired into the harness registry.
pub struct CodexReader;

impl Reader for CodexReader {
    fn harness_id(&self) -> &'static str {
        "codex"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let root = codex_root(ctx.env("CODEX_HOME"), ctx.home());
        read_codex_cached(&root, ctx.usage_cache_dir())
    }

    fn read_with_cache_roots(&self, ctx: &ReaderContext, roots: &[PathBuf]) -> ReaderResult {
        let files: Vec<String> = roots
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        read_codex_files_cached(&files, ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        codex_session_files(&codex_root(ctx.env("CODEX_HOME"), ctx.home()))
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }
}

/// Resolve the codex data root. `CODEX_HOME` override wins, else `~/.codex`.
pub fn codex_root(config_home: Option<&str>, home: &Path) -> PathBuf {
    if let Some(override_val) = config_home
        && !override_val.is_empty()
    {
        return PathBuf::from(override_val);
    }
    home.join(".codex")
}

/// Internal cumulative token snapshot in raw (pre-split) form. Values stay
/// signed f64 so intermediate deltas can be negative before clamping.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct RawCounts {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    reasoning: f64,
}

/// codex output_tokens includes reasoning; split the overlap at emission time.
fn split_reasoning(tokens: RawCounts) -> RawCounts {
    let reasoning = tokens.reasoning.max(0.0).min(tokens.output.max(0.0));
    RawCounts {
        output: (tokens.output - reasoning).max(0.0),
        reasoning,
        ..tokens
    }
}

fn is_zero(t: &RawCounts) -> bool {
    t.input == 0.0
        && t.output == 0.0
        && t.cache_read == 0.0
        && t.cache_write == 0.0
        && t.reasoning == 0.0
}

fn advanced(current: &RawCounts, previous: &RawCounts) -> bool {
    current.input >= previous.input
        && current.output >= previous.output
        && current.cache_read >= previous.cache_read
        && current.cache_write >= previous.cache_write
        && current.reasoning >= previous.reasoning
}

fn same_counts(a: &RawCounts, b: &RawCounts) -> bool {
    a.input == b.input
        && a.output == b.output
        && a.cache_read == b.cache_read
        && a.cache_write == b.cache_write
        && a.reasoning == b.reasoning
}

fn delta(current: &RawCounts, previous: &RawCounts) -> RawCounts {
    RawCounts {
        input: current.input - previous.input,
        output: current.output - previous.output,
        cache_read: current.cache_read - previous.cache_read,
        cache_write: current.cache_write - previous.cache_write,
        reasoning: current.reasoning - previous.reasoning,
    }
}

fn value_str(value: &Option<Value>) -> Option<&str> {
    value.as_ref().and_then(Value::as_str)
}

fn is_user_input(line: &CodexLine, payload: &CodexPayload) -> bool {
    if value_str(&line.kind) == Some("event_msg")
        && value_str(&payload.kind) == Some("user_message")
    {
        return true;
    }
    if value_str(&line.kind) == Some("response_item") && value_str(&payload.kind) == Some("message")
    {
        return value_str(&payload.role) == Some("user");
    }
    false
}

fn token_count_payload_usage(payload: &CodexPayload) -> (Option<RawCounts>, Option<RawCounts>) {
    let (total, last) = match &payload.info {
        Some(TokenInfoValue::Object {
            total_token_usage,
            last_token_usage,
        }) => (total_token_usage, last_token_usage),
        _ => (&payload.total_token_usage, &payload.last_token_usage),
    };
    let counts = |value: &Option<TokenUsageValue>| match value {
        Some(TokenUsageValue::Counts(counts)) => Some(*counts),
        _ => None,
    };
    (counts(total), counts(last))
}

enum TokenUsageValue {
    Counts(RawCounts),
    Other,
}

impl<'de> serde::Deserialize<'de> for TokenUsageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(TokenUsageVisitor)
    }
}

struct TokenUsageVisitor;

impl<'de> serde::de::Visitor<'de> for TokenUsageVisitor {
    type Value = TokenUsageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("token usage")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut input_tokens = None;
        let mut cached_input_tokens = None;
        let mut cache_read_input_tokens = None;
        let mut cache_write_input_tokens = None;
        let mut output_tokens = None;
        let mut reasoning_output_tokens = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "input_tokens" => input_tokens = Some(map.next_value::<Value>()?),
                "cached_input_tokens" => cached_input_tokens = Some(map.next_value::<Value>()?),
                "cache_read_input_tokens" => {
                    cache_read_input_tokens = Some(map.next_value::<Value>()?)
                }
                "cache_write_input_tokens" => {
                    cache_write_input_tokens = Some(map.next_value::<Value>()?)
                }
                "output_tokens" => output_tokens = Some(map.next_value::<Value>()?),
                "reasoning_output_tokens" => {
                    reasoning_output_tokens = Some(map.next_value::<Value>()?)
                }
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        let number = |value: &Option<Value>| value.as_ref().map_or(0.0, as_number);
        let raw_input = number(&input_tokens);
        let cached = number(&cached_input_tokens)
            .max(number(&cache_read_input_tokens))
            .min(raw_input);
        let cache_write = number(&cache_write_input_tokens);
        Ok(TokenUsageValue::Counts(RawCounts {
            input: (raw_input - cached - cache_write).max(0.0),
            output: number(&output_tokens),
            cache_read: cached,
            cache_write,
            reasoning: number(&reasoning_output_tokens),
        }))
    }

    non_object_methods!(TokenUsageValue::Other);
}

#[allow(clippy::large_enum_variant)]
enum LineValue {
    Object(CodexLine),
    NonObject,
}

impl<'de> serde::Deserialize<'de> for LineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(LineVisitor)
    }
}

struct LineVisitor;

impl<'de> serde::de::Visitor<'de> for LineVisitor {
    type Value = LineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a rollout line")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut line = CodexLine::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => line.kind = Some(map.next_value::<Value>()?),
                "timestamp" => line.timestamp = Some(map.next_value::<Value>()?),
                "payload" => line.payload = Some(map.next_value::<PayloadValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(LineValue::Object(line))
    }

    non_object_methods!(LineValue::NonObject);
}

#[derive(Default)]
struct CodexLine {
    kind: Option<Value>,
    timestamp: Option<Value>,
    payload: Option<PayloadValue>,
}

#[allow(clippy::large_enum_variant)]
enum PayloadValue {
    Object(CodexPayload),
    Other,
}

impl<'de> serde::Deserialize<'de> for PayloadValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PayloadVisitor)
    }
}

struct PayloadVisitor;

impl<'de> serde::de::Visitor<'de> for PayloadVisitor {
    type Value = PayloadValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a rollout payload")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut payload = CodexPayload::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => payload.kind = Some(map.next_value::<Value>()?),
                "id" => payload.id = Some(map.next_value::<Value>()?),
                "model" => payload.model = Some(map.next_value::<Value>()?),
                "model_name" => payload.model_name = Some(map.next_value::<Value>()?),
                "role" => payload.role = Some(map.next_value::<Value>()?),
                "total_token_usage" => {
                    payload.total_token_usage = Some(map.next_value::<TokenUsageValue>()?)
                }
                "last_token_usage" => {
                    payload.last_token_usage = Some(map.next_value::<TokenUsageValue>()?)
                }
                "model_info" => payload.model_info = Some(map.next_value::<ModelInfoValue>()?),
                "info" => payload.info = Some(map.next_value::<TokenInfoValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(PayloadValue::Object(payload))
    }

    non_object_methods!(PayloadValue::Other);
}

#[derive(Default)]
struct CodexPayload {
    kind: Option<Value>,
    id: Option<Value>,
    model: Option<Value>,
    model_name: Option<Value>,
    role: Option<Value>,
    total_token_usage: Option<TokenUsageValue>,
    last_token_usage: Option<TokenUsageValue>,
    model_info: Option<ModelInfoValue>,
    info: Option<TokenInfoValue>,
}

enum ModelInfoValue {
    Object { slug: Option<Value> },
    Other,
}

impl<'de> serde::Deserialize<'de> for ModelInfoValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ModelInfoVisitor)
    }
}

struct ModelInfoVisitor;

impl<'de> serde::de::Visitor<'de> for ModelInfoVisitor {
    type Value = ModelInfoValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("model information")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut slug = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if key.as_ref() == "slug" {
                slug = Some(map.next_value::<Value>()?);
            } else {
                map.next_value::<ValidatedIgnoredAny>()?;
            }
        }
        Ok(ModelInfoValue::Object { slug })
    }

    non_object_methods!(ModelInfoValue::Other);
}

enum TokenInfoValue {
    Object {
        total_token_usage: Option<TokenUsageValue>,
        last_token_usage: Option<TokenUsageValue>,
    },
    Other,
}

impl<'de> serde::Deserialize<'de> for TokenInfoValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(TokenInfoVisitor)
    }
}

struct TokenInfoVisitor;

impl<'de> serde::de::Visitor<'de> for TokenInfoVisitor {
    type Value = TokenInfoValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("token information")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut total_token_usage = None;
        let mut last_token_usage = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "total_token_usage" => {
                    total_token_usage = Some(map.next_value::<TokenUsageValue>()?)
                }
                "last_token_usage" => last_token_usage = Some(map.next_value::<TokenUsageValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(TokenInfoValue::Object {
            total_token_usage,
            last_token_usage,
        })
    }

    non_object_methods!(TokenInfoValue::Other);
}

/// Snapshot of usage json for replay-key hashing.
fn snapshot_json(t: &RawCounts) -> String {
    // Message ids hash the JSON of the raw {input,output,cacheRead,cacheWrite,
    // reasoning} object; key order and integer formatting must stay fixed so
    // ids stay stable across releases.
    format!(
        "{{\"input\":{},\"output\":{},\"cacheRead\":{},\"cacheWrite\":{},\"reasoning\":{}}}",
        number_text(t.input),
        number_text(t.output),
        number_text(t.cache_read),
        number_text(t.cache_write),
        number_text(t.reasoning),
    )
}

#[derive(Clone, Serialize, Deserialize)]
struct FilePending {
    replay_key: String,
    timestamp: String,
    index: usize,
    tokens: RawCounts,
    turn: bool,
    model: String,
}

struct CodexFileParse {
    part: ReaderResult,
    readable: bool,
    session_id: String,
    model: Option<String>,
    pre_context_keys: Vec<String>,
    pending: Vec<FilePending>,
    file_replay_keys: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct CachedCodexFileParse {
    part: CachedFilePayload,
    readable: bool,
    session_id: String,
    model: Option<String>,
    pre_context_keys: Vec<String>,
    pending: Vec<FilePending>,
    file_replay_keys: Vec<String>,
}

fn cached_file_parse(parsed: &CodexFileParse) -> CachedCodexFileParse {
    CachedCodexFileParse {
        part: cached_reader_result(&parsed.part),
        readable: parsed.readable,
        session_id: parsed.session_id.clone(),
        model: parsed.model.clone(),
        pre_context_keys: parsed.pre_context_keys.clone(),
        pending: parsed.pending.clone(),
        file_replay_keys: parsed.file_replay_keys.clone(),
    }
}

fn uncached_file_parse(cached: CachedCodexFileParse) -> CodexFileParse {
    CodexFileParse {
        part: uncached_reader_result(cached.part),
        readable: cached.readable,
        session_id: cached.session_id,
        model: cached.model,
        pre_context_keys: cached.pre_context_keys,
        pending: cached.pending,
        file_replay_keys: cached.file_replay_keys,
    }
}

fn parse_session_file_cached(file: &str, cache_dir: Option<&Path>) -> CodexFileParse {
    super::cache::read_custom_file_with_cache(
        file,
        "codex-session",
        cache_dir,
        || parse_session_file(file),
        |parsed| bincode::serialize(&cached_file_parse(parsed)).ok(),
        |bytes| {
            bincode::deserialize::<CachedCodexFileParse>(bytes)
                .ok()
                .map(uncached_file_parse)
        },
    )
}

/// Parse one rollout file independently of replay state. Replay keys from
/// earlier files affect only whether rows are counted or emitted, never the
/// cumulative token state, so the merge can apply first-file-wins replay
/// semantics deterministically afterward.
fn parse_session_file(file: &str) -> CodexFileParse {
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();
    macro_rules! unreadable_file {
        () => {{
            skipped.clear();
            warnings.clear();
            warnings.push(ReaderWarning {
                message: format!("skipping unreadable file {file}\n"),
            });
            skipped.push(file.to_owned());
            return CodexFileParse {
                part: ReaderResult {
                    events: Vec::new(),
                    skipped,
                    warnings,
                },
                readable: false,
                session_id: String::new(),
                model: None,
                pre_context_keys: Vec::new(),
                pending: Vec::new(),
                file_replay_keys: Vec::new(),
            };
        }};
    }
    let handle = match File::open(file) {
        Ok(handle) => handle,
        Err(_) => unreadable_file!(),
    };
    let fallback_timestamp = file_mtime_iso(file);
    let mut session_id = {
        let base = basename(file);
        base.strip_suffix(".jsonl").unwrap_or(&base).to_owned()
    };
    let mut model: Option<String> = None;
    let mut previous: Option<RawCounts> = None;
    let mut after_user_input = false;
    let mut pre_context_keys = Vec::new();
    let mut pending: Vec<FilePending> = Vec::new();
    let mut file_replay_keys: Vec<String> = Vec::new();

    let mut reader = ByteLines::new(handle);
    let mut index = 0usize;
    loop {
        let raw_bytes = match reader.next_line() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(_) => unreadable_file!(),
        };
        let text = match std::str::from_utf8(raw_bytes) {
            Ok(text) => text,
            Err(_) => unreadable_file!(),
        };
        let line_index = index;
        index += 1;
        let raw = text.trim();
        if raw.is_empty() {
            continue;
        }
        let value = match serde_json::from_str::<LineValue>(raw) {
            Ok(LineValue::Object(value)) => value,
            Ok(LineValue::NonObject) => continue,
            Err(_) => {
                let loc = format!("{file}:{}", line_index + 1);
                warnings.push(ReaderWarning {
                    message: format!("skipping malformed line {loc}\n"),
                });
                skipped.push(loc);
                continue;
            }
        };
        let value = &value;
        let payload = match &value.payload {
            Some(PayloadValue::Object(payload)) => payload,
            _ => continue,
        };
        if value_str(&value.kind) == Some("session_meta") {
            session_id = payload
                .id
                .as_ref()
                .and_then(as_string)
                .unwrap_or(session_id);
            continue;
        }
        if value_str(&value.kind) == Some("turn_context") {
            let slug = match &payload.model_info {
                Some(ModelInfoValue::Object { slug: Some(slug) }) => as_string(slug),
                _ => None,
            };
            let resolved = payload
                .model
                .as_ref()
                .and_then(as_string)
                .or_else(|| payload.model_name.as_ref().and_then(as_string))
                .or(slug)
                .or_else(|| model.clone());
            model = resolved;
            continue;
        }
        if is_user_input(value, payload) {
            after_user_input = true;
            continue;
        }
        if value_str(&value.kind) != Some("event_msg")
            || value_str(&payload.kind) != Some("token_count")
        {
            continue;
        }
        let (totals, last) = token_count_payload_usage(payload);
        if totals.is_none() && last.is_none() {
            continue;
        }
        let timestamp = value
            .timestamp
            .as_ref()
            .and_then(as_string)
            .unwrap_or_else(|| fallback_timestamp.clone());
        let snap = totals.as_ref().or(last.as_ref()).expect("one is some");
        let replay_key = format!("{timestamp}:{}", snapshot_json(snap));
        file_replay_keys.push(replay_key.clone());

        let stale = match (&totals, &previous) {
            (Some(t), Some(p)) => same_counts(t, p),
            _ => false,
        };
        let mut tokens: Option<RawCounts> = None;
        if let Some(l) = &last
            && !stale
        {
            if !is_zero(l) {
                tokens = Some(*l);
            }
        } else if let Some(t) = &totals
            && !stale
        {
            let derived = match &previous {
                None => *t,
                Some(p) if !advanced(t, p) => *t,
                Some(p) => delta(t, p),
            };
            if !is_zero(&derived) {
                tokens = Some(derived);
            }
        }
        if let Some(t) = totals {
            previous = Some(t);
        }
        if let Some(t) = tokens {
            match &model {
                None => pre_context_keys.push(replay_key),
                Some(m) => pending.push(FilePending {
                    replay_key,
                    timestamp,
                    index: line_index,
                    tokens: t,
                    turn: after_user_input,
                    model: m.clone(),
                }),
            }
        }
        after_user_input = false;
    }

    CodexFileParse {
        part: ReaderResult {
            events: Vec::new(),
            skipped,
            warnings,
        },
        readable: true,
        session_id,
        model,
        pre_context_keys,
        pending,
        file_replay_keys,
    }
}

fn merge_session_file(
    file: &str,
    parsed: CodexFileParse,
    events: &mut Vec<UsageEvent>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
    seen_replay_keys: &mut std::collections::HashSet<String>,
) {
    skipped.extend(parsed.part.skipped);
    warnings.extend(parsed.part.warnings);
    if !parsed.readable {
        return;
    }
    if parsed.model.is_none() {
        warnings.push(ReaderWarning {
            message: format!("codex session without turn_context model: {file}\n"),
        });
        skipped.push(file.to_owned());
        return;
    }
    let pre_context_events = parsed
        .pre_context_keys
        .iter()
        .filter(|key| !seen_replay_keys.contains(*key))
        .count();
    if pre_context_events > 0 {
        warnings.push(ReaderWarning {
            message: format!(
                "skipping {pre_context_events} codex token event(s) before the first turn_context in {file}\n"
            ),
        });
    }
    let pending: Vec<_> = parsed
        .pending
        .into_iter()
        .filter(|item| !seen_replay_keys.contains(&item.replay_key))
        .collect();
    if pending.is_empty() {
        return;
    }
    for key in parsed.file_replay_keys {
        seen_replay_keys.insert(key);
    }
    for item in pending {
        let t = split_reasoning(item.tokens);
        events.push(UsageEvent {
            harness: "codex".to_owned(),
            timestamp: item.timestamp,
            session_id: parsed.session_id.clone(),
            message_id: format!("{file}:{}", item.index),
            turn: item.turn,
            subagent: false,
            model: item.model,
            tokens: TokenCounts {
                input: t.input as u64,
                output: t.output as u64,
                cache_read: t.cache_read as u64,
                cache_write: t.cache_write as u64,
                cache_write1h: None,
                reasoning: t.reasoning as u64,
            },
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        });
    }
}

fn codex_session_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        let dir = root.join(sub);
        if dir_exists(&dir) {
            files.extend(list_files(&dir, |name| {
                name.starts_with("rollout-") && name.ends_with(".jsonl")
            }));
        }
    }
    files
}

/// Read all codex usage events from the given root.
pub fn read_codex(root: &Path) -> ReaderResult {
    read_codex_cached(root, None)
}

fn read_codex_files_cached(files: &[String], cache_dir: Option<&Path>) -> ReaderResult {
    let chunks = map_chunks(files, |chunk| {
        chunk
            .iter()
            .map(|file| parse_session_file_cached(file, cache_dir))
            .collect::<Vec<_>>()
    });
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();
    let mut seen_replay_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (file, parsed) in files.iter().zip(chunks.into_iter().flatten()) {
        merge_session_file(
            file,
            parsed,
            &mut events,
            &mut skipped,
            &mut warnings,
            &mut seen_replay_keys,
        );
    }
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

/// Read all codex usage events, optionally reusing unchanged rollout files.
pub fn read_codex_cached(root: &Path, cache_dir: Option<&Path>) -> ReaderResult {
    read_codex_files_cached(&codex_session_files(root), cache_dir)
}
