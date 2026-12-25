use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use serde_json::Value;

use super::gemini_core::{GEMINI_TOKEN_FIELDS, parse_gemini_tokens};
use super::reader::{Reader, ReaderContext};
use super::shared::{
    ByteLines, MAX_READER_FILE_BYTES, ReaderResult, ReaderWarning, dir_exists, file_mtime_iso,
    list_files, non_object_methods, read_files_chunked_cached, read_text_file,
};
use crate::types::{ScalarValue, UsageEvent, ValidatedIgnoredAny, scalar_json, scalar_string};

/// The gemini reader wired into the harness registry.
pub struct GeminiReader;

impl Reader for GeminiReader {
    fn harness_id(&self) -> &'static str {
        "gemini"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let root = gemini_root(ctx.env("GEMINI_DATA_DIR"), ctx.home());
        read_gemini_cached(&root, ctx.usage_cache_dir())
    }

    fn read_with_cache_roots(&self, ctx: &ReaderContext, roots: &[PathBuf]) -> ReaderResult {
        let files: Vec<String> = roots
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        read_gemini_files_cached(&files, ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        gemini_transcript_files(&gemini_root(ctx.env("GEMINI_DATA_DIR"), ctx.home()))
    }
}

/// Resolve the gemini data root.
pub fn gemini_root(config_dir: Option<&str>, home: &Path) -> PathBuf {
    if let Some(override_val) = config_dir
        && !override_val.is_empty()
    {
        return PathBuf::from(override_val);
    }
    home.join(".gemini")
}

#[derive(Default)]
struct GeminiTokens {
    input: Option<ScalarValue>,
    output: Option<ScalarValue>,
    cached: Option<ScalarValue>,
    thoughts: Option<ScalarValue>,
    tool: Option<ScalarValue>,
    total: Option<ScalarValue>,
}

enum GeminiTokensValue {
    Object(GeminiTokens),
    Other,
}

impl<'de> serde::Deserialize<'de> for GeminiTokensValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(GeminiTokensVisitor)
    }
}

struct GeminiTokensVisitor;

impl<'de> serde::de::Visitor<'de> for GeminiTokensVisitor {
    type Value = GeminiTokensValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("gemini tokens")
    }

    non_object_methods!(GeminiTokensValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = GeminiTokens::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "input" => out.input = Some(map.next_value::<ScalarValue>()?),
                "output" => out.output = Some(map.next_value::<ScalarValue>()?),
                "cached" => out.cached = Some(map.next_value::<ScalarValue>()?),
                "thoughts" => out.thoughts = Some(map.next_value::<ScalarValue>()?),
                "tool" => out.tool = Some(map.next_value::<ScalarValue>()?),
                "total" => out.total = Some(map.next_value::<ScalarValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(GeminiTokensValue::Object(out))
    }
}

impl GeminiTokens {
    fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        for (key, value) in [
            ("input", &self.input),
            ("output", &self.output),
            ("cached", &self.cached),
            ("thoughts", &self.thoughts),
            ("tool", &self.tool),
            ("total", &self.total),
        ] {
            if let Some(value) = value {
                out.insert(key.to_owned(), scalar_json(value));
            }
        }
        Value::Object(out)
    }
}

struct GeminiRecord {
    kind: Option<ScalarValue>,
    id: Option<ScalarValue>,
    timestamp: Option<ScalarValue>,
    model: Option<ScalarValue>,
    tokens: Option<GeminiTokensValue>,
}

#[allow(clippy::large_enum_variant)]
enum GeminiRecordValue {
    Object(GeminiRecord),
    Other,
}

impl<'de> serde::Deserialize<'de> for GeminiRecordValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(GeminiRecordVisitor)
    }
}

struct GeminiRecordVisitor;

impl<'de> serde::de::Visitor<'de> for GeminiRecordVisitor {
    type Value = GeminiRecordValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("gemini record")
    }

    non_object_methods!(GeminiRecordValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = GeminiRecord {
            kind: None,
            id: None,
            timestamp: None,
            model: None,
            tokens: None,
        };
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => out.kind = Some(map.next_value::<ScalarValue>()?),
                "id" => out.id = Some(map.next_value::<ScalarValue>()?),
                "timestamp" => out.timestamp = Some(map.next_value::<ScalarValue>()?),
                "model" => out.model = Some(map.next_value::<ScalarValue>()?),
                "tokens" => out.tokens = Some(map.next_value::<GeminiTokensValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(GeminiRecordValue::Object(out))
    }
}

enum GeminiMessagesValue {
    Array(Vec<GeminiRecordValue>),
    Other,
}

impl<'de> serde::Deserialize<'de> for GeminiMessagesValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(GeminiMessagesVisitor)
    }
}

struct GeminiMessagesVisitor;

impl<'de> serde::de::Visitor<'de> for GeminiMessagesVisitor {
    type Value = GeminiMessagesValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("gemini messages")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while map
            .next_entry::<ValidatedIgnoredAny, ValidatedIgnoredAny>()?
            .is_some()
        {}
        Ok(GeminiMessagesValue::Other)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut out = Vec::new();
        while let Some(value) = seq.next_element::<GeminiRecordValue>()? {
            out.push(value);
        }
        Ok(GeminiMessagesValue::Array(out))
    }
}

enum GeminiDocument {
    Array(Vec<GeminiRecordValue>),
    Object {
        messages: Option<GeminiMessagesValue>,
        model: Option<ScalarValue>,
        session_id: Option<ScalarValue>,
    },
    Other,
}

impl<'de> serde::Deserialize<'de> for GeminiDocument {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(GeminiDocumentVisitor)
    }
}

struct GeminiDocumentVisitor;

impl<'de> serde::de::Visitor<'de> for GeminiDocumentVisitor {
    type Value = GeminiDocument;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("gemini chat document")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(GeminiDocument::Other)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut out = Vec::new();
        while let Some(value) = seq.next_element::<GeminiRecordValue>()? {
            out.push(value);
        }
        Ok(GeminiDocument::Array(out))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut messages = None;
        let mut model = None;
        let mut session_id = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "messages" => messages = Some(map.next_value::<GeminiMessagesValue>()?),
                "model" => model = Some(map.next_value::<ScalarValue>()?),
                "sessionId" => session_id = Some(map.next_value::<ScalarValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(GeminiDocument::Object {
            messages,
            model,
            session_id,
        })
    }
}

struct FileContext {
    file: String,
    session_id: String,
    fallback_model: Option<String>,
    fallback_timestamp: String,
}

struct ToEvent {
    event: Option<UsageEvent>,
    malformed: bool,
}

fn to_event(raw: &GeminiRecordValue, index: usize, ctx: &FileContext, turn: bool) -> ToEvent {
    let raw = match raw {
        GeminiRecordValue::Object(raw) => raw,
        GeminiRecordValue::Other => {
            return ToEvent {
                event: None,
                malformed: true,
            };
        }
    };
    let tokens = match raw.tokens.as_ref() {
        Some(GeminiTokensValue::Object(tokens)) => tokens,
        _ => {
            let malformed =
                scalar_string(&raw.kind).as_deref() == Some("gemini") || raw.tokens.is_some();
            return ToEvent {
                event: None,
                malformed,
            };
        }
    };
    let model = scalar_string(&raw.model).or_else(|| ctx.fallback_model.clone());
    let parsed_tokens = parse_gemini_tokens(&tokens.to_json(), &GEMINI_TOKEN_FIELDS);
    let (model, parsed_tokens) = match (model, parsed_tokens) {
        (Some(m), Some(t)) => (m, t),
        _ => {
            return ToEvent {
                event: None,
                malformed: true,
            };
        }
    };
    ToEvent {
        event: Some(UsageEvent {
            harness: "gemini".to_owned(),
            timestamp: scalar_string(&raw.timestamp)
                .unwrap_or_else(|| ctx.fallback_timestamp.clone()),
            session_id: ctx.session_id.clone(),
            message_id: scalar_string(&raw.id).unwrap_or_else(|| format!("{}:{index}", ctx.file)),
            turn,
            subagent: false,
            model,
            tokens: parsed_tokens,
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        }),
        malformed: false,
    }
}

struct Collector<'a> {
    ctx: &'a FileContext,
    events: Vec<UsageEvent>,
    skipped: Vec<String>,
    warnings: Vec<ReaderWarning>,
    prev_was_user: bool,
}

impl<'a> Collector<'a> {
    fn new(ctx: &'a FileContext) -> Self {
        Self {
            ctx,
            events: Vec::new(),
            skipped: Vec::new(),
            warnings: Vec::new(),
            prev_was_user: false,
        }
    }

    fn push(&mut self, index: usize, value: &GeminiRecordValue) {
        if matches!(value, GeminiRecordValue::Object(raw) if scalar_string(&raw.kind).as_deref() == Some("user"))
        {
            self.prev_was_user = true;
            return;
        }
        let result = to_event(value, index, self.ctx, self.prev_was_user);
        if result.malformed {
            let location = format!("{}:{}", self.ctx.file, index + 1);
            self.warnings.push(ReaderWarning {
                message: format!("skipping malformed gemini record {location}\n"),
            });
            self.skipped.push(location);
        } else if let Some(event) = result.event {
            self.events.push(event);
            self.prev_was_user = false;
        }
    }
}

fn unreadable_jsonl_result(file: &str) -> ReaderResult {
    ReaderResult {
        events: Vec::new(),
        skipped: vec![file.to_owned()],
        warnings: vec![ReaderWarning {
            message: format!("skipping unreadable file {file}\n"),
        }],
    }
}

fn read_jsonl_file(file: &str) -> ReaderResult {
    let mut out = ReaderResult::default();
    let handle = match std::fs::File::open(file) {
        Ok(handle) => handle,
        Err(_) => return unreadable_jsonl_result(file),
    };
    let ctx = FileContext {
        file: file.to_owned(),
        session_id: file.to_owned(),
        fallback_model: None,
        fallback_timestamp: file_mtime_iso(file),
    };
    let mut line_skipped = Vec::new();
    let mut line_warnings = Vec::new();
    let mut collector = Collector::new(&ctx);
    let mut lines = ByteLines::new(handle);
    let mut index = 0_usize;
    loop {
        let raw = match lines.next_line() {
            Ok(Some(raw)) => raw,
            Ok(None) => break,
            Err(_) => return unreadable_jsonl_result(file),
        };
        let line = match std::str::from_utf8(raw) {
            Ok(line) => line.trim(),
            Err(_) => return unreadable_jsonl_result(file),
        };
        if line.is_empty() {
            index += 1;
            continue;
        }
        match serde_json::from_str::<GeminiRecordValue>(line) {
            Ok(value) => collector.push(index, &value),
            Err(_) => {
                let loc = format!("{file}:{}", index + 1);
                line_warnings.push(ReaderWarning {
                    message: format!("skipping malformed line {loc}\n"),
                });
                line_skipped.push(loc);
            }
        }
        index += 1;
    }
    out.events = collector.events;
    out.skipped.extend(line_skipped);
    out.skipped.extend(collector.skipped);
    out.warnings.extend(line_warnings);
    out.warnings.extend(collector.warnings);
    out
}

fn read_json_file(file: &str) -> ReaderResult {
    let mut out = ReaderResult::default();
    let parsed = read_text_file(file, MAX_READER_FILE_BYTES)
        .and_then(|content| serde_json::from_str::<GeminiDocument>(&content).ok());
    let parsed = match parsed {
        Some(parsed) => parsed,
        None => {
            out.warnings.push(ReaderWarning {
                message: format!("skipping unreadable gemini chat {file}\n"),
            });
            out.skipped.push(file.to_owned());
            return out;
        }
    };
    let (messages, model, session_id) = match parsed {
        GeminiDocument::Array(messages) => (messages, None, None),
        GeminiDocument::Object {
            messages,
            model,
            session_id,
        } => {
            let messages = match messages {
                Some(GeminiMessagesValue::Array(messages)) => messages,
                _ => Vec::new(),
            };
            (messages, scalar_string(&model), scalar_string(&session_id))
        }
        GeminiDocument::Other => (Vec::new(), None, None),
    };
    let ctx = FileContext {
        file: file.to_owned(),
        session_id: session_id.unwrap_or_else(|| file.to_owned()),
        fallback_model: model,
        fallback_timestamp: file_mtime_iso(file),
    };
    let mut collector = Collector::new(&ctx);
    for (index, message) in messages.iter().enumerate() {
        collector.push(index, message);
    }
    out.events = collector.events;
    out.skipped.extend(collector.skipped);
    out.warnings.extend(collector.warnings);
    out
}

fn read_file(file: &str) -> ReaderResult {
    if file.ends_with(".jsonl") {
        read_jsonl_file(file)
    } else {
        read_json_file(file)
    }
}

fn gemini_transcript_files(root: &Path) -> Vec<PathBuf> {
    let tmp = root.join("tmp");
    let chats_marker = format!("{MAIN_SEPARATOR}chats{MAIN_SEPARATOR}");
    list_files(&tmp, |name| {
        name.ends_with(".json") || name.ends_with(".jsonl")
    })
    .into_iter()
    .filter(|file| file.contains(&chats_marker))
    .map(PathBuf::from)
    .collect()
}

/// Read all gemini usage events from the given root.
pub fn read_gemini(root: &Path) -> ReaderResult {
    read_gemini_cached(root, None)
}

fn read_gemini_files_cached(files: &[String], cache_dir: Option<&Path>) -> ReaderResult {
    read_files_chunked_cached(files, "gemini", cache_dir, |file, skipped, warnings| {
        let result = read_file(file);
        skipped.extend(result.skipped);
        warnings.extend(result.warnings);
        result.events
    })
}

pub fn read_gemini_cached(root: &Path, cache_dir: Option<&Path>) -> ReaderResult {
    let tmp = root.join("tmp");
    if !dir_exists(&tmp) {
        return ReaderResult::default();
    }
    let files: Vec<String> = gemini_transcript_files(root)
        .into_iter()
        .map(|file| file.to_string_lossy().into_owned())
        .collect();
    read_gemini_files_cached(&files, cache_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::shared::scratch_dir;

    #[test]
    fn jsonl_line_diagnostics_precede_record_diagnostics() {
        let scratch = scratch_dir("gemini-jsonl-diagnostic-order");
        let file = scratch.join("session.jsonl");
        std::fs::write(&file, "{\"type\":\"gemini\",\"model\":\"m\"}\n{\n").unwrap();
        let result = read_jsonl_file(file.to_str().unwrap());
        assert_eq!(result.warnings.len(), 2);
        assert!(result.warnings[0].message.contains("malformed line"));
        assert!(
            result.warnings[1]
                .message
                .contains("malformed gemini record")
        );
        assert!(result.skipped[0].ends_with(":2"));
        assert!(result.skipped[1].ends_with(":1"));
    }
}
