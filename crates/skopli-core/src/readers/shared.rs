use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::thread::{Builder, Scope, ScopedJoinHandle};

use serde_json::Value;
use walkdir::WalkDir;

pub use crate::time::date_parse_ms;
use crate::time::to_iso_string;
use crate::types::UsageEvent;

/// Visitor methods for a deserialization enum whose non-object representation
/// consumes the value without materializing it. Expanded inside `Visitor<'de>`
/// implementations, where the `'de` lifetime is in scope.
macro_rules! non_object_methods {
    ($other:expr) => {
        fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
            Ok($other)
        }
    };
}

pub(crate) use non_object_methods;

/// A warning surfaced while reading; the caller decides how to present it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderWarning {
    pub message: String,
}

/// Result of running a reader: the parsed events, the paths or locations that
/// were skipped, and the warnings emitted.
#[derive(Debug, Clone, Default)]
pub struct ReaderResult {
    pub events: Vec<UsageEvent>,
    pub skipped: Vec<String>,
    pub warnings: Vec<ReaderWarning>,
}

/// Recursively list files under `dir` whose file name matches `predicate`,
/// sorted by the full path string with native separators. Unreadable
/// directories are ignored.
pub fn list_files(dir: &Path, predicate: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out: Vec<String> = WalkDir::new(dir)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter(|e| e.file_name().to_str().map(&predicate).unwrap_or(false))
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// Map `items` as at most `available_parallelism` contiguous chunks, each on a
/// scoped thread, and return the results in chunk order.
pub fn map_chunks<T: Sync, R: Send>(items: &[T], map: impl Fn(&[T]) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let map = &map;
    map_chunks_with(items, threads, map, |scope, chunk| {
        Builder::new().spawn_scoped(scope, move || map(chunk))
    })
}

/// Read `items` with `read` on [`map_chunks`] threads into one result, in item
/// order.
pub fn read_chunked<T: Sync>(
    items: &[T],
    read: impl Fn(&T, &mut Vec<String>, &mut Vec<ReaderWarning>) -> Vec<UsageEvent> + Sync,
) -> ReaderResult {
    let parts = map_chunks(items, |chunk| {
        let mut part = ReaderResult::default();
        for item in chunk {
            let events = read(item, &mut part.skipped, &mut part.warnings);
            part.events.extend(events);
        }
        part
    });
    let mut out = ReaderResult::default();
    for part in parts {
        out.events.extend(part.events);
        out.skipped.extend(part.skipped);
        out.warnings.extend(part.warnings);
    }
    out
}

/// Read file paths with per-file persistent caching and the same deterministic
/// chunk merge order as [`read_chunked`]. The `namespace` must identify the
/// parser whose output is cached; parsers may share files only when their wire
/// output is identical.
pub fn read_files_chunked_cached(
    items: &[String],
    namespace: &str,
    cache_dir: Option<&std::path::Path>,
    read: impl Fn(&str, &mut Vec<String>, &mut Vec<ReaderWarning>) -> Vec<UsageEvent> + Sync,
) -> ReaderResult {
    let parts = map_chunks(items, |chunk| {
        let mut part = ReaderResult::default();
        for file in chunk {
            let file_result =
                super::cache::read_source_file_with_cache(file, namespace, cache_dir, || {
                    let mut result = ReaderResult::default();
                    result.events = read(file, &mut result.skipped, &mut result.warnings);
                    result
                });
            part.events.extend(file_result.events);
            part.skipped.extend(file_result.skipped);
            part.warnings.extend(file_result.warnings);
        }
        part
    });
    let mut out = ReaderResult::default();
    for part in parts {
        out.events.extend(part.events);
        out.skipped.extend(part.skipped);
        out.warnings.extend(part.warnings);
    }
    out
}

/// Streaming newline splitter that returns borrowed line bytes without copying
/// each record into a fresh string. The buffer is compacted only when more
/// input is needed, so ordinary lines are read once and scanned in place.
pub struct ByteLines<R: io::Read> {
    reader: R,
    buffer: Vec<u8>,
    start: usize,
    scanned: usize,
    end: usize,
    eof: bool,
}

impl<R: io::Read> ByteLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: vec![0; 64 * 1024],
            start: 0,
            scanned: 0,
            end: 0,
            eof: false,
        }
    }

    /// Return the next line, including its newline except at unterminated EOF.
    pub fn next_line(&mut self) -> io::Result<Option<&[u8]>> {
        let line_end = loop {
            if let Some(newline) = memchr::memchr(b'\n', &self.buffer[self.scanned..self.end]) {
                break self.scanned + newline + 1;
            }
            self.scanned = self.end;
            if self.eof {
                if self.start == self.end {
                    return Ok(None);
                }
                break self.end;
            }
            self.fill()?;
        };
        let line = &self.buffer[self.start..line_end];
        self.start = line_end;
        self.scanned = line_end;
        Ok(Some(line))
    }

    fn fill(&mut self) -> io::Result<()> {
        if self.start > 0 {
            self.buffer.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.scanned -= self.start;
            self.start = 0;
        }
        if self.end == self.buffer.len() {
            self.buffer.resize(self.buffer.len() * 2, 0);
        }
        loop {
            match self.reader.read(&mut self.buffer[self.end..]) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(());
                }
                Ok(read) => {
                    self.end += read;
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// [`map_chunks`] with the thread count and spawner injected. A chunk whose
/// thread fails to spawn is mapped on the calling thread instead.
fn map_chunks_with<'env, T: Sync, R: Send>(
    items: &'env [T],
    threads: usize,
    map: &impl Fn(&'env [T]) -> R,
    spawn: impl for<'scope> Fn(
        &'scope Scope<'scope, 'env>,
        &'env [T],
    ) -> io::Result<ScopedJoinHandle<'scope, R>>,
) -> Vec<R> {
    if items.is_empty() {
        return Vec::new();
    }
    std::thread::scope(|scope| {
        let count = threads.min(items.len()).max(1);
        let base = items.len() / count;
        let extra = items.len() % count;
        let mut start = 0usize;
        let mut handles = Vec::with_capacity(count);
        for index in 0..count {
            let len = base + usize::from(index < extra);
            let chunk = &items[start..start + len];
            start += len;
            handles.push((chunk, spawn(scope, chunk)));
        }
        handles
            .into_iter()
            .map(|(chunk, handle)| match handle {
                Ok(h) => h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)),
                Err(_) => map(chunk),
            })
            .collect()
    })
}

/// True when `path` is an existing directory.
pub fn dir_exists(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// True when `value` is a JSON object (not array, not null).
pub fn is_record(value: &Value) -> bool {
    value.is_object()
}

/// The finite number value, or `None` for NaN, infinities and non-numbers.
pub fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

/// The string value, or `None`.
pub fn as_string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// A JSON scalar as text: a string as is, a number or bool stringified, else
/// empty. Used for row ids that a store may hold as any scalar type.
pub fn scalar_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// A number as JSON text: integers without a fractional part, anything else in
/// Rust's shortest round-trip form. Integral values at or beyond 2^63 saturate
/// to `i64::MAX`; token counts and ledger ids stay far below that.
pub fn number_text(n: f64) -> String {
    if n.fract() == 0.0 && n.is_finite() {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// A finite number, else 0.
pub fn as_number(value: &Value) -> f64 {
    finite_number(value).unwrap_or(0.0)
}

pub const MAX_READER_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Read a regular file with a hard byte cap. Symlinks, devices, FIFOs, and
/// oversized files are rejected before their contents are consumed.
pub fn read_regular_file(path: &str, limit: u64) -> Option<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// Read a bounded regular file as UTF-8.
pub fn read_text_file(path: &str, limit: u64) -> Option<String> {
    String::from_utf8(read_regular_file(path, limit)?).ok()
}

/// Read and parse a JSON file; `None` when the file is unreadable or malformed.
pub fn read_json(path: &str) -> Option<Value> {
    let content = read_text_file(path, MAX_READER_FILE_BYTES)?;
    serde_json::from_str::<Value>(&content).ok()
}

/// The epoch unit for [`epoch_to_iso_unit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochUnit {
    /// The number is epoch milliseconds.
    Ms,
    /// The number is epoch seconds.
    Sec,
    /// `>= 1e12` -> millis, smaller positive -> seconds.
    Auto,
}

/// Parse a value as an epoch (auto unit) and format it as an ISO string, or
/// `None`. Convenience for `epoch_to_iso_unit(value, EpochUnit::Auto)`.
pub fn epoch_to_iso(value: &Value) -> Option<String> {
    epoch_to_iso_unit(value, EpochUnit::Auto)
}

/// Parse a value as an epoch and format it as an ISO string, or `None`.
/// Non-finite or `<= 0` -> `None`; the `unit` selects the seconds/millis scale
/// (`Auto`: values `>= 1e12` are millis, smaller positive values are seconds).
/// Epochs outside the ECMA-262 time value range map to `None`.
pub fn epoch_to_iso_unit(value: &Value, unit: EpochUnit) -> Option<String> {
    let numeric = finite_number(value)?;
    if numeric <= 0.0 {
        return None;
    }
    let ms = match unit {
        EpochUnit::Ms => numeric,
        EpochUnit::Sec => numeric * 1000.0,
        EpochUnit::Auto => {
            if numeric >= 1e12 {
                numeric
            } else {
                numeric * 1000.0
            }
        }
    };
    to_iso_string(ms.trunc() as i64)
}

/// Resolve a timestamp that may arrive as an ISO/RFC-3339 string, a numeric
/// string, or a number, to an ISO string:
/// - a number -> `epoch_to_iso` (auto unit);
/// - a numeric string (`^-?\d+(\.\d+)?$`) -> its numeric value via auto epoch;
/// - any other string -> parsed as an ISO date-time (a bare datetime without a
///   timezone is read as UTC), else `None`;
/// - a non-string, non-number, or empty/whitespace string -> `None`.
pub fn parse_timestamp_to_iso(value: &Value) -> Option<String> {
    if value.is_number() {
        return epoch_to_iso(value);
    }
    let raw = value.as_str()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_numeric_literal(trimmed) {
        let numeric: f64 = trimmed.parse().ok()?;
        if !numeric.is_finite() {
            return None;
        }
        return epoch_to_iso(&Value::from(numeric));
    }
    reparse_iso(trimmed)
}

/// True when `s` is an integer or decimal literal with an optional leading
/// minus (`^-?\d+(\.\d+)?$`).
fn is_numeric_literal(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    if bytes.first() == Some(&b'-') {
        i = 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == int_start {
        return false;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    i == bytes.len()
}

/// Re-serialize an ECMA-262 Date Time String Format timestamp as
/// `YYYY-MM-DDTHH:mm:ss.sssZ`, or `None` when [`date_parse_ms`] rejects it.
pub fn reparse_iso(input: &str) -> Option<String> {
    to_iso_string(date_parse_ms(input)?)
}

/// The file's mtime as an ISO string, or the epoch when unavailable.
pub fn file_mtime_iso(file: &str) -> String {
    let epoch_ms = fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    to_iso_string(epoch_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

/// The last path component of a slash- or backslash-separated path.
pub fn basename(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .rsplit('/')
        .next()
        .unwrap_or(&normalized)
        .to_owned()
}

/// The file name without its final extension; a leading dot is not an extension.
pub fn file_stem_name(path: &str) -> String {
    let name = basename(path);
    match name.rfind('.') {
        Some(0) | None => name,
        Some(idx) => name[..idx].to_owned(),
    }
}

/// The directory part of a slash- or backslash-separated path, without the
/// trailing separator. Empty when the path has no directory part.
pub fn dirname(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    match normalized.rfind('/') {
        Some(i) => normalized[..i].to_owned(),
        None => String::new(),
    }
}

/// A token cell the producer always writes. `None` (malformed) when absent,
/// `null`, or not a non-negative finite number.
pub fn required_cell(value: Option<&Value>) -> Option<u64> {
    match value {
        None | Some(Value::Null) => None,
        Some(v) => finite_number(v).filter(|n| *n >= 0.0).map(|n| n as u64),
    }
}

/// A token cell the producer may omit. Absent or `null` is `0`; a populated
/// cell that is not a non-negative finite number is malformed (`None`).
pub fn optional_cell(value: Option<&Value>) -> Option<u64> {
    match value {
        None | Some(Value::Null) => Some(0),
        Some(v) => finite_number(v).filter(|n| *n >= 0.0).map(|n| n as u64),
    }
}

/// The parent directory's name.
pub fn parent_dir_name(path: &str) -> String {
    basename(&dirname(path))
}

/// A dedup-key function for `scan_jsonl`: maps a parsed value to an optional
/// key; `None` means "never dedup this value".
pub type DedupKey<'a, T> = &'a dyn Fn(&T) -> Option<String>;

/// Options for a JSONL scan across many files.
pub struct ScanJsonl<'a, T> {
    pub files: &'a [String],
    pub parse: &'a mut dyn FnMut(&JsonlLine, &str) -> Option<T>,
    pub dedup_key: Option<DedupKey<'a, T>>,
}

/// Scan JSONL files, parsing each line and optionally deduping. Malformed lines
/// / unreadable files are recorded through `read_jsonl_lines` into `skipped` +
/// `warnings`.
pub fn scan_jsonl<T>(
    opts: ScanJsonl<'_, T>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Vec<T> {
    let mut values = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for file in opts.files {
        let lines = match read_jsonl_lines(file, skipped, warnings) {
            Some(l) => l,
            None => continue,
        };
        for line in &lines {
            let value = match (opts.parse)(line, file) {
                Some(v) => v,
                None => continue,
            };
            if let Some(dedup) = opts.dedup_key
                && let Some(key) = dedup(&value)
            {
                if seen.contains(&key) {
                    continue;
                }
                seen.insert(key);
            }
            values.push(value);
        }
    }
    values
}

/// Normalize a workspace path string.
pub fn normalize_workspace(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    let forward = raw.trim().replace('\\', "/");
    if forward.is_empty() {
        return None;
    }
    let unc = forward.starts_with("//") && !forward.starts_with("///");
    let prefix = if unc {
        "//"
    } else if forward.starts_with('/') {
        "/"
    } else {
        ""
    };
    let after_prefix = &forward[prefix.len()..];
    let after_leading = after_prefix.trim_start_matches('/');
    let body = collapse_slashes(after_leading);

    let drive_only = is_drive_only(&body);
    let trimmed = if drive_only {
        body.strip_suffix('/').unwrap_or(&body).to_owned()
    } else {
        body.trim_end_matches('/').to_owned()
    };
    let path = if drive_only {
        format!("{prefix}{trimmed}/")
    } else {
        format!("{prefix}{trimmed}")
    };
    let normalized = if unc || is_drive_prefixed(&body) {
        path.to_lowercase()
    } else {
        path
    };
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn collapse_slashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for c in s.chars() {
        if c == '/' {
            if !prev_slash {
                out.push(c);
            }
            prev_slash = true;
        } else {
            out.push(c);
            prev_slash = false;
        }
    }
    out
}

/// True for a bare drive (`C:` or `C:/`).
fn is_drive_only(body: &str) -> bool {
    let b = body.as_bytes();
    match b.len() {
        2 => b[0].is_ascii_alphabetic() && b[1] == b':',
        3 => b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/',
        _ => false,
    }
}

/// True when `body` starts with a drive letter and colon.
fn is_drive_prefixed(body: &str) -> bool {
    let b = body.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// A single parsed JSONL line: the 0-based line index and its JSON value.
pub struct JsonlLine {
    pub index: usize,
    pub value: Value,
}

/// Read a JSONL file into parsed lines:
/// - splits on "\n", trims each line, skips empty lines;
/// - malformed JSON lines are warned + pushed to `skipped` as `file:index+1`;
/// - an unreadable file warns + pushes the file path to `skipped`, returns None.
pub fn read_jsonl_lines(
    file: &str,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<ReaderWarning>,
) -> Option<Vec<JsonlLine>> {
    let content = match fs::read_to_string(file) {
        Ok(c) => c,
        Err(_) => {
            warnings.push(ReaderWarning {
                message: format!("skipping unreadable file {file}\n"),
            });
            skipped.push(file.to_owned());
            return None;
        }
    };
    let mut out = Vec::new();
    for (i, raw) in content.split('\n').enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(value) => out.push(JsonlLine { index: i, value }),
            Err(_) => {
                let loc = format!("{file}:{}", i + 1);
                warnings.push(ReaderWarning {
                    message: format!("skipping malformed line {loc}\n"),
                });
                skipped.push(loc);
            }
        }
    }
    Some(out)
}

/// A fixed fake home for root-resolution tests.
#[cfg(test)]
pub(crate) fn test_home() -> std::path::PathBuf {
    std::path::PathBuf::from("/home/u")
}

/// A fresh per-test scratch directory under the system temp dir, removed on drop.
#[cfg(test)]
pub(crate) struct ScratchDir(std::path::PathBuf);

#[cfg(test)]
impl std::ops::Deref for ScratchDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn scratch_dir(tag: &str) -> ScratchDir {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("skopli-{tag}-{}-{n}", std::process::id()));
    // A killed earlier run with a recycled pid can have left this path behind.
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    ScratchDir(dir)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::{Builder, io, map_chunks_with, reparse_iso};

    #[test]
    fn chunks_without_a_thread_are_mapped_inline_in_order() {
        let items: Vec<u32> = (0..8).collect();
        let double = |chunk: &[u32]| chunk.iter().map(|i| i * 2).collect::<Vec<_>>();
        let expected = [0, 2, 4, 6, 8, 10, 12, 14];
        let none = map_chunks_with(&items, 4, &double, |_, _| {
            Err(io::Error::other("no threads"))
        });
        assert_eq!(none.concat(), expected);
        let spawn = Cell::new(false);
        let mixed = map_chunks_with(&items, 4, &double, |scope, chunk| {
            spawn.set(!spawn.get());
            if spawn.get() {
                Builder::new().spawn_scoped(scope, move || double(chunk))
            } else {
                Err(io::Error::other("no threads"))
            }
        });
        assert_eq!(mixed.concat(), expected);
    }

    #[test]
    fn uneven_chunks_use_every_available_thread_in_order() {
        let items: Vec<u32> = (0..9).collect();
        let lengths = std::cell::RefCell::new(Vec::new());
        let out = map_chunks_with(
            &items,
            8,
            &|chunk: &[u32]| {
                lengths.borrow_mut().push(chunk.len());
                chunk.to_vec()
            },
            |_, _| Err(io::Error::other("no threads")),
        );
        assert_eq!(out.concat(), items);
        assert_eq!(lengths.into_inner(), vec![2, 1, 1, 1, 1, 1, 1, 1]);
        assert!(
            map_chunks_with(&Vec::<u32>::new(), 8, &|_| 1, |_, _| {
                Err(io::Error::other("no threads"))
            })
            .is_empty()
        );
    }

    #[test]
    fn a_panicking_chunk_thread_reraises_its_panic() {
        let items: Vec<u32> = (0..8).collect();
        let len = |chunk: &[u32]| {
            if chunk.contains(&5) {
                std::panic::panic_any(5_u32);
            }
            chunk.len()
        };
        let result = std::panic::catch_unwind(|| {
            map_chunks_with(&items, 4, &len, |scope, chunk| {
                Builder::new().spawn_scoped(scope, move || len(chunk))
            })
        });
        assert_eq!(result.unwrap_err().downcast_ref::<u32>(), Some(&5));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_read_as_regular_files() {
        let dir = super::scratch_dir("bounded-read");
        let link = dir.join("api_conversation_history.json");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        assert!(super::read_regular_file(&link.to_string_lossy(), 1024).is_none());
    }

    #[test]
    fn scratch_dirs_are_distinct_and_removed_on_drop() {
        let a = super::scratch_dir("t");
        let b = super::scratch_dir("t");
        assert_ne!(&*a, &*b);
        let path = a.to_path_buf();
        drop(a);
        assert!(!path.exists());
        assert!(b.exists());
    }

    #[test]
    fn fractional_seconds_are_truncated_to_milliseconds() {
        let cases = [
            ("2026-10-18T18:30:27.9995Z", "2026-10-18T18:30:27.999Z"),
            ("2026-10-18T18:30:27.1235Z", "2026-10-18T18:30:27.123Z"),
            ("2026-10-18T18:30:27.123456789Z", "2026-10-18T18:30:27.123Z"),
            ("2026-10-18T18:30:27.5Z", "2026-10-18T18:30:27.500Z"),
            ("2026-10-18T18:30:27.12+01:00", "2026-10-18T17:30:27.120Z"),
        ];
        for (input, expected) in cases {
            assert_eq!(reparse_iso(input).as_deref(), Some(expected), "{input}");
        }
        assert_eq!(reparse_iso("2026-10-18T18:30:27.Z"), None);
    }
}
