use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::reader::{Reader, ReaderContext};
use super::shared::{
    ByteLines, ReaderResult, ReaderWarning, basename, list_files, non_object_methods,
    parse_timestamp_to_iso, read_files_chunked_cached,
};
use super::sqlite_store::open_readonly;
use crate::types::{
    ScalarValue, TokenCounts, UsageEvent, ValidatedIgnoredAny, scalar_f64, scalar_json,
    scalar_string,
};

const DEVIN_PROVIDER: &str = "devin";

/// The devin reader wired into the harness registry. It reads the CLI SQLite
/// store (authoritative) and the Desktop ACP `.ndjson` store, dropping Desktop
/// usage for any session the CLI already covered.
pub struct DevinReader;

impl Reader for DevinReader {
    fn harness_id(&self) -> &'static str {
        "devin"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let db_path = devin_db_path(ctx.env("DEVIN_DATA_DIR"), ctx.home());
        let desktop_root = devin_desktop_root(ctx.env("DEVIN_DESKTOP_DIR"), ctx.home());
        read_devin_cached(&db_path, &desktop_root, ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        let db_path = devin_db_path(ctx.env("DEVIN_DATA_DIR"), ctx.home());
        let mut roots = super::cache::sqlite_source_paths(&[db_path]);
        roots.push(devin_desktop_root(ctx.env("DEVIN_DESKTOP_DIR"), ctx.home()));
        roots
    }
}

/// Resolve the CLI database path.
pub fn devin_db_path(data_dir: Option<&str>, home: &Path) -> PathBuf {
    if let Some(v) = data_dir
        && !v.is_empty()
    {
        return PathBuf::from(v).join("cli").join("sessions.db");
    }
    home.join(".local")
        .join("share")
        .join("devin")
        .join("cli")
        .join("sessions.db")
}

/// Resolve the Desktop ACP-events root.
pub fn devin_desktop_root(desktop_dir: Option<&str>, home: &Path) -> PathBuf {
    if let Some(v) = desktop_dir
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    home.join("Library")
        .join("Application Support")
        .join("Devin")
        .join("User")
        .join("acp-events")
}

/// "adaptive" is a routing mode, not a model.
fn resolve_model(value: Option<String>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "adaptive" {
        return None;
    }
    Some(trimmed.to_owned())
}

#[derive(Default)]
struct DevinMetrics {
    input_tokens: Option<ScalarValue>,
    output_tokens: Option<ScalarValue>,
    cache_read_tokens: Option<ScalarValue>,
    cache_creation_tokens: Option<ScalarValue>,
}

enum DevinMetricsValue {
    Object(DevinMetrics),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinMetricsValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinMetricsVisitor)
    }
}

struct DevinMetricsVisitor;

impl<'de> serde::de::Visitor<'de> for DevinMetricsVisitor {
    type Value = DevinMetricsValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin metrics")
    }

    non_object_methods!(DevinMetricsValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DevinMetrics::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "input_tokens" => out.input_tokens = Some(map.next_value::<ScalarValue>()?),
                "output_tokens" => out.output_tokens = Some(map.next_value::<ScalarValue>()?),
                "cache_read_tokens" => {
                    out.cache_read_tokens = Some(map.next_value::<ScalarValue>()?)
                }
                "cache_creation_tokens" => {
                    out.cache_creation_tokens = Some(map.next_value::<ScalarValue>()?)
                }
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinMetricsValue::Object(out))
    }
}

#[derive(Default)]
struct DevinMetadata {
    generation_model: Option<ScalarValue>,
    total_time_ms: Option<ScalarValue>,
    num_tokens: Option<ScalarValue>,
    created_at: Option<ScalarValue>,
    metrics: Option<DevinMetricsValue>,
}

enum DevinMetadataValue {
    Object(DevinMetadata),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinMetadataValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinMetadataVisitor)
    }
}

struct DevinMetadataVisitor;

impl<'de> serde::de::Visitor<'de> for DevinMetadataVisitor {
    type Value = DevinMetadataValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin metadata")
    }

    non_object_methods!(DevinMetadataValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DevinMetadata::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "generation_model" => out.generation_model = Some(map.next_value::<ScalarValue>()?),
                "total_time_ms" => out.total_time_ms = Some(map.next_value::<ScalarValue>()?),
                "num_tokens" => out.num_tokens = Some(map.next_value::<ScalarValue>()?),
                "created_at" => out.created_at = Some(map.next_value::<ScalarValue>()?),
                "metrics" => out.metrics = Some(map.next_value::<DevinMetricsValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinMetadataValue::Object(out))
    }
}

struct DevinChat {
    role: Option<ScalarValue>,
    metadata: Option<DevinMetadataValue>,
}

#[allow(clippy::large_enum_variant)]
enum DevinChatValue {
    Object(DevinChat),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinChatValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinChatVisitor)
    }
}

struct DevinChatVisitor;

impl<'de> serde::de::Visitor<'de> for DevinChatVisitor {
    type Value = DevinChatValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin chat message")
    }

    non_object_methods!(DevinChatValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut role = None;
        let mut metadata = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "role" => role = Some(map.next_value::<ScalarValue>()?),
                "metadata" => metadata = Some(map.next_value::<DevinMetadataValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinChatValue::Object(DevinChat { role, metadata }))
    }
}

#[derive(Default)]
struct DevinDesktopUsageMeta {
    input_tokens: Option<ScalarValue>,
    output_tokens: Option<ScalarValue>,
    cached_read_tokens: Option<ScalarValue>,
    cached_write_tokens: Option<ScalarValue>,
    model: Option<ScalarValue>,
}

enum DevinDesktopUsageMetaValue {
    Object(DevinDesktopUsageMeta),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinDesktopUsageMetaValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinDesktopUsageMetaVisitor)
    }
}

struct DevinDesktopUsageMetaVisitor;

impl<'de> serde::de::Visitor<'de> for DevinDesktopUsageMetaVisitor {
    type Value = DevinDesktopUsageMetaValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin desktop usage metadata")
    }

    non_object_methods!(DevinDesktopUsageMetaValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DevinDesktopUsageMeta::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "cognition.ai/inputTokens" => {
                    out.input_tokens = Some(map.next_value::<ScalarValue>()?)
                }
                "cognition.ai/outputTokens" => {
                    out.output_tokens = Some(map.next_value::<ScalarValue>()?)
                }
                "cognition.ai/cachedReadTokens" => {
                    out.cached_read_tokens = Some(map.next_value::<ScalarValue>()?)
                }
                "cognition.ai/cachedWriteTokens" => {
                    out.cached_write_tokens = Some(map.next_value::<ScalarValue>()?)
                }
                "cognition.ai/model" => out.model = Some(map.next_value::<ScalarValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinDesktopUsageMetaValue::Object(out))
    }
}

struct DevinDesktopContent {
    metadata: Option<DevinMetadataValue>,
}

enum DevinDesktopContentValue {
    Object(DevinDesktopContent),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinDesktopContentValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinDesktopContentVisitor)
    }
}

struct DevinDesktopContentVisitor;

impl<'de> serde::de::Visitor<'de> for DevinDesktopContentVisitor {
    type Value = DevinDesktopContentValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin desktop content")
    }

    non_object_methods!(DevinDesktopContentValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut metadata = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "metadata" => metadata = Some(map.next_value::<DevinMetadataValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinDesktopContentValue::Object(DevinDesktopContent {
            metadata,
        }))
    }
}

#[derive(Default)]
struct DevinDesktopNotification {
    session_update: Option<ScalarValue>,
    title: Option<ScalarValue>,
    timestamp: Option<ScalarValue>,
    created_at: Option<ScalarValue>,
    content: Option<DevinDesktopContentValue>,
    metadata: Option<DevinMetadataValue>,
    metrics: Option<DevinMetricsValue>,
    usage_meta: Option<DevinDesktopUsageMetaValue>,
}

#[allow(clippy::large_enum_variant)]
enum DevinDesktopNotificationValue {
    Object(DevinDesktopNotification),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinDesktopNotificationValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinDesktopNotificationVisitor)
    }
}

struct DevinDesktopNotificationVisitor;

impl<'de> serde::de::Visitor<'de> for DevinDesktopNotificationVisitor {
    type Value = DevinDesktopNotificationValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin desktop notification")
    }

    non_object_methods!(DevinDesktopNotificationValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut out = DevinDesktopNotification::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "sessionUpdate" => out.session_update = Some(map.next_value::<ScalarValue>()?),
                "title" => out.title = Some(map.next_value::<ScalarValue>()?),
                "timestamp" => out.timestamp = Some(map.next_value::<ScalarValue>()?),
                "created_at" => out.created_at = Some(map.next_value::<ScalarValue>()?),
                "content" => out.content = Some(map.next_value::<DevinDesktopContentValue>()?),
                "metadata" => out.metadata = Some(map.next_value::<DevinMetadataValue>()?),
                "metrics" => out.metrics = Some(map.next_value::<DevinMetricsValue>()?),
                "_meta" => out.usage_meta = Some(map.next_value::<DevinDesktopUsageMetaValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinDesktopNotificationValue::Object(out))
    }
}

struct DevinDesktopLine {
    notification: Option<DevinDesktopNotificationValue>,
}

#[allow(clippy::large_enum_variant)]
enum DevinDesktopLineValue {
    Object(DevinDesktopLine),
    Other,
}

impl<'de> serde::Deserialize<'de> for DevinDesktopLineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DevinDesktopLineVisitor)
    }
}

struct DevinDesktopLineVisitor;

impl<'de> serde::de::Visitor<'de> for DevinDesktopLineVisitor {
    type Value = DevinDesktopLineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("devin desktop line")
    }

    non_object_methods!(DevinDesktopLineValue::Other);

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut notification = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "notification" => {
                    notification = Some(map.next_value::<DevinDesktopNotificationValue>()?)
                }
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(DevinDesktopLineValue::Object(DevinDesktopLine {
            notification,
        }))
    }
}

fn scalar_timestamp(value: &Option<ScalarValue>) -> Option<String> {
    value
        .as_ref()
        .and_then(|v| parse_timestamp_to_iso(&scalar_json(v)))
}

fn metadata_object(value: Option<&DevinMetadataValue>) -> Option<&DevinMetadata> {
    match value {
        Some(DevinMetadataValue::Object(metadata)) => Some(metadata),
        _ => None,
    }
}

fn metrics_object(value: Option<&DevinMetricsValue>) -> Option<&DevinMetrics> {
    match value {
        Some(DevinMetricsValue::Object(metrics)) => Some(metrics),
        _ => None,
    }
}

fn content_metadata(content: Option<&DevinDesktopContentValue>) -> Option<&DevinMetadataValue> {
    match content {
        Some(DevinDesktopContentValue::Object(content)) => content.metadata.as_ref(),
        _ => None,
    }
}

fn max0_scalar(value: &Option<ScalarValue>) -> u64 {
    value
        .as_ref()
        .and_then(scalar_f64)
        .map(|n| n.max(0.0) as u64)
        .unwrap_or(0)
}

fn db_text(cell: rusqlite::types::ValueRef<'_>) -> Option<String> {
    match cell {
        rusqlite::types::ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).ok().map(str::to_owned)
        }
        _ => None,
    }
}

fn db_number(cell: rusqlite::types::ValueRef<'_>) -> Option<f64> {
    match cell {
        rusqlite::types::ValueRef::Integer(value) => Some(value as f64),
        rusqlite::types::ValueRef::Real(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

fn db_scalar_text(cell: rusqlite::types::ValueRef<'_>) -> String {
    match cell {
        rusqlite::types::ValueRef::Integer(value) => value.to_string(),
        rusqlite::types::ValueRef::Real(value) => value.to_string(),
        rusqlite::types::ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).unwrap_or("").to_owned()
        }
        _ => String::new(),
    }
}

struct CliSession {
    title: Option<String>,
}

struct CliRead {
    events: Vec<UsageEvent>,
    title_to_session: HashMap<String, Option<String>>,
}

fn read_cli_sessions(conn: &rusqlite::Connection) -> rusqlite::Result<HashMap<String, CliSession>> {
    let mut stmt = conn.prepare("SELECT id, title, model, working_directory FROM sessions")?;
    let mut rows = stmt.query([])?;
    let mut sessions = HashMap::new();
    while let Some(row) = rows.next()? {
        let id = match db_text(row.get_ref(0)?) {
            Some(id) => id,
            None => continue,
        };
        sessions.insert(
            id,
            CliSession {
                title: db_text(row.get_ref(1)?),
            },
        );
    }
    Ok(sessions)
}

fn read_cli_messages(
    conn: &rusqlite::Connection,
    db_path: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> rusqlite::Result<Vec<UsageEvent>> {
    let mut stmt = conn.prepare(
        "SELECT m.row_id AS row_id, m.session_id AS session_id, m.chat_message AS chat_message, \
         m.created_at AS created_at, s.model AS session_model \
         FROM message_nodes m JOIN sessions s ON s.id = m.session_id ORDER BY m.row_id",
    )?;
    let mut rows = stmt.query([])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let row_id = db_scalar_text(row.get_ref(0)?);
        let session_id = db_text(row.get_ref(1)?);
        let chat_raw = db_text(row.get_ref(2)?);
        let (session_id, chat_raw) = match (session_id, chat_raw) {
            (Some(s), Some(c)) => (s, c),
            _ => continue,
        };
        let chat: DevinChatValue = match serde_json::from_str(&chat_raw) {
            Ok(v) => v,
            Err(_) => {
                skipped.push(format!("{db_path}:{row_id}"));
                warnings.push(ReaderWarning {
                    message: format!("skipping malformed devin message {db_path}:{row_id}\n"),
                });
                continue;
            }
        };
        let chat = match chat {
            DevinChatValue::Object(chat) => chat,
            DevinChatValue::Other => continue,
        };
        if scalar_string(&chat.role).as_deref() != Some("assistant") {
            continue;
        }
        let metadata = match chat.metadata {
            Some(DevinMetadataValue::Object(metadata)) => metadata,
            _ => continue,
        };
        let metrics = match metadata.metrics.as_ref() {
            Some(DevinMetricsValue::Object(metrics)) => Some(metrics),
            _ => None,
        };
        let tokens = if let Some(metrics) = metrics {
            TokenCounts {
                input: max0_scalar(&metrics.input_tokens),
                output: max0_scalar(&metrics.output_tokens),
                cache_read: max0_scalar(&metrics.cache_read_tokens),
                cache_write: max0_scalar(&metrics.cache_creation_tokens),
                cache_write1h: None,
                reasoning: 0,
            }
        } else {
            let num_tokens = metadata.num_tokens.as_ref().and_then(scalar_f64);
            match num_tokens {
                Some(n) if n > 0.0 => TokenCounts {
                    input: 0,
                    output: n as u64,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write1h: None,
                    reasoning: 0,
                },
                _ => continue,
            }
        };
        if tokens.input == 0
            && tokens.output == 0
            && tokens.cache_read == 0
            && tokens.cache_write == 0
        {
            // a zero-usage row must not become a precedence marker
            continue;
        }
        let session_model = db_text(row.get_ref(4)?);
        let model = resolve_model(scalar_string(&metadata.generation_model))
            .or_else(|| resolve_model(session_model));
        let model = match model {
            Some(m) => m,
            None => continue,
        };
        let created_seconds = db_number(row.get_ref(3)?);
        let total_time_ms = metadata.total_time_ms.as_ref().and_then(scalar_f64);
        let created_ms = created_seconds.map(|s| s * 1000.0);
        let start_ms = match (created_ms, total_time_ms) {
            (Some(c), Some(t)) => Some(c - t),
            (c, _) => c,
        };
        let timestamp = match start_ms {
            Some(s) if s > 0.0 => parse_timestamp_to_iso(&Value::from(s)),
            _ => None,
        };
        let timestamp = match timestamp {
            Some(t) => t,
            None => {
                skipped.push(format!("{db_path}:{row_id}"));
                warnings.push(ReaderWarning {
                    message: format!(
                        "skipping devin message with unusable timestamp {db_path}:{row_id}\n"
                    ),
                });
                continue;
            }
        };
        events.push(UsageEvent {
            harness: "devin".to_owned(),
            timestamp,
            session_id: session_id.clone(),
            message_id: format!("devin-cli:{session_id}:{row_id}"),
            turn: true,
            subagent: false,
            model: format!("{DEVIN_PROVIDER}/{model}"),
            tokens,
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        });
    }
    Ok(events)
}

/// Read the CLI SQLite store.
fn read_cli(
    db_path: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> CliRead {
    let conn = match open_readonly(db_path) {
        Ok(c) => c,
        Err(e) => {
            warnings.push(ReaderWarning {
                message: format!("unable to read devin database {db_path}: {e}\n"),
            });
            skipped.push(db_path.to_owned());
            return CliRead {
                events: Vec::new(),
                title_to_session: HashMap::new(),
            };
        }
    };

    let sessions = match read_cli_sessions(&conn) {
        Ok(sessions) => sessions,
        Err(e) => {
            warnings.push(ReaderWarning {
                message: format!("unable to read devin database {db_path}: {e}\n"),
            });
            skipped.push(db_path.to_owned());
            return CliRead {
                events: Vec::new(),
                title_to_session: HashMap::new(),
            };
        }
    };

    let mut message_skipped = Vec::new();
    let mut message_warnings = Vec::new();
    let events =
        match read_cli_messages(&conn, db_path, &mut message_skipped, &mut message_warnings) {
            Ok(events) => events,
            Err(e) => {
                warnings.push(ReaderWarning {
                    message: format!("unable to read devin database {db_path}: {e}\n"),
                });
                skipped.push(db_path.to_owned());
                return CliRead {
                    events: Vec::new(),
                    title_to_session: HashMap::new(),
                };
            }
        };
    skipped.extend(message_skipped);
    warnings.extend(message_warnings);

    // build a title -> session lookup; an ambiguous title (>1 session) is left
    // unresolved (None).
    let mut title_counts: HashMap<String, HashSet<String>> = HashMap::new();
    for (id, session) in &sessions {
        let title = match &session.title {
            Some(t) if !t.trim().is_empty() => t,
            _ => continue,
        };
        title_counts
            .entry(title.clone())
            .or_default()
            .insert(id.clone());
    }
    let mut title_to_session: HashMap<String, Option<String>> = HashMap::new();
    for (title, ids) in title_counts {
        let resolved = if ids.len() == 1 {
            ids.into_iter().next()
        } else {
            None
        };
        title_to_session.insert(title, resolved);
    }
    CliRead {
        events,
        title_to_session,
    }
}

/// The file name with the `.ndjson` extension stripped.
fn ndjson_stem(file: &str) -> String {
    let base = basename(file);
    base.strip_suffix(".ndjson").unwrap_or(&base).to_owned()
}

fn read_desktop_file(
    file: &str,
    title_to_session: &HashMap<String, Option<String>>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Vec<UsageEvent> {
    let handle = match std::fs::File::open(file) {
        Ok(handle) => handle,
        Err(_) => {
            warnings.push(ReaderWarning {
                message: format!("skipping unreadable file {file}\n"),
            });
            skipped.push(file.to_owned());
            return Vec::new();
        }
    };
    let mut lines = Vec::new();
    let mut line_skipped = Vec::new();
    let mut line_warnings = Vec::new();
    let mut reader = ByteLines::new(handle);
    let mut index = 0_usize;
    let mut unreadable = false;
    loop {
        let raw = match reader.next_line() {
            Ok(Some(raw)) => raw,
            Ok(None) => break,
            Err(_) => {
                unreadable = true;
                break;
            }
        };
        let line = match std::str::from_utf8(raw) {
            Ok(line) => line.trim(),
            Err(_) => {
                unreadable = true;
                break;
            }
        };
        if line.is_empty() {
            index += 1;
            continue;
        }
        match serde_json::from_str::<DevinDesktopLineValue>(line) {
            Ok(value) => lines.push((index, value)),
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
    if unreadable {
        warnings.push(ReaderWarning {
            message: format!("skipping unreadable file {file}\n"),
        });
        skipped.push(file.to_owned());
        return Vec::new();
    }
    warnings.extend(line_warnings);
    skipped.extend(line_skipped);

    let stem = ndjson_stem(file);
    // resolve the file's final title before emitting any event
    let mut title: Option<String> = None;
    for (_, line) in &lines {
        let DevinDesktopLineValue::Object(line) = line else {
            continue;
        };
        let notification = match line.notification.as_ref() {
            Some(DevinDesktopNotificationValue::Object(notification)) => notification,
            _ => continue,
        };
        if scalar_string(&notification.session_update).as_deref() == Some("session_info_update") {
            title = scalar_string(&notification.title).or(title);
        }
    }
    let resolved_session: Option<String> = match &title {
        Some(t) => title_to_session.get(t).cloned().flatten(),
        None => None,
    };

    let mut agg = TokenCounts {
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cache_write1h: None,
        reasoning: 0,
    };
    let mut saw_usage = false;
    let mut agg_model: Option<String> = None;
    let mut agg_timestamp: Option<String> = None;
    let mut legacy_index: usize = 0;
    let mut events = Vec::new();

    for (index, line) in &lines {
        let DevinDesktopLineValue::Object(line) = line else {
            continue;
        };
        let notification = match line.notification.as_ref() {
            Some(DevinDesktopNotificationValue::Object(notification)) => notification,
            _ => continue,
        };
        let kind = scalar_string(&notification.session_update);
        if kind.as_deref() == Some("session_info_update") {
            continue;
        }
        if kind.as_deref() == Some("usage_update") {
            let meta = match notification.usage_meta.as_ref() {
                Some(DevinDesktopUsageMetaValue::Object(meta)) => meta,
                _ => continue,
            };
            let input = max0_scalar(&meta.input_tokens);
            let cache_read = max0_scalar(&meta.cached_read_tokens);
            agg.input = agg.input.max(input.saturating_sub(cache_read));
            agg.cache_read = agg.cache_read.max(cache_read);
            agg.cache_write = agg.cache_write.max(max0_scalar(&meta.cached_write_tokens));
            agg.output += max0_scalar(&meta.output_tokens);
            if agg_model.is_none() {
                agg_model = resolve_model(scalar_string(&meta.model));
            }
            if agg_timestamp.is_none() {
                agg_timestamp = scalar_timestamp(&notification.timestamp);
            }
            saw_usage = true;
            continue;
        }
        // legacy embedded-metrics event: one message per line
        let content_metrics =
            content_metadata(notification.content.as_ref()).and_then(|m| match m {
                DevinMetadataValue::Object(metadata) => metadata.metrics.as_ref(),
                DevinMetadataValue::Other => None,
            });
        let own_metrics = metadata_object(notification.metadata.as_ref())
            .and_then(|metadata| metadata.metrics.as_ref());
        let metrics_value = content_metrics
            .or(own_metrics)
            .or(notification.metrics.as_ref());
        let metrics = match metrics_object(metrics_value) {
            Some(metrics) => metrics,
            None => continue,
        };
        let tokens = TokenCounts {
            input: max0_scalar(&metrics.input_tokens),
            output: max0_scalar(&metrics.output_tokens),
            cache_read: max0_scalar(&metrics.cache_read_tokens),
            cache_write: max0_scalar(&metrics.cache_creation_tokens),
            cache_write1h: None,
            reasoning: 0,
        };
        if tokens.input == 0
            && tokens.output == 0
            && tokens.cache_read == 0
            && tokens.cache_write == 0
        {
            legacy_index += 1;
            continue;
        }
        let model = resolve_model(
            metadata_object(content_metadata(notification.content.as_ref()))
                .and_then(|metadata| scalar_string(&metadata.generation_model)),
        )
        .or_else(|| {
            resolve_model(
                metadata_object(notification.metadata.as_ref())
                    .and_then(|metadata| scalar_string(&metadata.generation_model)),
            )
        });
        let legacy_ts = [
            metadata_object(content_metadata(notification.content.as_ref()))
                .and_then(|metadata| scalar_timestamp(&metadata.created_at)),
            metadata_object(notification.metadata.as_ref())
                .and_then(|metadata| scalar_timestamp(&metadata.created_at)),
            scalar_timestamp(&notification.created_at),
            scalar_timestamp(&notification.timestamp),
        ]
        .into_iter()
        .find_map(|timestamp| timestamp);
        let legacy_ts = match legacy_ts {
            Some(t) => t,
            None => {
                skipped.push(format!("{file}:{}", index + 1));
                warnings.push(ReaderWarning {
                    message: format!(
                        "skipping devin desktop event with unusable timestamp {file}:{}\n",
                        index + 1
                    ),
                });
                legacy_index += 1;
                continue;
            }
        };
        let session_id = resolved_session.clone().unwrap_or_else(|| stem.clone());
        events.push(UsageEvent {
            harness: "devin".to_owned(),
            timestamp: legacy_ts,
            session_id,
            message_id: format!("devin-desktop:{file}:{legacy_index}"),
            turn: true,
            subagent: false,
            model: format!(
                "{DEVIN_PROVIDER}/{}",
                model.unwrap_or_else(|| DEVIN_PROVIDER.to_owned())
            ),
            tokens,
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        });
        legacy_index += 1;
    }

    if saw_usage {
        if agg.input == 0 && agg.output == 0 && agg.cache_read == 0 && agg.cache_write == 0 {
            return events;
        }
        let agg_timestamp = match agg_timestamp {
            Some(t) => t,
            None => {
                skipped.push(format!("{file}:usage"));
                warnings.push(ReaderWarning {
                    message: format!(
                        "skipping devin desktop usage with unusable timestamp {file}:usage\n"
                    ),
                });
                return events;
            }
        };
        let session_id = resolved_session.clone().unwrap_or_else(|| stem.clone());
        events.push(UsageEvent {
            harness: "devin".to_owned(),
            timestamp: agg_timestamp,
            session_id,
            message_id: format!("devin-desktop:{file}:usage"),
            turn: false,
            subagent: false,
            model: format!(
                "{DEVIN_PROVIDER}/{}",
                agg_model.unwrap_or_else(|| DEVIN_PROVIDER.to_owned())
            ),
            tokens: agg,
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        });
    }
    events
}

/// Read the Desktop ACP `.ndjson` store.
fn title_map_digest(title_to_session: &HashMap<String, Option<String>>) -> String {
    use sha2::Digest;

    let mut entries: Vec<_> = title_to_session.iter().collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    let mut hasher = sha2::Sha256::new();
    for (title, session) in entries {
        hasher.update((title.len() as u64).to_le_bytes());
        hasher.update(title.as_bytes());
        match session {
            Some(session) => {
                hasher.update([1]);
                hasher.update((session.len() as u64).to_le_bytes());
                hasher.update(session.as_bytes());
            }
            None => hasher.update([0]),
        }
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(format!("{byte:02x}").as_str());
    }
    out
}

fn read_desktop(
    root: &Path,
    title_to_session: &HashMap<String, Option<String>>,
    cache_dir: Option<&Path>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Vec<UsageEvent> {
    let files = list_files(root, |name| name.ends_with(".ndjson"));
    let namespace = format!("devin-desktop:{}", title_map_digest(title_to_session));
    let result = read_files_chunked_cached(
        &files,
        &namespace,
        cache_dir,
        |file, part_skipped, part_warnings| {
            read_desktop_file(file, title_to_session, part_skipped, part_warnings)
        },
    );
    skipped.extend(result.skipped);
    warnings.extend(result.warnings);
    result.events
}

/// Read all devin usage events.
pub fn read_devin(db_path: &Path, desktop_root: &Path) -> ReaderResult {
    read_devin_cached(db_path, desktop_root, None)
}

/// Read all devin usage events, optionally reusing unchanged Desktop files.
pub fn read_devin_cached(
    db_path: &Path,
    desktop_root: &Path,
    cache_dir: Option<&Path>,
) -> ReaderResult {
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();
    let mut seen_sessions: HashSet<String> = HashSet::new();
    let mut title_to_session: HashMap<String, Option<String>> = HashMap::new();

    if db_path.exists() {
        let db_str = db_path.to_string_lossy().into_owned();
        let cli = read_cli(&db_str, &mut skipped, &mut warnings);
        title_to_session = cli.title_to_session;
        for event in cli.events {
            seen_sessions.insert(event.session_id.clone());
            events.push(event);
        }
    }
    for event in read_desktop(
        desktop_root,
        &title_to_session,
        cache_dir,
        &mut skipped,
        &mut warnings,
    ) {
        // the CLI db is authoritative; drop Desktop usage for a covered session
        if seen_sessions.contains(&event.session_id) {
            continue;
        }
        events.push(event);
    }
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}
