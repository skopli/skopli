use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::cache::{CachedUsageEvent, cached_event, uncached_event};
use super::reader::{Reader, ReaderContext};
use super::shared::{
    ByteLines, ReaderResult, ReaderWarning, date_parse_ms, dir_exists, file_mtime_iso, list_files,
    map_chunks, non_object_methods, parent_dir_name, read_files_chunked_cached,
};
use crate::time::to_iso_string;
use crate::types::{
    CellValue, ScalarValue, TokenCounts, UsageEvent, ValidatedIgnoredAny, scalar_f64, scalar_string,
};

/// Copilot CLI records usage in two places: the always-on session state
/// (`~/.copilot/session-state/<id>/events.jsonl`, one `session.usage_record`
/// per model request) and the opt-in OTel file exporter. Session state owns
/// every session it records; OTel events are kept only for sessions the
/// session state does not know, so a request is never counted twice. An OTel
/// record that names no session cannot be shown to be unknown to it, so while
/// session state records usage such a record is dropped with a diagnostic.
pub struct CopilotReader;

impl Reader for CopilotReader {
    fn harness_id(&self) -> &'static str {
        "copilot"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let mut result = read_copilot_session_state_cached(
            &copilot_session_state_root(ctx.home()),
            ctx.usage_cache_dir(),
        );
        let owned: HashSet<&str> = result
            .events
            .iter()
            .map(|e| e.session_id.as_str())
            .collect();
        let otel = read_otel(
            &copilot_otel_root(ctx.env("COPILOT_OTEL_FILE_EXPORTER_PATH"), ctx.home()),
            (!owned.is_empty()).then_some(&owned),
            ctx.usage_cache_dir(),
        );
        result.events.extend(otel.events);
        result.skipped.extend(otel.skipped);
        result.warnings.extend(otel.warnings);
        result
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        vec![
            copilot_session_state_root(ctx.home()),
            copilot_otel_root(ctx.env("COPILOT_OTEL_FILE_EXPORTER_PATH"), ctx.home()),
        ]
    }
}

pub fn copilot_session_state_root(home: &Path) -> PathBuf {
    home.join(".copilot").join("session-state")
}

fn unreadable_file_result(file: &str) -> ReaderResult {
    ReaderResult {
        events: Vec::new(),
        skipped: vec![file.to_owned()],
        warnings: vec![ReaderWarning {
            message: format!("skipping unreadable file {file}\n"),
        }],
    }
}

fn read_session_state_file(file: &str) -> ReaderResult {
    let mut result = ReaderResult::default();
    let handle = match std::fs::File::open(file) {
        Ok(handle) => handle,
        Err(_) => return unreadable_file_result(file),
    };
    let mut lines = ByteLines::new(handle);
    let mut session = SessionHeader::default();
    let mut index = 0_usize;
    loop {
        let raw = match lines.next_line() {
            Ok(Some(raw)) => raw,
            Ok(None) => break,
            Err(_) => return unreadable_file_result(file),
        };
        let line = match std::str::from_utf8(raw) {
            Ok(line) => line.trim(),
            Err(_) => return unreadable_file_result(file),
        };
        if line.is_empty() {
            index += 1;
            continue;
        }
        let line = match serde_json::from_str::<CopilotLineValue>(line) {
            Ok(value) => value,
            Err(_) => {
                let loc = format!("{file}:{}", index + 1);
                result.warnings.push(ReaderWarning {
                    message: format!("skipping malformed line {loc}\n"),
                });
                result.skipped.push(loc);
                index += 1;
                continue;
            }
        };
        let CopilotLineValue::Object(line) = line else {
            index += 1;
            continue;
        };
        match scalar_string(&line.kind).as_deref() {
            Some("session.start") => {
                if let Some(data) = line.data.as_ref() {
                    session = SessionHeader::parse_select(data);
                }
            }
            Some("session.usage_record") => {
                let session_id = session.id.clone().unwrap_or_else(|| parent_dir_name(file));
                match usage_record_event_select(&line, &session_id, session.workspace.clone()) {
                    Some(event) => result.events.push(event),
                    None => {
                        let location = format!("{file}:{}", index + 1);
                        result.skipped.push(location.clone());
                        result.warnings.push(ReaderWarning {
                            message: format!(
                                "skipping malformed copilot usage record {location}\n"
                            ),
                        });
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    result
}

/// Read `events.jsonl` session logs under the session-state root. The
/// `session.start` record names the session and its working directory; each
/// `session.usage_record` carries one request's model and token counts.
pub fn read_copilot_session_state(root: &Path) -> ReaderResult {
    read_copilot_session_state_cached(root, None)
}

pub fn read_copilot_session_state_cached(root: &Path, cache_dir: Option<&Path>) -> ReaderResult {
    let files = list_files(root, |name| name == "events.jsonl");
    read_files_chunked_cached(
        &files,
        "copilot-session-state",
        cache_dir,
        |file, skipped, warnings| {
            let result = read_session_state_file(file);
            skipped.extend(result.skipped);
            warnings.extend(result.warnings);
            result.events
        },
    )
}

#[derive(Default)]
struct CopilotUsage {
    model: Option<ScalarValue>,
    input_tokens: Option<CellValue>,
    output_tokens: Option<CellValue>,
    cache_read_tokens: Option<CellValue>,
    cache_write_tokens: Option<CellValue>,
}

enum CopilotUsageValue {
    Object(CopilotUsage),
    Other,
}

impl<'de> serde::Deserialize<'de> for CopilotUsageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(CopilotUsageVisitor)
    }
}

struct CopilotUsageVisitor;

impl<'de> serde::de::Visitor<'de> for CopilotUsageVisitor {
    type Value = CopilotUsageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("copilot usage")
    }

    non_object_methods!(CopilotUsageValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = CopilotUsage::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "model" => out.model = Some(map.next_value::<ScalarValue>()?),
                "inputTokens" => out.input_tokens = Some(map.next_value::<CellValue>()?),
                "outputTokens" => out.output_tokens = Some(map.next_value::<CellValue>()?),
                "cacheReadTokens" => out.cache_read_tokens = Some(map.next_value::<CellValue>()?),
                "cacheWriteTokens" => out.cache_write_tokens = Some(map.next_value::<CellValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(CopilotUsageValue::Object(out))
    }
}

#[derive(Default)]
struct CopilotContext {
    cwd: Option<ScalarValue>,
}

enum CopilotContextValue {
    Object(CopilotContext),
    Other,
}

impl<'de> serde::Deserialize<'de> for CopilotContextValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(CopilotContextVisitor)
    }
}

struct CopilotContextVisitor;

impl<'de> serde::de::Visitor<'de> for CopilotContextVisitor {
    type Value = CopilotContextValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("copilot context")
    }

    non_object_methods!(CopilotContextValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = CopilotContext::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "cwd" => out.cwd = Some(map.next_value::<ScalarValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(CopilotContextValue::Object(out))
    }
}

#[derive(Default)]
struct CopilotData {
    session_id: Option<ScalarValue>,
    context: Option<CopilotContextValue>,
    usage: Option<CopilotUsageValue>,
}

enum CopilotDataValue {
    Object(CopilotData),
    Other,
}

impl<'de> serde::Deserialize<'de> for CopilotDataValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(CopilotDataVisitor)
    }
}

struct CopilotDataVisitor;

impl<'de> serde::de::Visitor<'de> for CopilotDataVisitor {
    type Value = CopilotDataValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("copilot event data")
    }

    non_object_methods!(CopilotDataValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = CopilotData::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "sessionId" => out.session_id = Some(map.next_value::<ScalarValue>()?),
                "context" => out.context = Some(map.next_value::<CopilotContextValue>()?),
                "usage" => out.usage = Some(map.next_value::<CopilotUsageValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(CopilotDataValue::Object(out))
    }
}

struct CopilotLine {
    kind: Option<ScalarValue>,
    id: Option<ScalarValue>,
    timestamp: Option<ScalarValue>,
    data: Option<CopilotDataValue>,
}

#[allow(clippy::large_enum_variant)]
enum CopilotLineValue {
    Object(CopilotLine),
    Other,
}

impl<'de> serde::Deserialize<'de> for CopilotLineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(CopilotLineVisitor)
    }
}

struct CopilotLineVisitor;

impl<'de> serde::de::Visitor<'de> for CopilotLineVisitor {
    type Value = CopilotLineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("copilot session-state line")
    }

    non_object_methods!(CopilotLineValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = CopilotLine {
            kind: None,
            id: None,
            timestamp: None,
            data: None,
        };
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => out.kind = Some(map.next_value::<ScalarValue>()?),
                "id" => out.id = Some(map.next_value::<ScalarValue>()?),
                "timestamp" => out.timestamp = Some(map.next_value::<ScalarValue>()?),
                "data" => out.data = Some(map.next_value::<CopilotDataValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(CopilotLineValue::Object(out))
    }
}

#[derive(Default)]
struct SessionHeader {
    id: Option<String>,
    workspace: Option<String>,
}

impl SessionHeader {
    fn parse_select(data: &CopilotDataValue) -> Self {
        let CopilotDataValue::Object(data) = data else {
            return SessionHeader::default();
        };
        let workspace = match data.context.as_ref() {
            Some(CopilotContextValue::Object(context)) => scalar_string(&context.cwd),
            _ => None,
        };
        SessionHeader {
            id: scalar_string(&data.session_id),
            workspace,
        }
    }
}

fn usage_record_event_select(
    record: &CopilotLine,
    session_id: &str,
    workspace: Option<String>,
) -> Option<UsageEvent> {
    let usage_value = match record.data.as_ref() {
        Some(CopilotDataValue::Object(data)) => data.usage.as_ref(),
        _ => None,
    }?;
    let usage = match usage_value {
        CopilotUsageValue::Object(usage) => usage,
        CopilotUsageValue::Other => return None,
    };
    let timestamp = scalar_string(&record.timestamp)
        .and_then(|t| date_parse_ms(t.trim()))
        .and_then(to_iso_string)?;
    // `inputTokens` is the server's prompt count and includes the cached prefix, like the
    // OTel `gen_ai.usage.input_tokens`; `input` is the uncached part.
    let cache_read = crate::types::optional_cell_value(usage.cache_read_tokens.as_ref())?;
    Some(UsageEvent {
        harness: "copilot".to_owned(),
        timestamp,
        session_id: session_id.to_owned(),
        message_id: format!("{session_id}:{}", scalar_string(&record.id)?),
        turn: false,
        subagent: false,
        model: scalar_string(&usage.model)?,
        tokens: TokenCounts {
            input: crate::types::required_cell_value(usage.input_tokens.as_ref())?
                .saturating_sub(cache_read),
            output: crate::types::required_cell_value(usage.output_tokens.as_ref())?,
            cache_read,
            cache_write: crate::types::optional_cell_value(usage.cache_write_tokens.as_ref())?,
            cache_write1h: None,
            reasoning: 0,
        },
        calls: None,
        // `usage.cost` is the premium-request multiplier, not a dollar amount.
        cost_usd: None,
        workspace,
        title: None,
    })
}

/// Resolve the copilot OTel root.
pub fn copilot_otel_root(config: Option<&str>, home: &Path) -> PathBuf {
    if let Some(override_val) = config
        && !override_val.is_empty()
    {
        return PathBuf::from(override_val);
    }
    home.join(".copilot").join("otel")
}

fn all_zeros(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b'0')
}

enum OtelAttributeValue {
    Scalar(ScalarValue),
    ObjectValue(Option<ScalarValue>),
    Other,
}

impl<'de> serde::Deserialize<'de> for OtelAttributeValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OtelAttributeVisitor)
    }
}

struct OtelAttributeVisitor;

impl<'de> serde::de::Visitor<'de> for OtelAttributeVisitor {
    type Value = OtelAttributeValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an OTel attribute")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Scalar(ScalarValue::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::I64(value),
        )))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::U64(value),
        )))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::F64(value),
        )))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Scalar(ScalarValue::String(
            value.to_owned(),
        )))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Scalar(ScalarValue::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(OtelAttributeValue::Other)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
        Ok(OtelAttributeValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut value = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if key.as_ref() == "value" {
                value = Some(map.next_value::<ScalarValue>()?);
            } else {
                map.next_value::<ValidatedIgnoredAny>()?;
            }
        }
        Ok(OtelAttributeValue::ObjectValue(value))
    }
}

struct OtelAttributes {
    values: HashMap<String, OtelAttributeValue>,
    has_usage: bool,
}

enum OtelAttributesValue {
    Object(OtelAttributes),
    Other,
}

const OTEL_ATTRIBUTE_KEYS: &[&str] = &[
    "event.name",
    "gen_ai.conversation.id",
    "gen_ai.operation.name",
    "gen_ai.request.model",
    "gen_ai.response.id",
    "gen_ai.response.model",
    "github.copilot.interaction_id",
    "copilot_chat.session_id",
];

impl<'de> serde::Deserialize<'de> for OtelAttributesValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OtelAttributesVisitor)
    }
}

struct OtelAttributesVisitor;

impl<'de> serde::de::Visitor<'de> for OtelAttributesVisitor {
    type Value = OtelAttributesValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("OTel attributes")
    }

    non_object_methods!(OtelAttributesValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut values = HashMap::new();
        let mut has_usage = false;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            let key = key.as_ref();
            if key.starts_with("gen_ai.usage.") || OTEL_ATTRIBUTE_KEYS.contains(&key) {
                has_usage |= key.starts_with("gen_ai.usage.");
                values.insert(key.to_owned(), map.next_value::<OtelAttributeValue>()?);
            } else {
                map.next_value::<ValidatedIgnoredAny>()?;
            }
        }
        Ok(OtelAttributesValue::Object(OtelAttributes {
            values,
            has_usage,
        }))
    }
}

fn otel_attr_number(attributes: &OtelAttributes, names: &[&str]) -> Option<f64> {
    for name in names {
        if let Some(value) = attributes.values.get(*name) {
            match value {
                OtelAttributeValue::Scalar(value) => {
                    if let Some(number) = scalar_f64(value) {
                        return Some(number);
                    }
                }
                OtelAttributeValue::ObjectValue(value) => {
                    if let Some(number) = value.as_ref().and_then(scalar_f64) {
                        return Some(number);
                    }
                }
                OtelAttributeValue::Other => {}
            }
        }
    }
    None
}

fn otel_attr_string(attributes: &OtelAttributes, names: &[&str]) -> Option<String> {
    for name in names {
        if let Some(value) = attributes.values.get(*name) {
            match value {
                OtelAttributeValue::Scalar(ScalarValue::String(value)) if !value.is_empty() => {
                    return Some(value.clone());
                }
                OtelAttributeValue::ObjectValue(Some(ScalarValue::String(value)))
                    if !value.is_empty() =>
                {
                    return Some(value.clone());
                }
                _ => {}
            }
        }
    }
    None
}

enum OtelTimeValue {
    Scalar(ScalarValue),
    HrTime(Option<ScalarValue>, Option<ScalarValue>),
    Other,
}

impl<'de> serde::Deserialize<'de> for OtelTimeValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OtelTimeVisitor)
    }
}

struct OtelTimeVisitor;

impl<'de> serde::de::Visitor<'de> for OtelTimeVisitor {
    type Value = OtelTimeValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an OTel timestamp")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Scalar(ScalarValue::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::I64(value),
        )))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::U64(value),
        )))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::F64(value),
        )))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Scalar(ScalarValue::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Scalar(ScalarValue::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(OtelTimeValue::Other)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let first = seq.next_element::<ScalarValue>()?;
        let second = seq.next_element::<ScalarValue>()?;
        let mut count = first.iter().count() + second.iter().count();
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {
            count += 1;
        }
        if count == 2 {
            Ok(OtelTimeValue::HrTime(first, second))
        } else {
            Ok(OtelTimeValue::Other)
        }
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while map
            .next_entry::<ValidatedIgnoredAny, ValidatedIgnoredAny>()?
            .is_some()
        {}
        Ok(OtelTimeValue::Other)
    }
}

fn scalar_i64(value: &ScalarValue) -> Option<i64> {
    match value {
        ScalarValue::Number(crate::types::NumberValue::I64(value)) => Some(*value),
        ScalarValue::Number(crate::types::NumberValue::U64(value)) => i64::try_from(*value).ok(),
        _ => None,
    }
}

fn otel_epoch_ms(value: &Option<OtelTimeValue>) -> Option<i64> {
    match value.as_ref()? {
        OtelTimeValue::Scalar(ScalarValue::String(value)) => date_parse_ms(value.trim()),
        OtelTimeValue::HrTime(Some(seconds), Some(nanos)) => scalar_i64(seconds)?
            .checked_mul(1000)?
            .checked_add(scalar_i64(nanos)? / 1_000_000),
        _ => None,
    }
}

#[derive(Default)]
struct OtelSpanContext {
    trace_id: Option<ScalarValue>,
    span_id: Option<ScalarValue>,
}

enum OtelSpanContextValue {
    Object(OtelSpanContext),
    Other,
}

impl<'de> serde::Deserialize<'de> for OtelSpanContextValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OtelSpanContextVisitor)
    }
}

struct OtelSpanContextVisitor;

impl<'de> serde::de::Visitor<'de> for OtelSpanContextVisitor {
    type Value = OtelSpanContextValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("OTel span context")
    }

    non_object_methods!(OtelSpanContextValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = OtelSpanContext::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "traceId" => out.trace_id = Some(map.next_value::<ScalarValue>()?),
                "spanId" => out.span_id = Some(map.next_value::<ScalarValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(OtelSpanContextValue::Object(out))
    }
}

#[derive(Default)]
struct OtelLine {
    kind: Option<ScalarValue>,
    name: Option<ScalarValue>,
    body: Option<ScalarValue>,
    trace_id: Option<ScalarValue>,
    span_id: Option<ScalarValue>,
    start_time: Option<OtelTimeValue>,
    timestamp: Option<OtelTimeValue>,
    time: Option<OtelTimeValue>,
    span_context: Option<OtelSpanContextValue>,
    attributes: Option<OtelAttributesValue>,
}

#[allow(clippy::large_enum_variant)]
enum OtelLineValue {
    Object(OtelLine),
    Other,
}

impl<'de> serde::Deserialize<'de> for OtelLineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OtelLineVisitor)
    }
}

struct OtelLineVisitor;

impl<'de> serde::de::Visitor<'de> for OtelLineVisitor {
    type Value = OtelLineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("copilot OTel line")
    }

    non_object_methods!(OtelLineValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = OtelLine::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => out.kind = Some(map.next_value::<ScalarValue>()?),
                "name" => out.name = Some(map.next_value::<ScalarValue>()?),
                "body" => out.body = Some(map.next_value::<ScalarValue>()?),
                "traceId" => out.trace_id = Some(map.next_value::<ScalarValue>()?),
                "spanId" => out.span_id = Some(map.next_value::<ScalarValue>()?),
                "startTime" => out.start_time = Some(map.next_value::<OtelTimeValue>()?),
                "timestamp" => out.timestamp = Some(map.next_value::<OtelTimeValue>()?),
                "time" => out.time = Some(map.next_value::<OtelTimeValue>()?),
                "spanContext" => out.span_context = Some(map.next_value::<OtelSpanContextValue>()?),
                "attributes" => out.attributes = Some(map.next_value::<OtelAttributesValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(OtelLineValue::Object(out))
    }
}

fn otel_identity(line: &OtelLine, trace: bool) -> Option<String> {
    let (direct, nested) = if trace {
        (
            scalar_string(&line.trace_id),
            match line.span_context.as_ref() {
                Some(OtelSpanContextValue::Object(context)) => scalar_string(&context.trace_id),
                _ => None,
            },
        )
    } else {
        (
            scalar_string(&line.span_id),
            match line.span_context.as_ref() {
                Some(OtelSpanContextValue::Object(context)) => scalar_string(&context.span_id),
                _ => None,
            },
        )
    };
    for value in [direct, nested] {
        if let Some(value) = value
            && !value.is_empty()
            && !all_zeros(&value)
        {
            return Some(value);
        }
    }
    None
}

fn otel_timestamp(line: &OtelLine, fallback: &str) -> String {
    [&line.start_time, &line.timestamp, &line.time]
        .into_iter()
        .find_map(otel_epoch_ms)
        .and_then(to_iso_string)
        .unwrap_or_else(|| fallback.to_owned())
}

/// A parsed OTel usage candidate before source-priority selection. `model` is
/// `None` for aggregate spans (`invoke_agent`) that carry usage but no model;
/// they are only reported when no chat span claims their trace. `names_session`
/// is false when the event's session id is a fallback (interaction, response or
/// trace id) rather than a session attribute.
struct Candidate {
    event: UsageEvent,
    model: Option<String>,
    names_session: bool,
    location: String,
    source: i32,
    trace_id: String,
    response_id: Option<String>,
    inclusive_input: f64,
}

#[derive(Serialize, Deserialize)]
struct CachedCandidate {
    event: CachedUsageEvent,
    model: Option<String>,
    names_session: bool,
    location: String,
    source: i32,
    trace_id: String,
    response_id: Option<String>,
    inclusive_input: f64,
}

fn cached_candidate(candidate: &Candidate) -> CachedCandidate {
    CachedCandidate {
        event: cached_event(&candidate.event),
        model: candidate.model.clone(),
        names_session: candidate.names_session,
        location: candidate.location.clone(),
        source: candidate.source,
        trace_id: candidate.trace_id.clone(),
        response_id: candidate.response_id.clone(),
        inclusive_input: candidate.inclusive_input,
    }
}

fn uncached_candidate(candidate: CachedCandidate) -> Candidate {
    Candidate {
        event: uncached_event(candidate.event),
        model: candidate.model,
        names_session: candidate.names_session,
        location: candidate.location,
        source: candidate.source,
        trace_id: candidate.trace_id,
        response_id: candidate.response_id,
        inclusive_input: candidate.inclusive_input,
    }
}

fn malformed(location: &str, skipped: &mut Vec<String>, warnings: &mut Vec<ReaderWarning>) {
    skipped.push(location.to_owned());
    warnings.push(ReaderWarning {
        message: format!("skipping malformed copilot OTel usage record {location}\n"),
    });
}

struct OtelFileScan {
    candidates: Vec<Candidate>,
    line_skipped: Vec<String>,
    line_warnings: Vec<ReaderWarning>,
    candidate_skipped: Vec<String>,
    candidate_warnings: Vec<ReaderWarning>,
}

#[derive(Serialize, Deserialize)]
struct CachedOtelFileScan {
    candidates: Vec<CachedCandidate>,
    line_skipped: Vec<String>,
    line_warnings: Vec<String>,
    candidate_skipped: Vec<String>,
    candidate_warnings: Vec<String>,
}

fn cached_otel_scan(scan: &OtelFileScan) -> CachedOtelFileScan {
    CachedOtelFileScan {
        candidates: scan.candidates.iter().map(cached_candidate).collect(),
        line_skipped: scan.line_skipped.clone(),
        line_warnings: scan
            .line_warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
        candidate_skipped: scan.candidate_skipped.clone(),
        candidate_warnings: scan
            .candidate_warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
    }
}

fn uncached_otel_scan(scan: CachedOtelFileScan) -> OtelFileScan {
    OtelFileScan {
        candidates: scan
            .candidates
            .into_iter()
            .map(uncached_candidate)
            .collect(),
        line_skipped: scan.line_skipped,
        line_warnings: scan
            .line_warnings
            .into_iter()
            .map(|message| ReaderWarning { message })
            .collect(),
        candidate_skipped: scan.candidate_skipped,
        candidate_warnings: scan
            .candidate_warnings
            .into_iter()
            .map(|message| ReaderWarning { message })
            .collect(),
    }
}

fn unreadable_otel_scan(file: &str) -> OtelFileScan {
    OtelFileScan {
        candidates: Vec::new(),
        line_skipped: vec![file.to_owned()],
        line_warnings: vec![ReaderWarning {
            message: format!("skipping unreadable file {file}\n"),
        }],
        candidate_skipped: Vec::new(),
        candidate_warnings: Vec::new(),
    }
}

fn process_otel_batch(
    file: &str,
    fallback: &str,
    parallel_lines: bool,
    batch: &[(usize, String)],
    scan: &mut OtelFileScan,
) {
    let parse_line = |(index, line): &(usize, String)| {
        (*index, serde_json::from_str::<OtelLineValue>(line).ok())
    };
    let parsed: Vec<(usize, Option<OtelLineValue>)> = if parallel_lines {
        map_chunks(batch, |chunk| {
            chunk.iter().map(parse_line).collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect()
    } else {
        batch.iter().map(parse_line).collect()
    };
    for (index, value) in &parsed {
        if value.is_none() {
            let loc = format!("{file}:{}", index + 1);
            scan.line_warnings.push(ReaderWarning {
                message: format!("skipping malformed line {loc}\n"),
            });
            scan.line_skipped.push(loc);
        }
    }
    for (index, value) in parsed.into_iter() {
        let Some(value) = value else {
            continue;
        };
        if let Some(candidate) = parse_candidate_select(
            index,
            &value,
            file,
            fallback,
            &mut scan.candidate_skipped,
            &mut scan.candidate_warnings,
        ) {
            scan.candidates.push(candidate);
        }
    }
}

fn scan_otel_file_uncached(file: &str, parallel_lines: bool) -> OtelFileScan {
    const BATCH_BYTES: usize = 1024 * 1024;
    const BATCH_LINES: usize = 2048;

    let mut scan = OtelFileScan {
        candidates: Vec::new(),
        line_skipped: Vec::new(),
        line_warnings: Vec::new(),
        candidate_skipped: Vec::new(),
        candidate_warnings: Vec::new(),
    };
    let handle = match std::fs::File::open(file) {
        Ok(handle) => handle,
        Err(_) => return unreadable_otel_scan(file),
    };
    let fallback = file_mtime_iso(file);
    let mut lines = ByteLines::new(handle);
    let mut batch: Vec<(usize, String)> = Vec::new();
    let mut batch_bytes = 0_usize;
    let mut index = 0_usize;
    loop {
        let raw = match lines.next_line() {
            Ok(Some(raw)) => raw,
            Ok(None) => break,
            Err(_) => return unreadable_otel_scan(file),
        };
        let line = match std::str::from_utf8(raw) {
            Ok(line) => line.trim(),
            Err(_) => return unreadable_otel_scan(file),
        };
        if !line.is_empty() {
            if parallel_lines {
                batch_bytes += line.len() + 1;
                batch.push((index, line.to_owned()));
            } else {
                match serde_json::from_str::<OtelLineValue>(line) {
                    Ok(value) => {
                        if let Some(candidate) = parse_candidate_select(
                            index,
                            &value,
                            file,
                            &fallback,
                            &mut scan.candidate_skipped,
                            &mut scan.candidate_warnings,
                        ) {
                            scan.candidates.push(candidate);
                        }
                    }
                    Err(_) => {
                        let loc = format!("{file}:{}", index + 1);
                        scan.line_warnings.push(ReaderWarning {
                            message: format!("skipping malformed line {loc}\n"),
                        });
                        scan.line_skipped.push(loc);
                    }
                }
            }
        }
        index += 1;
        if batch_bytes >= BATCH_BYTES || batch.len() >= BATCH_LINES {
            process_otel_batch(file, &fallback, parallel_lines, &batch, &mut scan);
            batch.clear();
            batch_bytes = 0;
        }
    }
    if !batch.is_empty() {
        process_otel_batch(file, &fallback, parallel_lines, &batch, &mut scan);
    }
    scan
}

fn scan_otel_file(file: &str, parallel_lines: bool, cache_dir: Option<&Path>) -> OtelFileScan {
    super::cache::read_custom_file_with_cache(
        file,
        "copilot-otel",
        cache_dir,
        || scan_otel_file_uncached(file, parallel_lines),
        |scan| bincode::serialize(&cached_otel_scan(scan)).ok(),
        |bytes| {
            bincode::deserialize::<CachedOtelFileScan>(bytes)
                .ok()
                .map(uncached_otel_scan)
        },
    )
}

/// Read all copilot usage events from the given root.
pub fn read_copilot_otel(root: &Path) -> ReaderResult {
    read_otel(root, None, None)
}

/// Read the OTel usage events under `root`. `owned` is the set of sessions the
/// session state records when it records any: their events are already
/// counted, and an event naming no session is dropped with a diagnostic.
fn read_otel(root: &Path, owned: Option<&HashSet<&str>>, cache_dir: Option<&Path>) -> ReaderResult {
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();

    let root_str = root.to_string_lossy().into_owned();
    if !root.exists() {
        return ReaderResult::default();
    }
    let files: Vec<String> = if dir_exists(root) && !root_str.ends_with(".jsonl") {
        list_files(root, |name| name.ends_with(".jsonl"))
    } else {
        vec![root_str]
    };

    let parallel_lines = files.len() == 1;
    let scans: Vec<OtelFileScan> = map_chunks(&files, |chunk| {
        chunk
            .iter()
            .map(|file| scan_otel_file(file, parallel_lines, cache_dir))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    let mut values = Vec::new();
    let mut inner_skipped: Vec<String> = Vec::new();
    let mut inner_warnings: Vec<ReaderWarning> = Vec::new();
    for scan in scans {
        values.extend(scan.candidates);
        skipped.extend(scan.line_skipped);
        warnings.extend(scan.line_warnings);
        inner_skipped.extend(scan.candidate_skipped);
        inner_warnings.extend(scan.candidate_warnings);
    }
    skipped.extend(inner_skipped);
    warnings.extend(inner_warnings);

    // Source-priority selection + same-source max merge. Only a candidate that
    // names its model can stand in for the others in its trace.
    let mut lowest_by_trace: HashMap<&str, i32> = HashMap::new();
    let mut lowest_by_response: HashMap<&str, i32> = HashMap::new();
    for candidate in values.iter().filter(|c| c.model.is_some()) {
        let lower = |slot: &mut i32| *slot = (*slot).min(candidate.source);
        lower(
            lowest_by_trace
                .entry(&candidate.trace_id)
                .or_insert(i32::MAX),
        );
        if let Some(id) = &candidate.response_id {
            lower(lowest_by_response.entry(id).or_insert(i32::MAX));
        }
    }
    let outranked = |lowest: &HashMap<&str, i32>, key: &str, source: i32| {
        lowest.get(key).is_some_and(|&lowest| lowest < source)
    };
    let suppressed: Vec<bool> = values
        .iter()
        .map(|c| {
            outranked(&lowest_by_trace, &c.trace_id, c.source)
                || c.response_id
                    .as_deref()
                    .is_some_and(|id| outranked(&lowest_by_response, id, c.source))
        })
        .collect();
    let mut selected: Vec<Candidate> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    for (candidate, suppressed) in values.into_iter().zip(suppressed) {
        if suppressed {
            continue;
        }
        let msg_id = candidate.event.message_id.clone();
        match index_by_id.get(&msg_id).copied() {
            None => {
                index_by_id.insert(msg_id, selected.len());
                selected.push(candidate);
            }
            Some(idx) => {
                if candidate.source < selected[idx].source {
                    selected[idx] = candidate;
                } else if candidate.source == selected[idx].source {
                    let prior = &mut selected[idx];
                    prior.model = prior.model.take().or(candidate.model);
                    prior.inclusive_input = prior.inclusive_input.max(candidate.inclusive_input);
                    prior.event.tokens.output =
                        prior.event.tokens.output.max(candidate.event.tokens.output);
                    prior.event.tokens.cache_read = prior
                        .event
                        .tokens
                        .cache_read
                        .max(candidate.event.tokens.cache_read);
                    prior.event.tokens.cache_write = prior
                        .event
                        .tokens
                        .cache_write
                        .max(candidate.event.tokens.cache_write);
                    prior.event.tokens.reasoning = prior
                        .event
                        .tokens
                        .reasoning
                        .max(candidate.event.tokens.reasoning);
                    prior.event.tokens.input = (prior.inclusive_input
                        - prior.event.tokens.cache_read as f64)
                        .max(0.0) as u64;
                }
            }
        }
    }

    let mut events: Vec<UsageEvent> = Vec::new();
    for candidate in selected {
        let Some(model) = candidate.model else {
            malformed(&candidate.location, &mut skipped, &mut warnings);
            continue;
        };
        match owned {
            Some(owned) if owned.contains(candidate.event.session_id.as_str()) => {}
            Some(_) if !candidate.names_session => {
                skipped.push(candidate.location.clone());
                warnings.push(ReaderWarning {
                    message: format!(
                        "skipping copilot OTel usage record {} that names no session while session state records usage\n",
                        candidate.location
                    ),
                });
            }
            _ => events.push(UsageEvent {
                model,
                ..candidate.event
            }),
        }
    }
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

/// Parse one selective OTel line into a usage candidate.
fn parse_candidate_select(
    index: usize,
    value: &OtelLineValue,
    file: &str,
    fallback_timestamp: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Option<Candidate> {
    let location = format!("{file}:{}", index + 1);
    let OtelLineValue::Object(value) = value else {
        return None;
    };
    let attributes = match value.attributes.as_ref() {
        Some(OtelAttributesValue::Object(attributes)) => attributes,
        _ => return None,
    };
    if !attributes.has_usage {
        return None;
    }
    let input = otel_attr_number(attributes, &["gen_ai.usage.input_tokens"]);
    let output = otel_attr_number(attributes, &["gen_ai.usage.output_tokens"]);
    let trace_id = otel_identity(value, true);
    let span_id = otel_identity(value, false);
    let (input, output, trace_id, span_id) = match (input, output, trace_id, span_id) {
        (Some(i), Some(o), Some(t), Some(s)) => (i, o, t, s),
        _ => {
            malformed(&location, skipped, warnings);
            return None;
        }
    };
    let model = otel_attr_string(
        attributes,
        &["gen_ai.response.model", "gen_ai.request.model"],
    );
    let name = scalar_string(&value.name).unwrap_or_default();
    let event_name = otel_attr_string(attributes, &["event.name"]);
    let body = scalar_string(&value.body).unwrap_or_default();
    let span = scalar_string(&value.kind).as_deref() == Some("span") || !name.is_empty();
    let op_name = otel_attr_string(attributes, &["gen_ai.operation.name"]);
    let source = if span && (op_name.as_deref() == Some("chat") || name.starts_with("chat ")) {
        0
    } else if !span
        && (event_name.as_deref() == Some("gen_ai.client.inference.operation.details")
            || body.starts_with("GenAI inference:"))
    {
        1
    } else if !span
        && (event_name.as_deref() == Some("copilot_chat.agent.turn")
            || body.starts_with("copilot_chat.agent.turn"))
    {
        2
    } else if span
        && (op_name.as_deref() == Some("invoke_agent") || name.starts_with("invoke_agent "))
    {
        3
    } else {
        -1
    };
    if source < 0 {
        return None;
    }

    let cache_read = otel_attr_number(
        attributes,
        &[
            "gen_ai.usage.cache_read.input_tokens",
            "gen_ai.usage.cache_read_input_tokens",
        ],
    )
    .unwrap_or(0.0);
    let cache_write = otel_attr_number(
        attributes,
        &[
            "gen_ai.usage.cache_write.input_tokens",
            "gen_ai.usage.cache_creation.input_tokens",
            "gen_ai.usage.cache_write_input_tokens",
            "gen_ai.usage.cache_creation_input_tokens",
        ],
    )
    .unwrap_or(0.0);
    let reasoning = otel_attr_number(
        attributes,
        &[
            "gen_ai.usage.reasoning.output_tokens",
            "gen_ai.usage.reasoning_tokens",
        ],
    )
    .unwrap_or(0.0);

    let session = otel_attr_string(
        attributes,
        &["gen_ai.conversation.id", "copilot_chat.session_id"],
    );
    let names_session = session.is_some();
    let session_id = session
        .or_else(|| {
            otel_attr_string(
                attributes,
                &["github.copilot.interaction_id", "gen_ai.response.id"],
            )
        })
        .unwrap_or_else(|| trace_id.clone());

    let event = UsageEvent {
        harness: "copilot".to_owned(),
        timestamp: otel_timestamp(value, fallback_timestamp),
        session_id,
        message_id: format!("{trace_id}:{span_id}"),
        turn: false,
        subagent: false,
        model: String::new(),
        tokens: TokenCounts {
            input: (input - cache_read).max(0.0) as u64,
            output: output.max(0.0) as u64,
            cache_read: cache_read.max(0.0) as u64,
            cache_write: cache_write.max(0.0) as u64,
            cache_write1h: None,
            reasoning: reasoning.max(0.0) as u64,
        },
        calls: None,
        cost_usd: None,
        workspace: None,
        title: None,
    };
    Some(Candidate {
        event,
        model,
        names_session,
        location,
        source,
        trace_id,
        response_id: otel_attr_string(attributes, &["gen_ai.response.id"]),
        inclusive_input: input.max(0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::shared::scratch_dir;
    use std::fs;

    const SESSION_START: &str = r#"{"type":"session.start","data":{"sessionId":"sess-1","startTime":"2026-10-18T18:28:26.796Z","context":{"cwd":"/work/proj"}},"id":"rec-1","timestamp":"2026-10-18T18:28:26.796Z"}"#;
    const USAGE_RECORD: &str = r#"{"type":"session.usage_record","data":{"usage":{"model":"qwen","inputTokens":11468,"outputTokens":19,"cacheReadTokens":5,"cacheWriteTokens":0,"cost":0.0}},"id":"rec-2","timestamp":"2026-10-18T18:30:27.454Z","parentId":"rec-1"}"#;
    const OTEL_SPAN: &str = r#"{"type":"span","name":"chat qwen","traceId":"t1","spanId":"s1","startTime":"2026-10-18T18:30:00.000Z","attributes":{"gen_ai.operation.name":"chat","gen_ai.conversation.id":"sess-1","gen_ai.request.model":"qwen","gen_ai.usage.input_tokens":11473,"gen_ai.usage.output_tokens":19}}"#;

    fn write(home: &Path, rel: &str, body: &str) {
        let path = home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn read(home: &Path) -> ReaderResult {
        CopilotReader.read(&ReaderContext::new(home))
    }

    #[test]
    fn session_state_usage_record_emits_one_event() {
        let home = scratch_dir("copilot-session-state");
        write(
            &home,
            ".copilot/session-state/sess-1/events.jsonl",
            &format!("{SESSION_START}\n{USAGE_RECORD}\n"),
        );
        let result = read(&home);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert_eq!(result.events.len(), 1);
        let event = &result.events[0];
        assert_eq!(event.session_id, "sess-1");
        assert_eq!(event.message_id, "sess-1:rec-2");
        assert_eq!(event.timestamp, "2026-10-18T18:30:27.454Z");
        assert_eq!(event.model, "qwen");
        // `inputTokens` is the server's cache-inclusive prompt count; `input` excludes the cached part.
        assert_eq!(event.tokens.input, 11463);
        assert_eq!(event.tokens.output, 19);
        assert_eq!(event.tokens.cache_read, 5);
        assert_eq!(event.workspace.as_deref(), Some("/work/proj"));
        assert_eq!(event.cost_usd, None);
    }

    #[test]
    fn session_state_owns_sessions_it_records_and_otel_fills_the_rest() {
        let home = scratch_dir("copilot-two-sources");
        write(
            &home,
            ".copilot/session-state/sess-1/events.jsonl",
            &format!("{SESSION_START}\n{USAGE_RECORD}\n"),
        );
        let other = OTEL_SPAN
            .replace("sess-1", "sess-2")
            .replace("\"t1\"", "\"t2\"");
        write(
            &home,
            ".copilot/otel/a.jsonl",
            &format!("{OTEL_SPAN}\n{other}\n"),
        );
        let events = read(&home).events;
        let ids: Vec<(&str, &str)> = events
            .iter()
            .map(|e| (e.session_id.as_str(), e.message_id.as_str()))
            .collect();
        assert_eq!(ids, vec![("sess-1", "sess-1:rec-2"), ("sess-2", "t2:s1")]);
    }

    #[test]
    fn otel_span_naming_no_session_is_dropped_while_session_state_records_usage() {
        let span = OTEL_SPAN.replace(r#""gen_ai.conversation.id":"sess-1","#, "");
        let home = scratch_dir("copilot-otel-no-session-alone");
        write(&home, ".copilot/otel/a.jsonl", &format!("{span}\n"));
        let alone = read(&home);
        assert_eq!(alone.events.len(), 1);
        assert_eq!(alone.events[0].session_id, "t1");

        let home = scratch_dir("copilot-otel-no-session-beside-state");
        write(
            &home,
            ".copilot/session-state/sess-1/events.jsonl",
            &format!("{SESSION_START}\n{USAGE_RECORD}\n"),
        );
        write(&home, ".copilot/otel/a.jsonl", &format!("{span}\n"));
        let otel_file = home.join(".copilot").join("otel").join("a.jsonl");
        let result = read(&home);
        assert_eq!(result.events.len(), 1, "{:?}", result.events);
        assert_eq!(result.events[0].message_id, "sess-1:rec-2");
        assert_eq!(
            result.skipped,
            vec![format!("{}:1", otel_file.to_string_lossy())]
        );
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
    }

    #[test]
    fn otel_hrtime_start_time_is_the_event_timestamp() {
        let home = scratch_dir("copilot-otel-hrtime");
        write(
            &home,
            ".copilot/otel",
            r#"{"type":"span","name":"chat qwen","traceId":"t1","spanId":"s1","startTime":[1792350001,747000000],"endTime":[1792350126,755000000],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"qwen","gen_ai.conversation.id":"sess-1","gen_ai.usage.input_tokens":11465,"gen_ai.usage.output_tokens":10,"gen_ai.usage.cache_read.input_tokens":5,"gen_ai.response.model":"qwen"}}
"#,
        );
        let result = read(&home);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].timestamp, "2026-10-18T19:00:01.747Z");
    }

    const INVOKE_AGENT_SPAN: &str = r#"{"type":"span","name":"invoke_agent","traceId":"t1","spanId":"s2","startTime":[1792350001,702000000],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.conversation.id":"sess-1","gen_ai.usage.input_tokens":11465,"gen_ai.usage.output_tokens":10}}"#;

    #[test]
    fn invoke_agent_span_defers_to_its_chat_span_without_a_diagnostic() {
        let home = scratch_dir("copilot-otel-invoke-agent");
        write(
            &home,
            ".copilot/otel",
            &format!("{OTEL_SPAN}\n{INVOKE_AGENT_SPAN}\n"),
        );
        let result = read(&home);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(result.skipped.is_empty(), "{:?}", result.skipped);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].message_id, "t1:s1");
        assert_eq!(result.events[0].model, "qwen");
    }

    #[test]
    fn model_less_chat_span_does_not_hide_the_log_record_that_names_the_model() {
        let home = scratch_dir("copilot-otel-model-less-chat");
        let chat = OTEL_SPAN.replace(r#""gen_ai.request.model":"qwen","#, "");
        let log = r#"{"traceId":"t1","spanId":"s9","timestamp":"2026-10-18T18:30:01.000Z","body":"GenAI inference: chat","attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.conversation.id":"sess-1","gen_ai.response.model":"qwen","gen_ai.usage.input_tokens":11473,"gen_ai.usage.output_tokens":19}}"#;
        write(&home, ".copilot/otel", &format!("{chat}\n{log}\n"));
        let result = read(&home);
        assert_eq!(result.events.len(), 1, "{:?}", result.events);
        assert_eq!(result.events[0].message_id, "t1:s9");
        assert_eq!(result.events[0].model, "qwen");
        assert_eq!(result.skipped.len(), 1, "{:?}", result.skipped);
    }

    #[test]
    fn same_span_exported_twice_takes_the_model_from_either_copy() {
        let home = scratch_dir("copilot-otel-model-merge");
        let first = OTEL_SPAN.replace(r#""gen_ai.request.model":"qwen","#, "");
        write(&home, ".copilot/otel", &format!("{first}\n{OTEL_SPAN}\n"));
        let result = read(&home);
        assert!(result.skipped.is_empty(), "{:?}", result.skipped);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].model, "qwen");
    }

    #[test]
    fn usage_span_without_a_model_or_chat_span_is_a_diagnostic() {
        let home = scratch_dir("copilot-otel-lone-invoke-agent");
        write(&home, ".copilot/otel", &format!("{INVOKE_AGENT_SPAN}\n"));
        let result = read(&home);
        assert!(result.events.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert!(
            result.skipped[0].ends_with("otel:1"),
            "{:?}",
            result.skipped
        );
    }

    #[test]
    fn malformed_usage_records_are_a_diagnostic() {
        let cases = [
            ("no counts", r#""model":"qwen""#),
            (
                "negative input",
                r#""model":"qwen","inputTokens":-1,"outputTokens":19"#,
            ),
            (
                "negative cache read",
                r#""model":"qwen","inputTokens":1,"outputTokens":19,"cacheReadTokens":-5"#,
            ),
            (
                "string cache write",
                r#""model":"qwen","inputTokens":1,"outputTokens":19,"cacheWriteTokens":"0""#,
            ),
        ];
        for (case, usage) in cases {
            let home = scratch_dir("copilot-session-bad");
            write(
                &home,
                ".copilot/session-state/sess-1/events.jsonl",
                &format!(
                    r#"{{"type":"session.usage_record","data":{{"usage":{{{usage}}}}},"id":"rec-9","timestamp":"2026-10-18T18:30:27.454Z"}}"#
                ),
            );
            let result = read(&home);
            assert!(result.events.is_empty(), "{case}");
            assert_eq!(result.skipped.len(), 1, "{case}");
            assert!(result.skipped[0].ends_with("events.jsonl:1"), "{case}");
        }
    }
}
