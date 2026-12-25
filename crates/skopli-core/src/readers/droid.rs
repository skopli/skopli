use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cache::{CachedUsageEvent, cached_event, uncached_event};
use super::reader::{Reader, ReaderContext};
use super::shared::{
    MAX_READER_FILE_BYTES, ReaderResult, ReaderWarning, as_string, date_parse_ms, file_mtime_iso,
    file_stem_name, is_record, list_files, map_chunks, non_object_methods, optional_cell,
    parse_timestamp_to_iso, read_json, read_text_file, reparse_iso, required_cell,
};
use crate::types::{
    CellValue, ScalarValue, TokenCounts, UsageEvent, ValidatedIgnoredAny, optional_cell_value,
    required_cell_value, scalar_json, scalar_string,
};

const TURN_FIGURES_MARKER: &str = "\"agent_turn_figures\"";

/// The droid reader wired into the harness registry.
pub struct DroidReader;

impl Reader for DroidReader {
    fn harness_id(&self) -> &'static str {
        "droid"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let root = droid_sessions_root(ctx.env("DROID_SESSIONS_DIR"), ctx.home());
        read_droid_cached(&root, ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        vec![droid_sessions_root(
            ctx.env("DROID_SESSIONS_DIR"),
            ctx.home(),
        )]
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
    let normalized = normalize_model(captured);
    (!normalized.is_empty()).then_some(normalized)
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

enum SidecarTokens {
    Missing,
    Invalid,
    Valid(TokenCounts),
}

struct SidecarData {
    session_id: Option<String>,
    timestamp: String,
    modified: i64,
    model: Option<String>,
    provider_lock: Option<String>,
    subagent: bool,
    tokens: SidecarTokens,
}

#[derive(Deserialize)]
struct JsonlStamp {
    #[serde(rename = "type")]
    kind: Option<Value>,
    id: Option<Value>,
    timestamp: Option<Value>,
    #[serde(rename = "turnId")]
    turn_id: Option<Value>,
    #[serde(rename = "answerMessageId")]
    answer_message_id: Option<Value>,
}

#[derive(Clone)]
struct OutcomeMeta {
    timestamp: Option<String>,
    answer_message_id: Option<String>,
}

struct RawFigure {
    line_no: usize,
    value: DroidFigureLine,
    outcome: Option<OutcomeMeta>,
    prev_ts: Option<String>,
    next_ts: Option<String>,
}

struct ParsedJsonl {
    msg_ts_by_id: HashMap<String, String>,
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
    if !is_record(&raw) {
        skipped.push(file.to_owned());
        warnings.push(ReaderWarning {
            message: format!("skipping malformed droid session {file}\n"),
        });
        return None;
    }

    let tokens = match raw.get("tokenUsage") {
        None | Some(Value::Null) => SidecarTokens::Missing,
        Some(usage) if is_record(usage) => match parse_strict_tokens(usage) {
            Some(tokens) => SidecarTokens::Valid(tokens),
            None => SidecarTokens::Invalid,
        },
        Some(_) => SidecarTokens::Invalid,
    };
    let session_id = raw
        .get("session_id")
        .and_then(as_string)
        .filter(|s| !s.is_empty())
        .or_else(|| raw.get("id").and_then(as_string).filter(|s| !s.is_empty()));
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

fn non_empty_string(value: &Value) -> Option<String> {
    as_string(value).filter(|s| !s.is_empty())
}

struct StampParts {
    kind: Option<String>,
    id: Option<String>,
    timestamp: Option<String>,
    turn_id: Option<String>,
    answer_message_id: Option<String>,
}

impl JsonlStamp {
    fn into_parts(self) -> StampParts {
        StampParts {
            kind: self.kind.as_ref().and_then(non_empty_string),
            id: self.id.as_ref().and_then(non_empty_string),
            timestamp: self.timestamp.as_ref().and_then(parse_timestamp_to_iso),
            turn_id: self.turn_id.as_ref().and_then(non_empty_string),
            answer_message_id: self.answer_message_id.as_ref().and_then(non_empty_string),
        }
    }
}

#[derive(Default)]
struct DroidTokenCells {
    input_tokens: Option<CellValue>,
    output_tokens: Option<CellValue>,
    cache_read_tokens: Option<CellValue>,
    cache_creation_tokens: Option<CellValue>,
    thinking_tokens: Option<CellValue>,
    model_calls: Option<CellValue>,
}

impl<'de> serde::Deserialize<'de> for DroidTokenCells {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DroidTokenCellsVisitor)
    }
}

struct DroidTokenCellsVisitor;

impl<'de> serde::de::Visitor<'de> for DroidTokenCellsVisitor {
    type Value = DroidTokenCells;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("droid token usage")
    }

    non_object_methods!(DroidTokenCells::default());

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DroidTokenCells::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "inputTokens" => out.input_tokens = Some(map.next_value::<CellValue>()?),
                "outputTokens" => out.output_tokens = Some(map.next_value::<CellValue>()?),
                "cacheReadTokens" => out.cache_read_tokens = Some(map.next_value::<CellValue>()?),
                "cacheCreationTokens" => {
                    out.cache_creation_tokens = Some(map.next_value::<CellValue>()?)
                }
                "thinkingTokens" => out.thinking_tokens = Some(map.next_value::<CellValue>()?),
                "modelCalls" => out.model_calls = Some(map.next_value::<CellValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(out)
    }
}

fn strict_tokens_cells(cells: &DroidTokenCells) -> Option<TokenCounts> {
    Some(TokenCounts {
        input: required_cell_value(cells.input_tokens.as_ref())?,
        output: required_cell_value(cells.output_tokens.as_ref())?,
        cache_read: optional_cell_value(cells.cache_read_tokens.as_ref())?,
        cache_write: optional_cell_value(cells.cache_creation_tokens.as_ref())?,
        cache_write1h: None,
        reasoning: optional_cell_value(cells.thinking_tokens.as_ref())?,
    })
}

enum DroidModelEntryValue {
    Object(DroidTokenCells),
    Other,
}

impl<'de> serde::Deserialize<'de> for DroidModelEntryValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DroidModelEntryVisitor)
    }
}

struct DroidModelEntryVisitor;

impl<'de> serde::de::Visitor<'de> for DroidModelEntryVisitor {
    type Value = DroidModelEntryValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("droid model token usage")
    }

    non_object_methods!(DroidModelEntryValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DroidTokenCells::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "inputTokens" => out.input_tokens = Some(map.next_value::<CellValue>()?),
                "outputTokens" => out.output_tokens = Some(map.next_value::<CellValue>()?),
                "cacheReadTokens" => out.cache_read_tokens = Some(map.next_value::<CellValue>()?),
                "cacheCreationTokens" => {
                    out.cache_creation_tokens = Some(map.next_value::<CellValue>()?)
                }
                "thinkingTokens" => out.thinking_tokens = Some(map.next_value::<CellValue>()?),
                "modelCalls" => out.model_calls = Some(map.next_value::<CellValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DroidModelEntryValue::Object(out))
    }
}

enum DroidByModelValue {
    Object(HashMap<String, DroidModelEntryValue>),
    Null,
    Other,
}

impl<'de> serde::Deserialize<'de> for DroidByModelValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DroidByModelVisitor)
    }
}

struct DroidByModelVisitor;

impl<'de> serde::de::Visitor<'de> for DroidByModelVisitor {
    type Value = DroidByModelValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("droid per-model token usage")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Null)
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Other)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Other)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Other)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Other)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Other)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(DroidByModelValue::Other)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
        Ok(DroidByModelValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = HashMap::new();
        while let Some(key) = map.next_key::<String>()? {
            out.insert(key, map.next_value::<DroidModelEntryValue>()?);
        }
        Ok(DroidByModelValue::Object(out))
    }
}

struct DroidTokenUsage {
    cells: DroidTokenCells,
    by_model: Option<DroidByModelValue>,
}

enum DroidTokenUsageValue {
    Object(DroidTokenUsage),
    Other,
}

impl<'de> serde::Deserialize<'de> for DroidTokenUsageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DroidTokenUsageVisitor)
    }
}

struct DroidTokenUsageVisitor;

impl<'de> serde::de::Visitor<'de> for DroidTokenUsageVisitor {
    type Value = DroidTokenUsageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("droid token usage")
    }

    non_object_methods!(DroidTokenUsageValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut cells = DroidTokenCells::default();
        let mut by_model = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "inputTokens" => cells.input_tokens = Some(map.next_value::<CellValue>()?),
                "outputTokens" => cells.output_tokens = Some(map.next_value::<CellValue>()?),
                "cacheReadTokens" => cells.cache_read_tokens = Some(map.next_value::<CellValue>()?),
                "cacheCreationTokens" => {
                    cells.cache_creation_tokens = Some(map.next_value::<CellValue>()?)
                }
                "thinkingTokens" => cells.thinking_tokens = Some(map.next_value::<CellValue>()?),
                "byModel" => by_model = Some(map.next_value::<DroidByModelValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DroidTokenUsageValue::Object(DroidTokenUsage {
            cells,
            by_model,
        }))
    }
}

struct DroidFigures {
    token_usage: Option<DroidTokenUsageValue>,
}

enum DroidFiguresValue {
    Object(DroidFigures),
    Other,
}

impl<'de> serde::Deserialize<'de> for DroidFiguresValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DroidFiguresVisitor)
    }
}

struct DroidFiguresVisitor;

impl<'de> serde::de::Visitor<'de> for DroidFiguresVisitor {
    type Value = DroidFiguresValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("droid figures")
    }

    non_object_methods!(DroidFiguresValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut token_usage = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "tokenUsage" => token_usage = Some(map.next_value::<DroidTokenUsageValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DroidFiguresValue::Object(DroidFigures { token_usage }))
    }
}

struct DroidFigureLine {
    kind: Option<ScalarValue>,
    id: Option<ScalarValue>,
    timestamp: Option<ScalarValue>,
    turn_id: Option<ScalarValue>,
    answer_message_id: Option<ScalarValue>,
    figures: Option<DroidFiguresValue>,
}

#[allow(clippy::large_enum_variant)]
enum DroidFigureLineValue {
    Object(DroidFigureLine),
    Other,
}

impl<'de> serde::Deserialize<'de> for DroidFigureLineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DroidFigureLineVisitor)
    }
}

struct DroidFigureLineVisitor;

impl<'de> serde::de::Visitor<'de> for DroidFigureLineVisitor {
    type Value = DroidFigureLineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("droid figure line")
    }

    non_object_methods!(DroidFigureLineValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DroidFigureLine {
            kind: None,
            id: None,
            timestamp: None,
            turn_id: None,
            answer_message_id: None,
            figures: None,
        };
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => out.kind = Some(map.next_value::<ScalarValue>()?),
                "id" => out.id = Some(map.next_value::<ScalarValue>()?),
                "timestamp" => out.timestamp = Some(map.next_value::<ScalarValue>()?),
                "turnId" => out.turn_id = Some(map.next_value::<ScalarValue>()?),
                "answerMessageId" => out.answer_message_id = Some(map.next_value::<ScalarValue>()?),
                "figures" => out.figures = Some(map.next_value::<DroidFiguresValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DroidFigureLineValue::Object(out))
    }
}

fn droid_scalar_string(value: &Option<ScalarValue>) -> Option<String> {
    scalar_string(value).filter(|s| !s.is_empty())
}

fn droid_scalar_timestamp(value: &Option<ScalarValue>) -> Option<String> {
    value
        .as_ref()
        .and_then(|v| parse_timestamp_to_iso(&scalar_json(v)))
}

impl StampParts {
    fn from_figure_line(value: &DroidFigureLineValue) -> Self {
        let DroidFigureLineValue::Object(value) = value else {
            return Self {
                kind: None,
                id: None,
                timestamp: None,
                turn_id: None,
                answer_message_id: None,
            };
        };
        Self {
            kind: droid_scalar_string(&value.kind),
            id: droid_scalar_string(&value.id),
            timestamp: droid_scalar_timestamp(&value.timestamp),
            turn_id: droid_scalar_string(&value.turn_id),
            answer_message_id: droid_scalar_string(&value.answer_message_id),
        }
    }
}

fn skip_malformed_figure(
    jsonl_path: &str,
    line_no: usize,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) {
    let loc = format!("{jsonl_path}:{line_no}");
    warnings.push(ReaderWarning {
        message: format!("skipping malformed droid turn figure {loc}\n"),
    });
    skipped.push(loc);
}

fn record_stamp(
    stamp: StampParts,
    msg_ts_by_id: &mut HashMap<String, String>,
    outcomes_by_turn: &mut HashMap<String, OutcomeMeta>,
    last_ts: &mut Option<String>,
    figures: &mut [RawFigure],
    pending_next_ts: &mut Vec<usize>,
) {
    if let Some(ts) = &stamp.timestamp {
        *last_ts = Some(ts.clone());
        for fig_idx in pending_next_ts.drain(..) {
            figures[fig_idx].next_ts = Some(ts.clone());
        }
    }
    match stamp.kind.as_deref() {
        Some("session_start") => {}
        Some("agent_turn_outcome") => {
            if let Some(tid) = stamp.turn_id {
                record_outcome(
                    outcomes_by_turn,
                    tid,
                    stamp.timestamp,
                    stamp.answer_message_id,
                );
            }
        }
        _ => {
            if let (Some(id), Some(ts)) = (stamp.id, stamp.timestamp) {
                msg_ts_by_id.insert(id, ts);
            }
        }
    }
}

fn record_outcome(
    outcomes_by_turn: &mut HashMap<String, OutcomeMeta>,
    turn_id: String,
    timestamp: Option<String>,
    answer_message_id: Option<String>,
) {
    outcomes_by_turn.insert(
        turn_id,
        OutcomeMeta {
            timestamp,
            answer_message_id,
        },
    );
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
            match serde_json::from_str::<DroidFigureLineValue>(line) {
                Ok(value) => {
                    if matches!(
                        &value,
                        DroidFigureLineValue::Object(line)
                            if scalar_string(&line.kind).as_deref() == Some("agent_turn_figures")
                    ) {
                        let DroidFigureLineValue::Object(value) = value else {
                            unreachable!()
                        };
                        let fig_idx = figures.len();
                        let prev_ts = last_ts.clone();
                        if prev_ts.is_none() {
                            pending_next_ts.push(fig_idx);
                        }
                        let turn_id = droid_scalar_string(&value.turn_id);
                        let outcome = turn_id
                            .as_ref()
                            .and_then(|tid| outcomes_by_turn.remove(tid));
                        let explicit_ts = droid_scalar_timestamp(&value.timestamp);
                        figures.push(RawFigure {
                            line_no,
                            value,
                            outcome,
                            prev_ts,
                            next_ts: None,
                        });
                        if let Some(ts) = explicit_ts {
                            for pending_idx in pending_next_ts.drain(..) {
                                figures[pending_idx].next_ts = Some(ts.clone());
                            }
                            last_ts = Some(ts);
                        }
                        continue;
                    }
                    record_stamp(
                        StampParts::from_figure_line(&value),
                        &mut msg_ts_by_id,
                        &mut outcomes_by_turn,
                        &mut last_ts,
                        &mut figures,
                        &mut pending_next_ts,
                    );
                }
                Err(_) => skip_malformed_figure(jsonl_path, line_no, skipped, warnings),
            }
            continue;
        }

        let Ok(stamp) = serde_json::from_str::<JsonlStamp>(line) else {
            continue;
        };
        record_stamp(
            stamp.into_parts(),
            &mut msg_ts_by_id,
            &mut outcomes_by_turn,
            &mut last_ts,
            &mut figures,
            &mut pending_next_ts,
        );
    }

    ParsedJsonl {
        msg_ts_by_id,
        figures,
    }
}

fn resolve_figure_timestamp(fig: &RawFigure, parsed: &ParsedJsonl, fallback_ts: &str) -> String {
    if let Some(ts) = droid_scalar_timestamp(&fig.value.timestamp) {
        return ts;
    }
    let outcome = fig.outcome.as_ref();
    if let Some(ts) = outcome.and_then(|o| o.timestamp.as_ref()) {
        return ts.clone();
    }
    if let Some(ts) = outcome
        .and_then(|o| o.answer_message_id.as_ref())
        .and_then(|mid| parsed.msg_ts_by_id.get(mid))
    {
        return ts.clone();
    }
    if let Some(ts) = &fig.prev_ts {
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
    enum FigurePayload<'a> {
        Models(Vec<(&'a str, TokenCounts, Option<u64>)>),
        Single(TokenCounts),
    }

    let mut events = Vec::new();
    let mut sum_tokens = TokenCounts::default();
    let mut turn_key_counts: HashMap<String, usize> = HashMap::new();
    let mut used_turn_keys: HashSet<String> = HashSet::new();
    let mut emitted_message_ids: HashSet<String> = HashSet::new();

    for fig in &parsed.figures {
        let figures_obj = match fig.value.figures.as_ref() {
            Some(DroidFiguresValue::Object(figures)) => figures,
            _ => {
                skip_malformed_figure(ctx.jsonl_path, fig.line_no, skipped, warnings);
                continue;
            }
        };
        let token_usage = match figures_obj.token_usage.as_ref() {
            Some(DroidTokenUsageValue::Object(token_usage)) => token_usage,
            _ => {
                skip_malformed_figure(ctx.jsonl_path, fig.line_no, skipped, warnings);
                continue;
            }
        };

        let payload = match token_usage.by_model.as_ref() {
            Some(DroidByModelValue::Object(map)) if !map.is_empty() => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut per_model: Vec<(&str, TokenCounts, Option<u64>)> =
                    Vec::with_capacity(keys.len());
                let mut malformed = false;
                for raw_model in keys {
                    let entry = &map[raw_model];
                    let DroidModelEntryValue::Object(cells) = entry else {
                        malformed = true;
                        break;
                    };
                    let Some(tokens) = strict_tokens_cells(cells) else {
                        malformed = true;
                        break;
                    };
                    let calls = required_cell_value(cells.model_calls.as_ref()).filter(|&c| c > 0);
                    per_model.push((raw_model.as_str(), tokens, calls));
                }
                if malformed {
                    skip_malformed_figure(ctx.jsonl_path, fig.line_no, skipped, warnings);
                    continue;
                }
                FigurePayload::Models(per_model)
            }
            None | Some(DroidByModelValue::Null) | Some(DroidByModelValue::Object(_)) => {
                let Some(tokens) = strict_tokens_cells(&token_usage.cells) else {
                    skip_malformed_figure(ctx.jsonl_path, fig.line_no, skipped, warnings);
                    continue;
                };
                FigurePayload::Single(tokens)
            }
            Some(DroidByModelValue::Other) => {
                skip_malformed_figure(ctx.jsonl_path, fig.line_no, skipped, warnings);
                continue;
            }
        };

        let raw_turn_id = droid_scalar_string(&fig.value.turn_id);
        let timestamp = resolve_figure_timestamp(fig, parsed, ctx.fallback_ts);
        let base_turn_key = raw_turn_id.unwrap_or_else(|| format!("line-{}", fig.line_no));
        let mut occurrence = turn_key_counts.get(&base_turn_key).copied().unwrap_or(0) + 1;
        let (turn_key, message_ids) = loop {
            let candidate = if occurrence == 1 {
                base_turn_key.clone()
            } else {
                format!("{base_turn_key}#{occurrence}")
            };
            let ids: Vec<String> = match &payload {
                FigurePayload::Models(per_model) => per_model
                    .iter()
                    .map(|(raw_model, _, _)| format!("turn:{candidate}:{raw_model}"))
                    .collect(),
                FigurePayload::Single(_) => vec![format!("turn:{candidate}")],
            };
            if !used_turn_keys.contains(&candidate)
                && ids.iter().all(|id| !emitted_message_ids.contains(id))
            {
                break (candidate, ids);
            }
            occurrence += 1;
        };
        turn_key_counts.insert(base_turn_key, occurrence);
        used_turn_keys.insert(turn_key.clone());
        emitted_message_ids.extend(message_ids.iter().cloned());

        match payload {
            FigurePayload::Models(per_model) => {
                for (i, ((raw_model, tokens, calls), message_id)) in
                    per_model.into_iter().zip(message_ids).enumerate()
                {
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
                        message_id,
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
            FigurePayload::Single(tokens) => {
                add_tokens_saturating(&mut sum_tokens, &tokens);
                events.push(UsageEvent {
                    harness: "droid".to_owned(),
                    timestamp,
                    session_id: ctx.session_id.to_owned(),
                    message_id: message_ids[0].clone(),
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
        }
    }

    (events, sum_tokens)
}

struct Entry {
    events: Vec<UsageEvent>,
    modified: i64,
    skipped: Vec<String>,
    warnings: Vec<ReaderWarning>,
}

fn session_start_id_from_jsonl_text(content: &str) -> Option<String> {
    for raw_line in content.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || !line.contains("\"session_start\"") {
            continue;
        }
        let Ok(stamp) = serde_json::from_str::<JsonlStamp>(line) else {
            continue;
        };
        let stamp = stamp.into_parts();
        if stamp.kind.as_deref() == Some("session_start") {
            return stamp.id;
        }
    }
    None
}

struct ParsedEntry {
    session_id: String,
    entry: Entry,
}

#[derive(Serialize, Deserialize)]
struct CachedParsedEntry {
    session_id: String,
    modified: i64,
    events: Vec<CachedUsageEvent>,
    skipped: Vec<String>,
    warnings: Vec<String>,
}

fn cached_parsed_entry(parsed: &ParsedEntry) -> CachedParsedEntry {
    CachedParsedEntry {
        session_id: parsed.session_id.clone(),
        modified: parsed.entry.modified,
        events: parsed.entry.events.iter().map(cached_event).collect(),
        skipped: parsed.entry.skipped.clone(),
        warnings: parsed
            .entry
            .warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
    }
}

fn uncached_parsed_entry(cached: CachedParsedEntry) -> ParsedEntry {
    ParsedEntry {
        session_id: cached.session_id,
        entry: Entry {
            events: cached.events.into_iter().map(uncached_event).collect(),
            modified: cached.modified,
            skipped: cached.skipped,
            warnings: cached
                .warnings
                .into_iter()
                .map(|message| ReaderWarning { message })
                .collect(),
        },
    }
}

fn read_droid_entry_cached(
    stem: &str,
    files: &SessionFiles,
    cache_dir: Option<&Path>,
) -> Option<ParsedEntry> {
    let settings = files
        .settings
        .clone()
        .unwrap_or_else(|| format!("{stem}.settings.json"));
    let jsonl = files
        .jsonl
        .clone()
        .unwrap_or_else(|| format!("{stem}.jsonl"));
    let paths = vec![PathBuf::from(settings), PathBuf::from(jsonl)];
    super::cache::read_custom_paths_with_cache(
        stem,
        &paths,
        "droid-entry",
        cache_dir,
        || read_droid_entry(stem, files),
        |parsed| bincode::serialize(&parsed.as_ref().map(cached_parsed_entry)).ok(),
        |bytes| {
            bincode::deserialize::<Option<CachedParsedEntry>>(bytes)
                .ok()
                .map(|cached| cached.map(uncached_parsed_entry))
        },
    )
}

fn read_droid_entry(stem: &str, files: &SessionFiles) -> Option<ParsedEntry> {
    let mut entry_skipped = Vec::new();
    let mut entry_warnings = Vec::new();
    let sidecar = files
        .settings
        .as_deref()
        .and_then(|f| parse_sidecar(f, &mut entry_skipped, &mut entry_warnings));

    let jsonl_text =
        files
            .jsonl
            .as_deref()
            .and_then(|f| match read_text_file(f, MAX_READER_FILE_BYTES) {
                Some(text) => Some(text),
                None => {
                    entry_skipped.push(f.to_owned());
                    entry_warnings.push(ReaderWarning {
                        message: format!("skipping unreadable droid transcript {f}\n"),
                    });
                    None
                }
            });

    let jsonl_session_id = jsonl_text
        .as_deref()
        .and_then(session_start_id_from_jsonl_text);
    let stem_name = file_stem_name(&format!("{stem}.jsonl"));
    let session_id = sidecar
        .as_ref()
        .and_then(|s| s.session_id.clone())
        .or(jsonl_session_id)
        .unwrap_or(stem_name);

    let settings_modified = files
        .settings
        .as_deref()
        .and_then(|f| date_parse_ms(&file_mtime_iso(f)));
    let jsonl_modified = files
        .jsonl
        .as_deref()
        .and_then(|f| date_parse_ms(&file_mtime_iso(f)));
    let mut modified = sidecar.as_ref().map(|s| s.modified).unwrap_or(0);
    for file_modified in [settings_modified, jsonl_modified].into_iter().flatten() {
        modified = modified.max(file_modified);
    }

    let has_marker = jsonl_text
        .as_deref()
        .is_some_and(|t| t.contains(TURN_FIGURES_MARKER));
    let parsed_jsonl = if has_marker {
        if let (Some(jp), Some(jt)) = (files.jsonl.as_deref(), jsonl_text.as_deref()) {
            Some(scan_jsonl_for_figures(
                jp,
                jt,
                &mut entry_skipped,
                &mut entry_warnings,
            ))
        } else {
            None
        }
    } else {
        None
    };

    let resolved_model = sidecar
        .as_ref()
        .and_then(|s| s.model.as_deref())
        .map(normalize_model)
        .filter(|m| !m.is_empty())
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

    if let (Some(parsed), Some(jsonl_path)) = (&parsed_jsonl, files.jsonl.as_deref())
        && !parsed.figures.is_empty()
    {
        let fig_ctx = FigureContext {
            jsonl_path,
            session_id: &session_id,
            fallback_model: &resolved_model,
            fallback_ts: &fallback_ts,
            subagent,
        };
        let (fig_events, fig_sum) =
            parse_figure_events(&fig_ctx, parsed, &mut entry_skipped, &mut entry_warnings);
        session_events = fig_events;
        sum_fig = fig_sum;
    }

    if let Some(sc) = sidecar.as_ref() {
        match &sc.tokens {
            SidecarTokens::Invalid => {
                if let Some(settings) = files.settings.as_deref() {
                    entry_skipped.push(settings.to_owned());
                    entry_warnings.push(ReaderWarning {
                        message: if session_events.is_empty() {
                            format!("skipping malformed droid session {settings}\n")
                        } else {
                            format!("ignoring malformed droid token usage {settings}\n")
                        },
                    });
                }
            }
            SidecarTokens::Missing if session_events.is_empty() => {
                if let Some(settings) = files.settings.as_deref() {
                    entry_skipped.push(settings.to_owned());
                    entry_warnings.push(ReaderWarning {
                        message: format!("skipping malformed droid session {settings}\n"),
                    });
                }
            }
            _ => {}
        }
    }

    if session_events.is_empty() {
        if let Some(sc) = sidecar.as_ref()
            && let SidecarTokens::Valid(tokens) = &sc.tokens
        {
            session_events.push(UsageEvent {
                harness: "droid".to_owned(),
                timestamp: sc.timestamp.clone(),
                session_id: session_id.clone(),
                message_id: session_id.clone(),
                turn: false,
                subagent,
                model: resolved_model,
                tokens: tokens.clone(),
                calls: None,
                cost_usd: None,
                workspace: None,
                title: None,
            });
        }
    } else if let Some(sc) = sidecar.as_ref()
        && let SidecarTokens::Valid(tokens) = &sc.tokens
    {
        // Preserve pre-figure cumulative usage (or in-progress unfigured calls)
        // without double-counting the turns already emitted from agent_turn_figures.
        let residual = saturating_sub_tokens(tokens, &sum_fig);
        if has_any_tokens(&residual) {
            session_events.push(UsageEvent {
                harness: "droid".to_owned(),
                timestamp: sc.timestamp.clone(),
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

    if files.settings.is_none()
        && session_events.is_empty()
        && entry_skipped.is_empty()
        && entry_warnings.is_empty()
    {
        return None;
    }

    Some(ParsedEntry {
        session_id,
        entry: Entry {
            events: session_events,
            modified,
            skipped: entry_skipped,
            warnings: entry_warnings,
        },
    })
}

/// Read all droid usage events.
pub fn read_droid(root: &Path) -> ReaderResult {
    read_droid_cached(root, None)
}

/// Read all droid usage events, optionally reusing unchanged session entries.
pub fn read_droid_cached(root: &Path, cache_dir: Option<&Path>) -> ReaderResult {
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

    let stems: Vec<(String, SessionFiles)> = by_stem.into_iter().collect();
    let parsed_entries: Vec<ParsedEntry> = map_chunks(&stems, |chunk| {
        chunk
            .iter()
            .filter_map(|(stem, files)| read_droid_entry_cached(stem, files, cache_dir))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();

    let mut by_session: HashMap<String, Entry> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();

    for parsed in parsed_entries {
        if let Some(prior) = by_session.get(&parsed.session_id)
            && prior.modified > parsed.entry.modified
        {
            continue;
        }
        if by_session
            .insert(parsed.session_id.clone(), parsed.entry)
            .is_none()
        {
            order.push(parsed.session_id);
        }
    }

    // sort by modified ascending (stable within equal keys via insertion order)
    let mut entries: Vec<Entry> = order
        .into_iter()
        .filter_map(|k| by_session.remove(&k))
        .collect();
    entries.sort_by(|a, b| a.modified.cmp(&b.modified));
    let mut events = Vec::new();
    for entry in entries {
        events.extend(entry.events);
        skipped.extend(entry.skipped);
        warnings.extend(entry.warnings);
    }
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    use super::super::shared::scratch_dir;
    use super::read_droid;

    fn set_mtime(path: &std::path::Path, seconds: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }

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
                r#"{"type":"message","id":"m1","timestamp":"2026-12-23T15:09:12.000Z","agent_turn_figures":"mentioned","message":{"role":"user","content":[{"type":"text","text":"inspect marker semantics"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.join("fp.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-23T15:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("fp.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"fp"}"#,
                "\n",
                r#"{"type":"message","id":"mfp","timestamp":"2026-12-23T15:20:00.000Z","agent_turn_figures":"mentioned","message":{"role":"user","content":[{"type":"text","text":"inspect marker semantics"}]}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"real","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert!(res.skipped.is_empty());
        assert_eq!(res.events.len(), 2);
        let event = |id: &str| {
            res.events
                .iter()
                .find(|e| e.message_id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
        };
        assert_eq!(event("sess").tokens.input, 184696);
        assert_eq!(event("sess").timestamp, "2026-12-23T15:09:10.123Z");
        assert_eq!(event("turn:real").timestamp, "2026-12-23T15:20:00.000Z");
    }

    #[test]
    fn figure_timestamp_uses_explicit_outcome_answer_prev_next_then_sidecar() {
        let dir = scratch_dir("droid-ts-order");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"s"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-next","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"message","id":"m-answer","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"message","id":"m-interloper","timestamp":"2026-12-22T10:05:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_outcome","turnId":"t-answer","answerMessageId":"m-answer"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-answer","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_outcome","turnId":"t-outcome","timestamp":"2026-12-22T11:00:00.000Z","answerMessageId":"m-answer"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-outcome","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_outcome","turnId":"t-explicit","timestamp":"2026-12-22T13:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-explicit","timestamp":"2026-12-22T12:00:00.000Z","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-prev","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"message","id":"m-later","timestamp":"2026-12-23T09:00:00.000Z"}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.join("fb.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-19T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("fb.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"fb"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-fallback","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 6);
        let ts = |id: &str| {
            res.events
                .iter()
                .find(|e| e.message_id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
                .timestamp
                .as_str()
        };
        assert_eq!(ts("turn:t-next"), "2026-12-22T10:00:00.000Z");
        assert_eq!(ts("turn:t-answer"), "2026-12-22T10:00:00.000Z");
        assert_eq!(ts("turn:t-outcome"), "2026-12-22T11:00:00.000Z");
        assert_eq!(ts("turn:t-explicit"), "2026-12-22T12:00:00.000Z");
        assert_eq!(ts("turn:t-prev"), "2026-12-22T12:00:00.000Z");
        assert_eq!(ts("turn:t-fallback"), "2026-12-19T01:00:00.000Z");
    }

    #[test]
    fn duplicate_turn_outcomes_stay_with_their_own_figure() {
        let dir = scratch_dir("droid-dup-outcome");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"s"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_outcome","turnId":"dup","answerMessageId":"m1"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"dup","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"message","id":"m2","timestamp":"2026-12-23T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_outcome","turnId":"dup","answerMessageId":"m2"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"dup","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"message","id":"m3","timestamp":"2026-12-24T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"dup","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 3);
        assert_eq!(res.events[0].message_id, "turn:dup");
        assert_eq!(res.events[0].timestamp, "2026-12-22T10:00:00.000Z");
        assert_eq!(res.events[1].message_id, "turn:dup#2");
        assert_eq!(res.events[1].timestamp, "2026-12-23T10:00:00.000Z");
        assert_eq!(res.events[2].message_id, "turn:dup#3");
        assert_eq!(res.events[2].timestamp, "2026-12-24T10:00:00.000Z");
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
        assert_eq!(res.events[0].message_id, "turn:t1:gemini-4-neon");
        assert!(res.events[0].turn);
        assert!(!res.events[0].subagent);
        assert_eq!(res.events[0].tokens.input, 100);
        assert_eq!(res.events[0].tokens.output, 20);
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

    #[test]
    fn residual_saturates_per_counter_and_preserves_subagent() {
        let dir = scratch_dir("droid-residual-subagent");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","tags":[{"name":"subagent"}],"providerLockTimestamp":"2026-12-22T12:00:00.000Z","tokenUsage":{"inputTokens":10,"outputTokens":5,"cacheReadTokens":5,"cacheCreationTokens":8,"thinkingTokens":2}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"s"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_outcome","turnId":"t1","answerMessageId":"m1"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t1","figures":{"tokenUsage":{"inputTokens":20,"outputTokens":3,"cacheReadTokens":2,"cacheCreationTokens":4,"thinkingTokens":3,"byModel":{"gemini-4-neon":{"inputTokens":20,"outputTokens":3,"cacheReadTokens":2,"cacheCreationTokens":4,"thinkingTokens":3,"modelCalls":1}}}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 2);
        assert!(res.events.iter().all(|e| e.subagent));
        let residual = res
            .events
            .iter()
            .find(|e| e.message_id == "s:residual")
            .unwrap();
        assert!(!residual.turn);
        assert_eq!(residual.timestamp, "2026-12-22T12:00:00.000Z");
        assert_eq!(residual.tokens.input, 0);
        assert_eq!(residual.tokens.output, 2);
        assert_eq!(residual.tokens.cache_read, 3);
        assert_eq!(residual.tokens.cache_write, 4);
        assert_eq!(residual.tokens.reasoning, 0);
    }

    #[test]
    fn sidecar_metadata_survives_missing_or_invalid_token_usage() {
        let dir = scratch_dir("droid-sidecar-metadata");
        fs::write(
            dir.join("missing.settings.json"),
            r#"{"session_id":"missing-id","model":"claude-opus-5-5","tags":[{"name":"subagent"}],"providerLockTimestamp":"2026-12-20T01:00:00.000Z"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("missing.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"missing-id"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t1","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.join("invalid.settings.json"),
            r#"{"session_id":"invalid-id","model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":-1,"outputTokens":1}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("invalid.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"invalid-id"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T11:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t1","figures":{"tokenUsage":{"inputTokens":20,"outputTokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert_eq!(res.events.len(), 2);
        assert_eq!(res.warnings.len(), 1, "warnings: {:?}", res.warnings);
        assert!(
            res.warnings[0]
                .message
                .contains("ignoring malformed droid token usage")
        );
        let missing = res
            .events
            .iter()
            .find(|e| e.session_id == "missing-id")
            .unwrap();
        assert!(missing.subagent);
        assert_eq!(missing.model, "claude-opus-5-5");
        assert_eq!(missing.timestamp, "2026-12-22T10:00:00.000Z");
        let invalid = res
            .events
            .iter()
            .find(|e| e.session_id == "invalid-id")
            .unwrap();
        assert_eq!(invalid.model, "gemini-4-neon");
        assert_eq!(invalid.tokens.input, 20);
    }

    #[test]
    fn unreadable_jsonl_is_diagnosed_and_falls_back_to_sidecar() {
        let dir = scratch_dir("droid-unreadable-jsonl");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-22T12:00:00.000Z","tokenUsage":{"inputTokens":77,"outputTokens":11}}"#,
        )
        .unwrap();
        fs::write(dir.join("s.jsonl"), [0xff, 0xfe, 0xfd]).unwrap();

        let res = read_droid(&dir);
        assert_eq!(res.warnings.len(), 1);
        assert!(
            res.warnings[0]
                .message
                .contains("skipping unreadable droid transcript")
        );
        assert_eq!(res.skipped.len(), 1);
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].message_id, "s");
        assert_eq!(res.events[0].tokens.input, 77);
    }

    #[test]
    fn empty_sidecar_ids_and_models_use_fallbacks() {
        let dir = scratch_dir("droid-empty-fallbacks");
        fs::write(
            dir.join("fallback.settings.json"),
            r#"{"session_id":"","id":"","model":"","providerLock":"google","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("fallback.jsonl"),
            concat!(
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].session_id, "fallback");
        assert_eq!(res.events[0].model, "gemini-unknown");
        assert_eq!(res.events[0].message_id, "turn:line-2");
    }

    #[test]
    fn malformed_marker_lines_are_diagnosed_without_partial_model_events() {
        let dir = scratch_dir("droid-malformed-lines");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"s"}"#,
                "\n",
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"partial","figures":{"tokenUsage":{"inputTokens":9,"outputTokens":3,"byModel":{"good":{"inputTokens":5,"outputTokens":2},"bad":{"inputTokens":"x","outputTokens":1}}}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"broken","figures":{"tokenUsage":"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"nonobject","figures":{"tokenUsage":{"inputTokens":9,"outputTokens":3,"byModel":"oops"}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","figures":{"tokenUsage":{"inputTokens":5,"outputTokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert_eq!(res.warnings.len(), 3, "warnings: {:?}", res.warnings);
        assert_eq!(res.skipped.len(), 3);
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].message_id, "turn:line-6");
        assert_eq!(res.events[0].tokens.input, 5);
        assert_eq!(res.events[0].tokens.output, 2);
    }

    #[test]
    fn lenient_stamps_keep_timestamps_when_neighboring_fields_have_unexpected_types() {
        let dir = scratch_dir("droid-lenient-stamps");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"message","id":42,"turnId":7,"timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","figures":{"tokenUsage":{"inputTokens":10,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].timestamp, "2026-12-22T10:00:00.000Z");
    }

    #[test]
    fn turn_key_suffixes_do_not_collide_with_literal_turn_ids() {
        let dir = scratch_dir("droid-turn-key-collisions");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":0,"outputTokens":0}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"message","id":"m1","timestamp":"2026-12-22T10:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t","figures":{"tokenUsage":{"inputTokens":1,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t","figures":{"tokenUsage":{"inputTokens":1,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t#2","figures":{"tokenUsage":{"inputTokens":1,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"x","figures":{"tokenUsage":{"inputTokens":1,"outputTokens":1,"byModel":{"m":{"inputTokens":1,"outputTokens":1}}}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"x:m","figures":{"tokenUsage":{"inputTokens":1,"outputTokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        let mut ids: Vec<&str> = res.events.iter().map(|e| e.message_id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["turn:t", "turn:t#2", "turn:t#2#2", "turn:x:m", "turn:x:m#2"]
        );
    }

    #[test]
    fn duplicate_sessions_keep_only_the_newest_copy_and_its_diagnostics() {
        let dir = scratch_dir("droid-duplicate-dedup");
        let old_settings = dir.join("old.settings.json");
        let old_jsonl = dir.join("old.jsonl");
        fs::write(
            &old_settings,
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":100,"outputTokens":10}}"#,
        )
        .unwrap();
        fs::write(
            &old_jsonl,
            concat!(
                r#"{"type":"session_start","id":"shared"}"#,
                "\n",
                r#"{"type":"message","id":"m-old","timestamp":"2026-12-20T02:00:00.000Z"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"old-turn","figures":{"tokenUsage":{"inputTokens":5,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"broken""#,
                "\n",
            ),
        )
        .unwrap();

        let newer_dir = dir.join("copy");
        fs::create_dir(&newer_dir).unwrap();
        let new_settings = newer_dir.join("new.settings.json");
        let new_jsonl = newer_dir.join("new.jsonl");
        fs::write(
            &new_settings,
            r#"{"model":"gemini-4-neon","providerLockTimestamp":"2026-12-21T01:00:00.000Z","tokenUsage":{"inputTokens":77,"outputTokens":7}}"#,
        )
        .unwrap();
        fs::write(
            &new_jsonl,
            concat!(
                r#"{"type":"session_start","id":"shared"}"#,
                "\n",
                r#"{"type":"message","id":"m-new","timestamp":"2026-12-21T02:00:00.000Z"}"#,
                "\n",
            ),
        )
        .unwrap();
        set_mtime(&old_settings, 2_000);
        set_mtime(&old_jsonl, 2_000);
        set_mtime(&new_settings, 1_000);
        set_mtime(&new_jsonl, 3_000);

        let res = read_droid(&dir);
        assert_eq!(res.events.len(), 1, "events: {:?}", res.events);
        assert_eq!(res.events[0].session_id, "shared");
        assert_eq!(res.events[0].message_id, "shared");
        assert_eq!(res.events[0].tokens.input, 77);
        assert!(res.skipped.is_empty(), "skipped: {:?}", res.skipped);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
    }

    #[test]
    fn zero_event_duplicate_copies_do_not_leak_diagnostics_in_either_order() {
        let dir = scratch_dir("droid-zero-dedup");
        let write_settings = |name: &str, session: &str, input: &str, modified: u64| {
            let path = dir.join(format!("{name}.settings.json"));
            fs::write(
                &path,
                format!(
                    r#"{{"session_id":"{session}","model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{{"inputTokens":{input},"outputTokens":1}}}}"#
                ),
            )
            .unwrap();
            set_mtime(&path, modified);
        };
        write_settings("a-old-normal", "shared-normal", "\"bad\"", 1_000);
        write_settings("z-new-normal", "shared-normal", "11", 2_000);
        write_settings("a-new-reverse", "shared-reverse", "13", 2_000);
        write_settings("z-old-reverse", "shared-reverse", "\"bad\"", 1_000);

        let res = read_droid(&dir);
        assert_eq!(res.events.len(), 2, "events: {:?}", res.events);
        assert!(
            res.events
                .iter()
                .any(|e| e.session_id == "shared-normal" && e.tokens.input == 11)
        );
        assert!(
            res.events
                .iter()
                .any(|e| e.session_id == "shared-reverse" && e.tokens.input == 13)
        );
        assert!(res.skipped.is_empty(), "skipped: {:?}", res.skipped);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
    }

    #[test]
    fn inert_orphan_jsonl_never_supersedes_valid_session_usage() {
        let dir = scratch_dir("droid-inert-orphan");
        let write_jsonl = |name: &str, session: &str, modified: u64| {
            let path = dir.join(format!("{name}.jsonl"));
            fs::write(
                &path,
                format!(
                    r#"{{"type":"session_start","id":"{session}"}}
{{"type":"message","id":"m","timestamp":"2026-12-21T02:00:00.000Z"}}
"#
                ),
            )
            .unwrap();
            set_mtime(&path, modified);
        };
        let write_settings = |name: &str, session: &str, input: u64, modified: u64| {
            let path = dir.join(format!("{name}.settings.json"));
            fs::write(
                &path,
                format!(
                    r#"{{"session_id":"{session}","model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{{"inputTokens":{input},"outputTokens":1}}}}"#
                ),
            )
            .unwrap();
            set_mtime(&path, modified);
        };
        write_jsonl("a-orphan-normal", "shared-normal", 2_000);
        write_settings("z-valid-normal", "shared-normal", 17, 1_000);
        write_settings("a-valid-reverse", "shared-reverse", 19, 1_000);
        write_jsonl("z-orphan-reverse", "shared-reverse", 2_000);

        let res = read_droid(&dir);
        assert_eq!(res.events.len(), 2, "events: {:?}", res.events);
        assert!(
            res.events
                .iter()
                .any(|e| e.session_id == "shared-normal" && e.tokens.input == 17)
        );
        assert!(
            res.events
                .iter()
                .any(|e| e.session_id == "shared-reverse" && e.tokens.input == 19)
        );
        assert!(res.skipped.is_empty(), "skipped: {:?}", res.skipped);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
    }

    #[test]
    fn corrupt_newer_settings_copy_wins_and_stays_diagnosed() {
        let dir = scratch_dir("droid-corrupt-mtime");
        let corrupt = dir.join("shared.settings.json");
        fs::write(&corrupt, "not json").unwrap();
        set_mtime(&corrupt, 2_000);
        let copy_dir = dir.join("copy");
        fs::create_dir(&copy_dir).unwrap();
        let valid = copy_dir.join("old.settings.json");
        fs::write(
            &valid,
            r#"{"session_id":"shared","model":"gemini-4-neon","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":23,"outputTokens":1}}"#,
        )
        .unwrap();
        set_mtime(&valid, 1_000);

        let res = read_droid(&dir);
        assert!(res.events.is_empty(), "events: {:?}", res.events);
        assert_eq!(res.skipped.len(), 1, "skipped: {:?}", res.skipped);
        assert_eq!(res.warnings.len(), 1, "warnings: {:?}", res.warnings);
    }

    #[test]
    fn missing_turn_ids_and_empty_by_model_use_line_keys_and_top_level_tokens() {
        let dir = scratch_dir("droid-empty-by-model");
        fs::write(
            dir.join("s.settings.json"),
            r#"{"model":"fallback-model","providerLockTimestamp":"2026-12-20T01:00:00.000Z","tokenUsage":{"inputTokens":12,"outputTokens":2}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                r#"{"type":"session_start","id":"s"}"#,
                "\n",
                r#"{"type":"agent_turn_figures","timestamp":"2026-12-21T01:00:00.000Z","figures":{"tokenUsage":{"inputTokens":5,"outputTokens":1}}}"#,
                "\n",
                r#"{"type":"agent_turn_figures","turnId":"t-empty","timestamp":"2026-12-21T02:00:00.000Z","figures":{"tokenUsage":{"inputTokens":7,"outputTokens":1,"byModel":{}}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let res = read_droid(&dir);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.events.len(), 2);
        assert_eq!(res.events[0].message_id, "turn:line-2");
        assert_eq!(res.events[0].model, "fallback-model");
        assert_eq!(res.events[0].tokens.input, 5);
        assert_eq!(res.events[0].calls, None);
        assert_eq!(res.events[1].message_id, "turn:t-empty");
        assert_eq!(res.events[1].model, "fallback-model");
        assert_eq!(res.events[1].tokens.input, 7);
    }
}
