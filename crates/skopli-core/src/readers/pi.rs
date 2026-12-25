use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::reader::{Reader, ReaderContext};
use super::shared::{
    ByteLines, ReaderResult, ReaderWarning, as_string, file_mtime_iso, finite_number, list_files,
    non_object_methods, read_files_chunked_cached,
};
use crate::types::{TokenCounts, UsageEvent, ValidatedIgnoredAny};

/// The pi reader wired into the harness registry.
pub struct PiReader;

impl Reader for PiReader {
    fn harness_id(&self) -> &'static str {
        "pi"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let root = pi_sessions_root(ctx.env("PI_AGENT_DIR"), ctx.home());
        read_pi_root_cached(&root, "pi", ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        vec![pi_sessions_root(ctx.env("PI_AGENT_DIR"), ctx.home())]
    }
}

/// The omp reader wired into the harness registry.
pub struct OmpReader;

impl Reader for OmpReader {
    fn harness_id(&self) -> &'static str {
        "omp"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let root = omp_sessions_root(ctx.home());
        read_pi_root_cached(&root, "omp", ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        vec![omp_sessions_root(ctx.home())]
    }
}

/// The Prime Agent reader wired into the harness registry. Prime Agent is a
/// pi-ai family harness, so it shares the pi JSONL logic; only the sessions
/// roots differ (`~/.prime/agent/sessions`, env overrides
/// `PRIME_AGENT_SESSION_DIR` and `PRIME_AGENT_CODING_AGENT_DIR`).
pub struct PrimeReader;

impl Reader for PrimeReader {
    fn harness_id(&self) -> &'static str {
        "prime"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let roots = prime_sessions_roots(
            ctx.env("PRIME_AGENT_SESSION_DIR"),
            ctx.env("PRIME_AGENT_CODING_AGENT_DIR"),
            ctx.home(),
        );
        read_pi_roots_cached(&roots, "prime", ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        prime_sessions_roots(
            ctx.env("PRIME_AGENT_SESSION_DIR"),
            ctx.env("PRIME_AGENT_CODING_AGENT_DIR"),
            ctx.home(),
        )
    }
}

/// The gajae-code (gjc) reader wired into the harness registry. Another pi-ai
/// family harness sharing the pi JSONL logic; roots are `~/.gjc/agent/sessions`
/// (env overrides `GJC_CONFIG_DIR` / `GJC_CODING_AGENT_DIR`) plus the XDG-aware
/// `$XDG_STATE_HOME/gjc/agent/sessions`.
pub struct GajaeReader;

impl Reader for GajaeReader {
    fn harness_id(&self) -> &'static str {
        "gajae"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let roots = gajae_sessions_roots(
            ctx.env("GJC_CODING_AGENT_DIR"),
            ctx.env("GJC_CONFIG_DIR"),
            ctx.env("XDG_STATE_HOME"),
            ctx.home(),
        );
        read_pi_roots_cached(&roots, "gajae", ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        gajae_sessions_roots(
            ctx.env("GJC_CODING_AGENT_DIR"),
            ctx.env("GJC_CONFIG_DIR"),
            ctx.env("XDG_STATE_HOME"),
            ctx.home(),
        )
    }
}

/// The Kimchi Coding reader wired into the harness registry. Kimchi is built on
/// `pi-coding-agent`, so it shares the pi JSONL logic under its own agent dir.
pub struct KimchiReader;

impl Reader for KimchiReader {
    fn harness_id(&self) -> &'static str {
        "kimchi"
    }

    fn read(&self, ctx: &ReaderContext) -> ReaderResult {
        let roots = kimchi_sessions_roots(ctx.env("KIMCHI_CODING_AGENT_DIR"), ctx.home());
        read_pi_roots_cached(&roots, "kimchi", ctx.usage_cache_dir())
    }

    fn cache_roots(&self, ctx: &ReaderContext) -> Vec<PathBuf> {
        kimchi_sessions_roots(ctx.env("KIMCHI_CODING_AGENT_DIR"), ctx.home())
    }
}

/// Resolve the pi sessions root.
pub fn pi_sessions_root(override_dir: Option<&str>, home: &Path) -> PathBuf {
    if let Some(v) = override_dir
        && !v.is_empty()
    {
        return PathBuf::from(v).join("sessions");
    }
    home.join(".pi").join("agent").join("sessions")
}

/// Resolve the omp sessions root.
pub fn omp_sessions_root(home: &Path) -> PathBuf {
    home.join(".omp").join("agent").join("sessions")
}

/// Resolve the Prime Agent sessions roots. `PRIME_AGENT_SESSION_DIR` is a
/// sessions dir used verbatim; `PRIME_AGENT_CODING_AGENT_DIR` is an agent dir
/// with `sessions` appended; otherwise the default `~/.prime/agent/sessions`.
pub fn prime_sessions_roots(
    session_dir: Option<&str>,
    agent_dir: Option<&str>,
    home: &Path,
) -> Vec<PathBuf> {
    if let Some(v) = session_dir
        && !v.is_empty()
    {
        return vec![PathBuf::from(v)];
    }
    if let Some(v) = agent_dir
        && !v.is_empty()
    {
        return vec![PathBuf::from(v).join("sessions")];
    }
    vec![home.join(".prime").join("agent").join("sessions")]
}

/// Resolve the gajae-code (gjc) sessions roots. `GJC_CODING_AGENT_DIR` is an
/// agent dir with `sessions` appended; `GJC_CONFIG_DIR` is the `.gjc` config
/// root with `agent/sessions` appended; otherwise the default
/// `~/.gjc/agent/sessions` plus the XDG-aware `$XDG_STATE_HOME/gjc/agent/sessions`.
pub fn gajae_sessions_roots(
    agent_dir: Option<&str>,
    config_dir: Option<&str>,
    xdg_state_home: Option<&str>,
    home: &Path,
) -> Vec<PathBuf> {
    if let Some(v) = agent_dir.filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(v).join("sessions")];
    }
    if let Some(v) = config_dir.filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(v).join("agent").join("sessions")];
    }
    let mut roots = vec![home.join(".gjc").join("agent").join("sessions")];
    if let Some(v) = xdg_state_home
        && !v.is_empty()
    {
        roots.push(PathBuf::from(v).join("gjc").join("agent").join("sessions"));
    }
    roots
}

/// Resolve the Kimchi Coding sessions roots: `<agent dir>/sessions`, where the
/// agent dir is `KIMCHI_CODING_AGENT_DIR` or `~/.config/kimchi/harness`. The
/// variable is the value kimchi exports to its subprocesses; honouring it is a
/// skopli override, not a kimchi relocation knob. `~/.pi/agent/sessions`
/// belongs to pi and is never read here.
pub fn kimchi_sessions_roots(agent_dir: Option<&str>, home: &Path) -> Vec<PathBuf> {
    let agent_dir = match agent_dir.filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => home.join(".config/kimchi/harness"),
    };
    vec![agent_dir.join("sessions")]
}

/// Read pi-family usage events from several sessions roots into one result,
/// deduplicating by message id across every root.
pub fn read_pi_roots(roots: &[PathBuf], harness: &str) -> ReaderResult {
    read_pi_roots_cached(roots, harness, None)
}

pub fn read_pi_roots_cached(
    roots: &[PathBuf],
    harness: &str,
    cache_dir: Option<&Path>,
) -> ReaderResult {
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for root in roots {
        read_pi_root_into(
            root,
            harness,
            &mut events,
            &mut skipped,
            &mut warnings,
            &mut seen,
            cache_dir,
        );
    }
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

/// Read pi/omp usage events from a sessions root.
pub fn read_pi_root(root: &Path, harness: &str) -> ReaderResult {
    read_pi_root_cached(root, harness, None)
}

pub fn read_pi_root_cached(root: &Path, harness: &str, cache_dir: Option<&Path>) -> ReaderResult {
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut warnings: Vec<ReaderWarning> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    read_pi_root_into(
        root,
        harness,
        &mut events,
        &mut skipped,
        &mut warnings,
        &mut seen,
        cache_dir,
    );
    ReaderResult {
        events,
        skipped,
        warnings,
    }
}

/// Read pi-family usage events from `root` into the shared accumulators,
/// deduplicating by message id via `seen`.
fn read_pi_root_into(
    root: &Path,
    harness: &str,
    events: &mut Vec<UsageEvent>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
    seen: &mut HashSet<String>,
    cache_dir: Option<&Path>,
) {
    let files = list_files(root, |name| name.ends_with(".jsonl"));
    let part = read_files_chunked_cached(&files, harness, cache_dir, |file, skipped, warnings| {
        read_pi_file(file, harness, skipped, warnings)
    });
    skipped.extend(part.skipped);
    warnings.extend(part.warnings);
    for event in part.events {
        let tokens_json = serde_json::to_string(&event.tokens).unwrap_or_default();
        let dedup_key = format!(
            "{}:{}:{}:{}",
            event.session_id, event.message_id, event.model, tokens_json
        );
        if seen.insert(dedup_key) {
            events.push(event);
        }
    }
}

fn value_str(value: &Option<Value>) -> Option<&str> {
    value.as_ref().and_then(Value::as_str)
}

#[allow(clippy::large_enum_variant)]
enum PiLineValue {
    Object(PiLine),
    NonObject,
}

impl<'de> serde::Deserialize<'de> for PiLineValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PiLineVisitor)
    }
}

struct PiLineVisitor;

impl<'de> serde::de::Visitor<'de> for PiLineVisitor {
    type Value = PiLineValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a pi transcript line")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut line = PiLine::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => line.kind = Some(map.next_value::<Value>()?),
                "id" => line.id = Some(map.next_value::<Value>()?),
                "timestamp" => line.timestamp = Some(map.next_value::<Value>()?),
                "rlmDepth" => line.rlm_depth = Some(map.next_value::<Value>()?),
                "message" => line.message = Some(map.next_value::<PiMessageValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(PiLineValue::Object(line))
    }

    non_object_methods!(PiLineValue::NonObject);
}

#[derive(Default)]
struct PiLine {
    kind: Option<Value>,
    id: Option<Value>,
    timestamp: Option<Value>,
    rlm_depth: Option<Value>,
    message: Option<PiMessageValue>,
}

#[allow(clippy::large_enum_variant)]
enum PiMessageValue {
    Object(PiMessage),
    Other,
}

impl<'de> serde::Deserialize<'de> for PiMessageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PiMessageVisitor)
    }
}

struct PiMessageVisitor;

impl<'de> serde::de::Visitor<'de> for PiMessageVisitor {
    type Value = PiMessageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a pi message")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut message = PiMessage::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "role" => message.role = Some(map.next_value::<Value>()?),
                "model" => message.model = Some(map.next_value::<Value>()?),
                "usage" => message.usage = Some(map.next_value::<PiUsageValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(PiMessageValue::Object(message))
    }

    non_object_methods!(PiMessageValue::Other);
}

#[derive(Default)]
struct PiMessage {
    role: Option<Value>,
    model: Option<Value>,
    usage: Option<PiUsageValue>,
}

enum PiUsageValue {
    Object(PiUsage),
    Other,
}

impl<'de> serde::Deserialize<'de> for PiUsageValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PiUsageVisitor)
    }
}

struct PiUsageVisitor;

impl<'de> serde::de::Visitor<'de> for PiUsageVisitor {
    type Value = PiUsageValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("pi usage")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut usage = PiUsage::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "input" => usage.input = Some(map.next_value::<Value>()?),
                "output" => usage.output = Some(map.next_value::<Value>()?),
                "cacheRead" => usage.cache_read = Some(map.next_value::<Value>()?),
                "cacheWrite" => usage.cache_write = Some(map.next_value::<Value>()?),
                "cacheWrite1h" => usage.cache_write1h = Some(map.next_value::<Value>()?),
                "reasoning" => usage.reasoning = Some(map.next_value::<Value>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(PiUsageValue::Object(usage))
    }

    non_object_methods!(PiUsageValue::Other);
}

#[derive(Default)]
struct PiUsage {
    input: Option<Value>,
    output: Option<Value>,
    cache_read: Option<Value>,
    cache_write: Option<Value>,
    cache_write1h: Option<Value>,
    reasoning: Option<Value>,
}

fn usage_number(value: &Option<Value>) -> Option<f64> {
    value.as_ref().and_then(finite_number)
}

fn read_pi_file(
    file: &str,
    harness: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Vec<UsageEvent> {
    let skipped_len = skipped.len();
    let warnings_len = warnings.len();
    macro_rules! unreadable_file {
        () => {{
            skipped.truncate(skipped_len);
            warnings.truncate(warnings_len);
            warnings.push(ReaderWarning {
                message: format!("skipping unreadable file {file}\n"),
            });
            skipped.push(file.to_owned());
            return Vec::new();
        }};
    }
    let handle = match File::open(file) {
        Ok(handle) => handle,
        Err(_) => unreadable_file!(),
    };
    let mut reader = ByteLines::new(handle);
    let mut events = Vec::new();
    let mut session_id: Option<String> = None;
    let mut subagent = false;
    let mut previous_was_user = false;
    let mut malformed_usage = Vec::new();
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
        let value = match serde_json::from_str::<PiLineValue>(raw) {
            Ok(PiLineValue::Object(value)) => value,
            Ok(PiLineValue::NonObject) => continue,
            Err(_) => {
                let loc = format!("{file}:{}", line_index + 1);
                warnings.push(ReaderWarning {
                    message: format!("skipping malformed line {loc}\n"),
                });
                skipped.push(loc);
                continue;
            }
        };
        let line_type = value_str(&value.kind);
        if line_type == Some("session") {
            session_id = value.id.as_ref().and_then(as_string);
            subagent = value
                .rlm_depth
                .as_ref()
                .and_then(finite_number)
                .unwrap_or(0.0)
                > 0.0;
            continue;
        }
        if line_type != Some("message") {
            continue;
        }
        let message = match &value.message {
            Some(PiMessageValue::Object(message)) => message,
            _ => continue,
        };
        let role = value_str(&message.role);
        if role == Some("user") {
            previous_was_user = true;
            continue;
        }
        if role != Some("assistant") {
            continue;
        }
        let usage = match &message.usage {
            Some(PiUsageValue::Object(usage)) => Some(usage),
            _ => None,
        };
        let model = message.model.as_ref().and_then(as_string);
        let id = value.id.as_ref().and_then(as_string);
        let input = usage.and_then(|u| usage_number(&u.input));
        let output = usage.and_then(|u| usage_number(&u.output));
        let cache_read = usage.and_then(|u| usage_number(&u.cache_read));
        let cache_write = usage.and_then(|u| usage_number(&u.cache_write));
        let reasoning = usage
            .and_then(|u| usage_number(&u.reasoning))
            .unwrap_or(0.0);
        let cache_write1h = usage
            .and_then(|u| usage_number(&u.cache_write1h))
            .map(|n| n.max(0.0) as u64);

        let (model, id, input, output, cache_read, cache_write) =
            match (model, id, input, output, cache_read, cache_write) {
                (Some(m), Some(i), Some(inp), Some(out), Some(cr), Some(cw)) => {
                    (m, i, inp, out, cr, cw)
                }
                _ => {
                    malformed_usage.push(format!("{file}:{}", line_index + 1));
                    previous_was_user = false;
                    continue;
                }
            };
        let turn = previous_was_user;
        let event = UsageEvent {
            harness: harness.to_owned(),
            timestamp: value
                .timestamp
                .as_ref()
                .and_then(as_string)
                .unwrap_or_else(|| file_mtime_iso(file)),
            session_id: session_id.clone().unwrap_or_else(|| file.to_owned()),
            message_id: id,
            turn,
            subagent,
            model,
            tokens: TokenCounts {
                input: input.max(0.0) as u64,
                output: output.max(0.0) as u64,
                cache_read: cache_read.max(0.0) as u64,
                cache_write: cache_write.max(0.0) as u64,
                cache_write1h,
                reasoning: reasoning.max(0.0) as u64,
            },
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        };
        previous_was_user = false;
        events.push(event);
    }
    for location in malformed_usage {
        skipped.push(location.clone());
        warnings.push(ReaderWarning {
            message: format!("skipping malformed {harness} usage {location}\n"),
        });
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::shared::{scratch_dir, test_home};
    use std::fs;

    #[test]
    fn kimchi_default_root_is_its_own_harness_dir_not_pi() {
        let roots = kimchi_sessions_roots(None, &test_home());
        assert_eq!(
            roots,
            vec![test_home().join(".config/kimchi/harness/sessions")]
        );
        assert!(!roots.contains(&pi_sessions_root(None, &test_home())));
        assert_eq!(
            kimchi_sessions_roots(Some("/custom/agent"), &test_home()),
            vec![PathBuf::from("/custom/agent/sessions")]
        );
    }

    #[test]
    fn gajae_coding_agent_dir_appends_sessions() {
        let roots = gajae_sessions_roots(Some("/custom/agent"), None, None, &test_home());
        assert_eq!(roots, vec![PathBuf::from("/custom/agent").join("sessions")]);
    }

    #[test]
    fn gajae_config_dir_appends_agent_sessions() {
        let roots = gajae_sessions_roots(None, Some("/custom/gjc"), None, &test_home());
        assert_eq!(
            roots,
            vec![PathBuf::from("/custom/gjc").join("agent").join("sessions")]
        );
    }

    #[test]
    fn gajae_coding_agent_dir_wins_over_config_dir() {
        let roots = gajae_sessions_roots(Some("/agent"), Some("/gjc"), None, &test_home());
        assert_eq!(roots, vec![PathBuf::from("/agent").join("sessions")]);
    }

    #[test]
    fn gajae_default_home_and_xdg_state() {
        let roots = gajae_sessions_roots(None, None, Some("/xdg/state"), &test_home());
        assert_eq!(
            roots,
            vec![
                test_home().join(".gjc").join("agent").join("sessions"),
                PathBuf::from("/xdg/state")
                    .join("gjc")
                    .join("agent")
                    .join("sessions"),
            ]
        );
    }

    #[test]
    fn gajae_default_home_only_without_xdg() {
        let roots = gajae_sessions_roots(None, None, None, &test_home());
        assert_eq!(
            roots,
            vec![test_home().join(".gjc").join("agent").join("sessions")]
        );
    }

    #[test]
    fn gajae_empty_overrides_fall_through_to_default() {
        let roots = gajae_sessions_roots(Some(""), Some(""), Some(""), &test_home());
        assert_eq!(
            roots,
            vec![test_home().join(".gjc").join("agent").join("sessions")]
        );
    }

    fn write_session(dir: &Path, file: &str, session_id: &str, message_id: &str) {
        fs::create_dir_all(dir).unwrap();
        let lines = [
            format!("{{\"type\":\"session\",\"id\":\"{session_id}\"}}"),
            "{\"type\":\"message\",\"message\":{\"role\":\"user\"}}".to_owned(),
            format!(
                "{{\"type\":\"message\",\"id\":\"{message_id}\",\"timestamp\":\"2026-08-01T10:00:00.000Z\",\"message\":{{\"role\":\"assistant\",\"model\":\"gpt-5\",\"usage\":{{\"input\":8,\"output\":3,\"cacheRead\":5,\"cacheWrite\":7}}}}}}"
            ),
        ];
        fs::write(dir.join(file), lines.join("\n")).unwrap();
    }

    #[test]
    fn kimchi_usage_reasoning_reaches_the_event() {
        let home = scratch_dir("kimchi-reasoning");
        let dir = home.join(".config/kimchi/harness/sessions");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("s.jsonl"),
            concat!(
                "{\"type\":\"session\",\"id\":\"s-1\"}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"user\"}}\n",
                "{\"type\":\"message\",\"id\":\"m-1\",\"timestamp\":\"2026-11-01T22:22:33.000Z\",",
                "\"message\":{\"role\":\"assistant\",\"model\":\"qwen\",\"usage\":{\"input\":17472,",
                "\"output\":16,\"cacheRead\":3,\"cacheWrite\":0,\"cacheWrite1h\":2,\"reasoning\":5,\"totalTokens\":17491,",
                "\"cost\":{\"input\":0,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"total\":0}}}}\n"
            ),
        )
        .unwrap();
        let result = KimchiReader.read(&ReaderContext::new(&*home));
        let tokens = &result.events[0].tokens;
        assert_eq!(
            (
                tokens.input,
                tokens.output,
                tokens.cache_read,
                tokens.reasoning,
                tokens.cache_write1h
            ),
            (17472, 16, 3, 5, Some(2))
        );
    }

    #[test]
    fn many_files_keep_directory_order_and_dedup_across_chunks() {
        use std::io::Write;
        let home = scratch_dir("pi-many");
        let dir = pi_sessions_root(None, &home);
        // File i + 32 mirrors file i, so the two are in different chunks
        // whenever there is more than one thread.
        for i in 0..64 {
            write_session(
                &dir,
                &format!("f{i:02}.jsonl"),
                &format!("s{:02}", i % 32),
                "m",
            );
            fs::OpenOptions::new()
                .append(true)
                .open(dir.join(format!("f{i:02}.jsonl")))
                .unwrap()
                .write_all(b"\nnot json")
                .unwrap();
        }
        let result = PiReader.read(&ReaderContext::new(&*home));
        let sessions: Vec<String> = result.events.iter().map(|e| e.session_id.clone()).collect();
        let expected: Vec<String> = (0..32).map(|i| format!("s{i:02}")).collect();
        assert_eq!(sessions, expected);
        let files = list_files(&dir, |name| name.ends_with(".jsonl"));
        let skipped: Vec<String> = files.iter().map(|f| format!("{f}:4")).collect();
        assert_eq!(result.skipped, skipped);
    }

    #[test]
    fn dedup_mirrored_session_across_roots_and_keeps_distinct_session() {
        let base = scratch_dir("dedup");
        let home_root = base.join("home");
        let xdg_root = base.join("xdg");
        let home_sessions = home_root.join(".gjc").join("agent").join("sessions");
        let xdg_sessions = xdg_root.join("gjc").join("agent").join("sessions");
        // Same session (same session id + message id + content) mirrored under
        // both default candidate roots must be counted once.
        write_session(&home_sessions, "s1.jsonl", "session-1", "msg-1");
        write_session(&xdg_sessions, "s1.jsonl", "session-1", "msg-1");
        // A distinct session that reuses the same message id must survive.
        write_session(&home_sessions, "s2.jsonl", "session-2", "msg-1");

        let ctx = ReaderContext::new(&home_root)
            .with_env("XDG_STATE_HOME", xdg_root.to_string_lossy().to_string());
        let result = GajaeReader.read(&ctx);

        assert_eq!(result.events.len(), 2, "one mirrored + one distinct event");
        let mut sessions: Vec<&str> = result
            .events
            .iter()
            .map(|e| e.session_id.as_str())
            .collect();
        sessions.sort_unstable();
        assert_eq!(sessions, vec!["session-1", "session-2"]);
    }
}
