//! Persistent whole-harness read cache with source-tree metadata invalidation.
//!
//! The cache is opt-in. A warm hit validates every file and directory currently
//! visible under the reader's declared roots using path, kind, length,
//! modification/change metadata, permissions, and bounded content samples.
//! Equality is deliberately conservative: unrelated files inside a source root
//! can invalidate a harness, while files outside the declared roots are never
//! part of that harness's input contract. Artifact retention is bounded by
//! periodic sweeps; oldest-written artifacts are evicted after writes cross
//! the size limit.

use std::fs;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::ser::{SerializeSeq, SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use super::reader::{Reader, ReaderContext};
use super::shared::{ReaderResult, ReaderWarning, map_chunks};
use crate::types::UsageEvent;

// Bump when any cache artifact layout or fingerprint semantics change.
const CACHE_FORMAT_VERSION: u32 = 7;
// Bump when any cached reader's output semantics change without a package version change.
const PARSER_GENERATION: u32 = 1;
const CACHE_DIR_NAME: &str = "usage-v1";
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const TARGET_CACHE_BYTES: u64 = 192 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileSample {
    offset: u64,
    len: u64,
    sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FingerprintEntry {
    path: String,
    kind: u8,
    len: u64,
    modified_ns: u64,
    changed_ns: u64,
    mode: u32,
    samples: Vec<FileSample>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SourceFingerprint {
    entries: Vec<FingerprintEntry>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CachedTokenCounts {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write1h: Option<u64>,
    reasoning: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CachedUsageEvent {
    harness: String,
    timestamp: String,
    session_id: String,
    message_id: String,
    turn: bool,
    subagent: bool,
    model: String,
    tokens: CachedTokenCounts,
    calls: Option<u64>,
    cost_usd: Option<f64>,
    workspace: Option<String>,
    title: Option<String>,
}

pub(crate) fn cached_event(event: &UsageEvent) -> CachedUsageEvent {
    CachedUsageEvent {
        harness: event.harness.clone(),
        timestamp: event.timestamp.clone(),
        session_id: event.session_id.clone(),
        message_id: event.message_id.clone(),
        turn: event.turn,
        subagent: event.subagent,
        model: event.model.clone(),
        tokens: CachedTokenCounts {
            input: event.tokens.input,
            output: event.tokens.output,
            cache_read: event.tokens.cache_read,
            cache_write: event.tokens.cache_write,
            cache_write1h: event.tokens.cache_write1h,
            reasoning: event.tokens.reasoning,
        },
        calls: event.calls,
        cost_usd: event.cost_usd,
        workspace: event.workspace.clone(),
        title: event.title.clone(),
    }
}

pub(crate) fn uncached_event(event: CachedUsageEvent) -> UsageEvent {
    UsageEvent {
        harness: event.harness,
        timestamp: event.timestamp,
        session_id: event.session_id,
        message_id: event.message_id,
        turn: event.turn,
        subagent: event.subagent,
        model: event.model,
        tokens: crate::types::TokenCounts {
            input: event.tokens.input,
            output: event.tokens.output,
            cache_read: event.tokens.cache_read,
            cache_write: event.tokens.cache_write,
            cache_write1h: event.tokens.cache_write1h,
            reasoning: event.tokens.reasoning,
        },
        calls: event.calls,
        cost_usd: event.cost_usd,
        workspace: event.workspace,
        title: event.title,
    }
}

pub(crate) fn cached_events(events: &[UsageEvent]) -> Vec<CachedUsageEvent> {
    events.iter().map(cached_event).collect()
}

pub(crate) fn uncached_events(events: Vec<CachedUsageEvent>) -> Vec<UsageEvent> {
    events.into_iter().map(uncached_event).collect()
}

struct TokenCountsRef<'a>(&'a crate::types::TokenCounts);

impl Serialize for TokenCountsRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_struct("CachedTokenCounts", 6)?;
        out.serialize_field("input", &self.0.input)?;
        out.serialize_field("output", &self.0.output)?;
        out.serialize_field("cache_read", &self.0.cache_read)?;
        out.serialize_field("cache_write", &self.0.cache_write)?;
        out.serialize_field("cache_write1h", &self.0.cache_write1h)?;
        out.serialize_field("reasoning", &self.0.reasoning)?;
        out.end()
    }
}

struct UsageEventRef<'a>(&'a UsageEvent);

impl Serialize for UsageEventRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let event = self.0;
        let mut out = serializer.serialize_struct("CachedUsageEvent", 12)?;
        out.serialize_field("harness", &event.harness)?;
        out.serialize_field("timestamp", &event.timestamp)?;
        out.serialize_field("session_id", &event.session_id)?;
        out.serialize_field("message_id", &event.message_id)?;
        out.serialize_field("turn", &event.turn)?;
        out.serialize_field("subagent", &event.subagent)?;
        out.serialize_field("model", &event.model)?;
        out.serialize_field("tokens", &TokenCountsRef(&event.tokens))?;
        out.serialize_field("calls", &event.calls)?;
        out.serialize_field("cost_usd", &event.cost_usd)?;
        out.serialize_field("workspace", &event.workspace)?;
        out.serialize_field("title", &event.title)?;
        out.end()
    }
}

struct UsageEventsRef<'a>(&'a [UsageEvent]);

impl Serialize for UsageEventsRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_seq(Some(self.0.len()))?;
        for event in self.0 {
            out.serialize_element(&UsageEventRef(event))?;
        }
        out.end()
    }
}

struct StringsRef<'a>(&'a [String]);

impl Serialize for StringsRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_seq(Some(self.0.len()))?;
        for value in self.0 {
            out.serialize_element(value)?;
        }
        out.end()
    }
}

struct WarningsRef<'a>(&'a [ReaderWarning]);

impl Serialize for WarningsRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_seq(Some(self.0.len()))?;
        for warning in self.0 {
            out.serialize_element(&warning.message)?;
        }
        out.end()
    }
}

struct CachedResultPayloadRef<'a> {
    result: &'a ReaderResult,
}

impl Serialize for CachedResultPayloadRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_struct("CachedResultPayload", 3)?;
        out.serialize_field("events", &UsageEventsRef(&self.result.events))?;
        out.serialize_field("skipped", &StringsRef(&self.result.skipped))?;
        out.serialize_field("warnings", &WarningsRef(&self.result.warnings))?;
        out.end()
    }
}

#[derive(Serialize, Deserialize)]
struct CachedHarnessPayload {
    events: Vec<CachedUsageEvent>,
    skipped: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct CachedHarness {
    identity: String,
    fingerprint: SourceFingerprint,
    payload: Vec<u8>,
    payload_hash: [u8; 16],
}

#[derive(Serialize)]
struct CachedHarnessRef<'a> {
    identity: &'a str,
    fingerprint: &'a SourceFingerprint,
    payload: &'a [u8],
    payload_hash: [u8; 16],
}

/// Expand SQLite database paths with the journal/WAL sidecars that can change
/// the bytes SQLite reads without changing the main database file.
pub fn sqlite_source_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(paths.len() * 4);
    for path in paths {
        out.push(path.clone());
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            out.push(PathBuf::from(sidecar));
        }
    }
    out
}

fn modified_ns(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| {
            duration.as_secs().saturating_mul(1_000_000_000) + u64::from(duration.subsec_nanos())
        })
        .unwrap_or(0)
}

fn changed_ns(metadata: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.ctime().max(0) as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.ctime_nsec().max(0) as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

fn metadata_mode(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mode()
    }
    #[cfg(not(unix))]
    {
        u32::from(metadata.permissions().readonly())
    }
}

fn file_samples(path: &Path, len: u64) -> Vec<FileSample> {
    const SAMPLE_LEN: u64 = 8192;
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    if len == 0 {
        return vec![FileSample {
            offset: 0,
            len: 0,
            sha256: sha256(&[]),
        }];
    }
    let mut offsets = vec![0, len / 2, len.saturating_sub(SAMPLE_LEN)];
    offsets.sort_unstable();
    offsets.dedup();
    let mut samples = Vec::with_capacity(offsets.len());
    for offset in offsets {
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let want = SAMPLE_LEN.min(len.saturating_sub(offset)) as usize;
        let mut bytes = vec![0; want];
        if file.read_exact(&mut bytes).is_err() {
            continue;
        }
        use sha2::Digest;
        samples.push(FileSample {
            offset,
            len: want as u64,
            sha256: sha2::Sha256::digest(&bytes).into(),
        });
    }
    samples
}

fn metadata_entry(path: &Path, kind: u8, metadata: &fs::Metadata) -> FingerprintEntry {
    FingerprintEntry {
        path: path_key(path),
        kind,
        len: if metadata.is_file() {
            metadata.len()
        } else {
            0
        },
        modified_ns: modified_ns(metadata),
        changed_ns: changed_ns(metadata),
        mode: metadata_mode(metadata),
        samples: if metadata.is_file() {
            file_samples(path, metadata.len())
        } else {
            Vec::new()
        },
    }
}

fn metadata_entries(items: &[(PathBuf, u8, fs::Metadata)]) -> Vec<FingerprintEntry> {
    if items.len() < 8 {
        return items
            .iter()
            .map(|(path, kind, metadata)| metadata_entry(path, *kind, metadata))
            .collect();
    }
    map_chunks(items, |chunk| {
        chunk
            .iter()
            .map(|(path, kind, metadata)| metadata_entry(path, *kind, metadata))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect()
}

fn exact_file_fingerprint(roots: &[PathBuf]) -> Option<SourceFingerprint> {
    let mut items = Vec::with_capacity(roots.len());
    for root in roots {
        let metadata = fs::metadata(root).ok()?;
        if !metadata.is_file() && !metadata.file_type().is_symlink() {
            return None;
        }
        items.push((root, metadata));
    }
    let entries = if items.len() < 2 {
        items
            .iter()
            .map(|(path, metadata)| metadata_entry(path, 1, metadata))
            .collect()
    } else {
        map_chunks(&items, |chunk| {
            chunk
                .iter()
                .map(|(path, metadata)| metadata_entry(path, 1, metadata))
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect()
    };
    Some(SourceFingerprint { entries })
}

fn fingerprint_roots(roots: &[PathBuf]) -> SourceFingerprint {
    let mut entries = Vec::new();
    let mut roots = roots.to_vec();
    roots.sort();
    roots.dedup();
    if let Some(fingerprint) = exact_file_fingerprint(&roots) {
        return fingerprint;
    }
    for root in roots {
        let metadata = match fs::metadata(&root) {
            Ok(metadata) => metadata,
            Err(_) => {
                entries.push(FingerprintEntry {
                    path: path_key(&root),
                    kind: 0,
                    len: 0,
                    modified_ns: 0,
                    changed_ns: 0,
                    mode: 0,
                    samples: Vec::new(),
                });
                continue;
            }
        };
        if metadata.is_file() || metadata.file_type().is_symlink() {
            entries.push(metadata_entry(&root, 1, &metadata));
            continue;
        }
        if !metadata.is_dir() {
            entries.push(metadata_entry(&root, 3, &metadata));
            continue;
        }
        // Match list_files: a symlinked root is traversed, but nested links are
        // fingerprinted as links rather than recursively scanned as inputs.
        let mut walked = Vec::new();
        for entry in WalkDir::new(&root).sort_by_file_name() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            let kind = if metadata.is_dir() {
                2
            } else if metadata.is_file() {
                1
            } else {
                3
            };
            walked.push((entry.path().to_path_buf(), kind, metadata));
        }
        entries.extend(metadata_entries(&walked));
    }
    SourceFingerprint { entries }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

fn payload_hash(bytes: &[u8]) -> [u8; 16] {
    twox_hash::XxHash3_128::oneshot(bytes).to_le_bytes()
}

fn path_key(path: &Path) -> String {
    hex(path.as_os_str().as_encoded_bytes())
}

fn identity_for(harness: &str, roots: &[PathBuf]) -> String {
    let mut roots = roots.iter().map(|root| path_key(root)).collect::<Vec<_>>();
    roots.sort();
    roots.dedup();
    format!(
        "skopli-usage-cache\0{}\0{CACHE_FORMAT_VERSION}\0{PARSER_GENERATION}\0{harness}\0{}",
        env!("CARGO_PKG_VERSION"),
        roots.join("\0")
    )
}

fn cache_file(cache_dir: &Path, identity: &str) -> PathBuf {
    cache_dir
        .join(CACHE_DIR_NAME)
        .join(format!("{}.bin", hex(&sha256(identity.as_bytes()))))
}

/// Make a path absolute and normalize dot components, resolving the deepest
/// existing ancestor so symlinked parents participate in containment checks.
/// Nonexistent suffixes remain lexical because cache directories often do not
/// exist before their first write.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                out.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(std::path::Component::Normal(_))
                ) {
                    out.pop();
                }
            }
            std::path::Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn normalized_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let absolute = normalize_lexical(&absolute);
    if let Ok(canonical) = fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut missing = Vec::new();
    let mut base = absolute;
    while !base.exists() {
        let Some(name) = base.file_name().map(std::ffi::OsStr::to_os_string) else {
            break;
        };
        missing.push(name);
        if !base.pop() {
            break;
        }
    }
    let mut out = fs::canonicalize(&base).unwrap_or(base);
    for part in missing.iter().rev() {
        out.push(part);
    }
    normalize_lexical(&out)
}

fn cache_inside_roots(cache_dir: &Path, roots: &[PathBuf]) -> bool {
    let cache_dir = normalized_path(cache_dir);
    roots
        .iter()
        .any(|root| cache_dir.starts_with(normalized_path(root)))
}

fn envelope_file(path: &Path) -> PathBuf {
    path.with_extension("envelope")
}

fn write_atomic_with(path: &Path, write: impl FnOnce(&mut dyn Write) -> bool) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    static TMP_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(file) = options.open(&tmp) else {
        return false;
    };
    let mut writer = BufWriter::new(file);
    let written = write(&mut writer) && writer.flush().is_ok();
    drop(writer);
    if !written {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

#[cfg(test)]
fn write_bytes_atomic(path: &Path, bytes: &[u8]) {
    write_atomic_with(path, |file| file.write_all(bytes).is_ok());
}

fn write_serialized_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> bool {
    write_atomic_with(path, |file| bincode::serialize_into(file, value).is_ok())
}

fn sweep_marker(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_DIR_NAME).join(".sweep")
}

fn mark_cache_swept(cache_dir: &Path) {
    write_atomic_with(&sweep_marker(cache_dir), |_| true);
}

fn sweep_cache(cache_dir: &Path) {
    sweep_cache_with_limit(cache_dir, MAX_CACHE_BYTES, TARGET_CACHE_BYTES);
    mark_cache_swept(cache_dir);
}

fn sweep_cache_if_due_with_limit(cache_dir: &Path, max_bytes: u64, target_bytes: u64) {
    const SWEEP_INTERVAL_SECS: u64 = 60;

    let due = fs::metadata(sweep_marker(cache_dir))
        .and_then(|metadata| metadata.modified())
        .ok()
        .is_none_or(|modified| match modified.elapsed() {
            Ok(elapsed) => elapsed.as_secs() >= SWEEP_INTERVAL_SECS,
            Err(_) => true,
        });
    if due {
        sweep_cache_with_limit(cache_dir, max_bytes, target_bytes);
        mark_cache_swept(cache_dir);
    }
}

fn sweep_cache_if_due(cache_dir: &Path) {
    sweep_cache_if_due_with_limit(cache_dir, MAX_CACHE_BYTES, TARGET_CACHE_BYTES);
}

fn sweep_cache_with_limit(cache_dir: &Path, max_bytes: u64, target_bytes: u64) {
    let root = cache_dir.join(CACHE_DIR_NAME);
    let mut artifacts = Vec::new();
    let mut total = 0_u64;
    for entry in WalkDir::new(&root).into_iter().filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let extension = entry.path().extension().and_then(|ext| ext.to_str());
        if !matches!(extension, Some("bin") | Some("envelope")) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        total = total.saturating_add(metadata.len());
        artifacts.push((
            entry.path().to_path_buf(),
            metadata.len(),
            metadata.modified().ok(),
        ));
    }
    if total <= max_bytes {
        return;
    }
    artifacts.sort_by(|left, right| left.2.cmp(&right.2).then_with(|| left.0.cmp(&right.0)));
    for (path, len, _) in artifacts {
        if total <= target_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

fn write_cache(
    cache_dir: &Path,
    path: &Path,
    result: &ReaderResult,
    identity: &str,
    fingerprint: &SourceFingerprint,
) {
    let payload = CachedResultPayloadRef { result };
    let Ok(payload_bytes) = bincode::serialize(&payload) else {
        return;
    };
    let cached = CachedHarnessRef {
        identity,
        fingerprint,
        payload_hash: payload_hash(&payload_bytes),
        payload: &payload_bytes,
    };
    if write_serialized_atomic(path, &cached) {
        sweep_cache(cache_dir);
    }
}

fn write_envelope_cache(
    cache_dir: &Path,
    path: &Path,
    identity: &str,
    fingerprint: &SourceFingerprint,
    envelope_json: &str,
) {
    let cached = CachedEnvelopeRef {
        identity,
        fingerprint,
        envelope_hash: payload_hash(envelope_json.as_bytes()),
        envelope_json,
    };
    if write_serialized_atomic(&envelope_file(path), &cached) {
        sweep_cache(cache_dir);
    }
}

fn read_cache(
    path: &Path,
    identity: &str,
    fingerprint: &SourceFingerprint,
) -> Option<CachedHarnessPayload> {
    let bytes = fs::read(path).ok()?;
    let cached = bincode::deserialize::<CachedHarness>(&bytes).ok()?;
    if cached.identity != identity
        || cached.fingerprint != *fingerprint
        || payload_hash(&cached.payload) != cached.payload_hash
    {
        return None;
    }
    bincode::deserialize(&cached.payload).ok()
}

fn read_envelope_cache(
    path: &Path,
    identity: &str,
    fingerprint: &SourceFingerprint,
) -> Option<String> {
    let bytes = fs::read(envelope_file(path)).ok()?;
    let cached = bincode::deserialize::<CachedEnvelope>(&bytes).ok()?;
    if cached.identity != identity
        || cached.fingerprint != *fingerprint
        || payload_hash(cached.envelope_json.as_bytes()) != cached.envelope_hash
    {
        return None;
    }
    Some(cached.envelope_json)
}

#[derive(Serialize, Deserialize)]
struct CachedEnvelope {
    identity: String,
    fingerprint: SourceFingerprint,
    envelope_json: String,
    envelope_hash: [u8; 16],
}

#[derive(Serialize)]
struct CachedEnvelopeRef<'a> {
    identity: &'a str,
    fingerprint: &'a SourceFingerprint,
    envelope_json: &'a str,
    envelope_hash: [u8; 16],
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CachedFilePayload {
    events: Vec<CachedUsageEvent>,
    skipped: Vec<String>,
    warnings: Vec<String>,
}

pub(crate) fn cached_reader_result(result: &ReaderResult) -> CachedFilePayload {
    CachedFilePayload {
        events: cached_events(&result.events),
        skipped: result.skipped.clone(),
        warnings: result
            .warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
    }
}

pub(crate) fn uncached_reader_result(payload: CachedFilePayload) -> ReaderResult {
    ReaderResult {
        events: uncached_events(payload.events),
        skipped: payload.skipped,
        warnings: payload
            .warnings
            .into_iter()
            .map(|message| ReaderWarning { message })
            .collect(),
    }
}

#[derive(Serialize, Deserialize)]
struct CachedFile {
    identity: String,
    fingerprint: SourceFingerprint,
    payload: Vec<u8>,
    payload_hash: [u8; 16],
}

#[derive(Serialize)]
struct CachedFileRef<'a> {
    identity: &'a str,
    fingerprint: &'a SourceFingerprint,
    payload: &'a [u8],
    payload_hash: [u8; 16],
}

fn file_fingerprint(path: &Path) -> Option<SourceFingerprint> {
    let metadata = fs::metadata(path).ok()?;
    let kind = if metadata.is_dir() {
        2
    } else if metadata.is_file() {
        1
    } else {
        3
    };
    Some(SourceFingerprint {
        entries: vec![metadata_entry(path, kind, &metadata)],
    })
}

fn file_cache_file(cache_dir: &Path, identity: &str) -> PathBuf {
    cache_dir
        .join(CACHE_DIR_NAME)
        .join("files")
        .join(format!("{}.bin", hex(&sha256(identity.as_bytes()))))
}

fn write_file_payload_cache(
    cache_dir: &Path,
    path: &Path,
    payload_bytes: &[u8],
    identity: &str,
    fingerprint: &SourceFingerprint,
) {
    let cached = CachedFileRef {
        identity,
        fingerprint,
        payload_hash: payload_hash(payload_bytes),
        payload: payload_bytes,
    };
    if write_serialized_atomic(path, &cached) {
        sweep_cache_if_due(cache_dir);
    }
}

fn write_file_cache(
    cache_dir: &Path,
    path: &Path,
    result: &ReaderResult,
    identity: &str,
    fingerprint: &SourceFingerprint,
) {
    let payload = CachedResultPayloadRef { result };
    let Ok(payload_bytes) = bincode::serialize(&payload) else {
        return;
    };
    write_file_payload_cache(cache_dir, path, &payload_bytes, identity, fingerprint);
}

fn read_file_payload_cache(
    path: &Path,
    identity: &str,
    fingerprint: &SourceFingerprint,
) -> Option<Vec<u8>> {
    let bytes = fs::read(path).ok()?;
    let cached = bincode::deserialize::<CachedFile>(&bytes).ok()?;
    if cached.identity != identity
        || cached.fingerprint != *fingerprint
        || payload_hash(&cached.payload) != cached.payload_hash
    {
        return None;
    }
    Some(cached.payload)
}

fn read_file_cache(
    path: &Path,
    identity: &str,
    fingerprint: &SourceFingerprint,
) -> Option<CachedFilePayload> {
    let payload = read_file_payload_cache(path, identity, fingerprint)?;
    bincode::deserialize(&payload).ok()
}

/// Parse a source entry through the persistent cache using a caller-defined
/// serialized representation. This is for scan state that is consumed by a
/// later cross-file merge and therefore cannot be reduced to final events yet.
/// Every path in `paths`, including a missing sidecar, participates in the
/// fingerprint so later creation invalidates the entry.
pub(crate) fn read_custom_paths_with_cache<T>(
    key: &str,
    paths: &[PathBuf],
    namespace: &str,
    cache_dir: Option<&Path>,
    parse: impl FnOnce() -> T,
    encode: impl FnOnce(&T) -> Option<Vec<u8>>,
    decode: impl FnOnce(&[u8]) -> Option<T>,
) -> T {
    let Some(cache_dir) = cache_dir else {
        return parse();
    };
    let identity = format!(
        "skopli-file-cache\0{}\0{CACHE_FORMAT_VERSION}\0{PARSER_GENERATION}\0{namespace}\0{key}",
        env!("CARGO_PKG_VERSION"),
    );
    let fingerprint = fingerprint_roots(paths);
    let cache_path = file_cache_file(cache_dir, &identity);
    if let Some(payload) = read_file_payload_cache(&cache_path, &identity, &fingerprint)
        && let Some(value) = decode(&payload)
    {
        return value;
    }
    let result = parse();
    if fingerprint_roots(paths) == fingerprint
        && let Some(payload) = encode(&result)
    {
        write_file_payload_cache(cache_dir, &cache_path, &payload, &identity, &fingerprint);
    }
    result
}

/// Parse one source file through the persistent cache using a caller-defined
/// serialized representation.
pub(crate) fn read_custom_file_with_cache<T>(
    file: &str,
    namespace: &str,
    cache_dir: Option<&Path>,
    parse: impl FnOnce() -> T,
    encode: impl FnOnce(&T) -> Option<Vec<u8>>,
    decode: impl FnOnce(&[u8]) -> Option<T>,
) -> T {
    let path = PathBuf::from(file);
    if cache_dir.is_some() && !path.exists() {
        return parse();
    }
    read_custom_paths_with_cache(file, &[path], namespace, cache_dir, parse, encode, decode)
}

/// Parse one source file through the persistent file-level cache. The cache key
/// includes the caller-supplied parser namespace and exact path; validation uses
/// the file metadata plus bounded content samples. Unchanged files are reused
/// even when sibling files change, which makes whole-harness cache misses
/// incremental at file granularity rather than cold re-reads of every file.
pub fn read_source_file_with_cache(
    file: &str,
    namespace: &str,
    cache_dir: Option<&Path>,
    parse: impl FnOnce() -> ReaderResult,
) -> ReaderResult {
    let Some(cache_dir) = cache_dir else {
        return parse();
    };
    let path = Path::new(file);
    let identity = format!(
        "skopli-file-cache\0{}\0{CACHE_FORMAT_VERSION}\0{PARSER_GENERATION}\0{namespace}\0{file}",
        env!("CARGO_PKG_VERSION"),
    );
    let Some(fingerprint) = file_fingerprint(path) else {
        return parse();
    };
    let cache_path = file_cache_file(cache_dir, &identity);
    if let Some(cached) = read_file_cache(&cache_path, &identity, &fingerprint) {
        return uncached_reader_result(cached);
    }
    let result = parse();
    if file_fingerprint(path).as_ref() == Some(&fingerprint) {
        write_file_cache(cache_dir, &cache_path, &result, &identity, &fingerprint);
    }
    result
}

/// Read a harness through the persistent cache. A cache miss, corrupt cache,
/// fingerprint mismatch, or cache I/O failure falls back to the uncached
/// reader. Cache writes are atomic best-effort replacements and never affect
/// the read result.
pub fn read_with_cache(
    reader: &dyn Reader,
    ctx: &ReaderContext,
    cache_dir: Option<&Path>,
) -> ReaderResult {
    let Some(cache_dir) = cache_dir else {
        return reader.read(ctx);
    };
    let roots = reader.cache_roots(ctx);
    if roots.is_empty() || cache_inside_roots(cache_dir, &roots) {
        let ctx = ctx.clone().without_usage_cache_dir();
        return reader.read(&ctx);
    }
    let identity = identity_for(reader.harness_id(), &roots);
    let fingerprint = fingerprint_roots(&roots);
    let path = cache_file(cache_dir, &identity);
    if let Some(cached) = read_cache(&path, &identity, &fingerprint) {
        return ReaderResult {
            events: uncached_events(cached.events),
            skipped: cached.skipped,
            warnings: cached
                .warnings
                .into_iter()
                .map(|message| ReaderWarning { message })
                .collect(),
        };
    }

    let result = reader.read_with_cache_roots(ctx, &roots);
    if fingerprint_roots(&roots) == fingerprint {
        write_cache(cache_dir, &path, &result, &identity, &fingerprint);
    }
    result
}

/// Read one harness through the persistent cache and return its serialized
/// wire envelope. When the source fingerprint is unchanged, the exact envelope
/// bytes written by the original serialization are reused, avoiding both input
/// parsing and re-serialization. The bytes are only trusted after the metadata
/// fingerprint match; cache corruption or any source-tree change falls back to
/// a fresh read.
pub fn read_envelope_with_cache(
    reader: &dyn Reader,
    ctx: &ReaderContext,
    cache_dir: Option<&Path>,
    serialize: impl FnOnce(&ReaderResult) -> String,
) -> String {
    let Some(cache_dir) = cache_dir else {
        return serialize(&reader.read(ctx));
    };
    let roots = reader.cache_roots(ctx);
    if roots.is_empty() || cache_inside_roots(cache_dir, &roots) {
        let ctx = ctx.clone().without_usage_cache_dir();
        return serialize(&reader.read(&ctx));
    }
    let identity = identity_for(reader.harness_id(), &roots);
    let fingerprint = fingerprint_roots(&roots);
    let path = cache_file(cache_dir, &identity);
    if let Some(envelope) = read_envelope_cache(&path, &identity, &fingerprint) {
        return envelope;
    }

    let result = reader.read_with_cache_roots(ctx, &roots);
    let envelope = serialize(&result);
    if fingerprint_roots(&roots) == fingerprint {
        write_envelope_cache(cache_dir, &path, &identity, &fingerprint, &envelope);
    }
    envelope
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::readers::shared::scratch_dir;
    use crate::types::TokenCounts;

    struct CountingReader {
        root: PathBuf,
        reads: AtomicUsize,
    }

    impl Reader for CountingReader {
        fn harness_id(&self) -> &'static str {
            "claude"
        }

        fn read(&self, _ctx: &ReaderContext) -> ReaderResult {
            self.reads.fetch_add(1, Ordering::SeqCst);
            ReaderResult {
                events: vec![event()],
                skipped: Vec::new(),
                warnings: vec![ReaderWarning {
                    message: "warning\n".to_owned(),
                }],
            }
        }

        fn cache_roots(&self, _ctx: &ReaderContext) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
    }

    fn event() -> UsageEvent {
        UsageEvent {
            harness: "claude".to_owned(),
            timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
            session_id: "s".to_owned(),
            message_id: "m".to_owned(),
            turn: true,
            subagent: false,
            model: "model".to_owned(),
            tokens: TokenCounts::default(),
            calls: None,
            cost_usd: None,
            workspace: None,
            title: None,
        }
    }

    #[test]
    fn harness_cache_hits_until_a_source_changes() {
        let scratch = scratch_dir("usage-cache-harness");
        let source = scratch.join("source");
        let cache = scratch.join("cache");
        fs::create_dir_all(&source).unwrap();
        let file = source.join("session.jsonl");
        fs::write(&file, "first\n").unwrap();
        let reader = CountingReader {
            root: source,
            reads: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch);

        let before = fingerprint_roots(&reader.cache_roots(&ctx));
        let first = read_with_cache(&reader, &ctx, Some(&cache));
        let after = fingerprint_roots(&reader.cache_roots(&ctx));
        assert_eq!(before, after);
        let second = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(first.events, second.events);
        assert_eq!(reader.reads.load(Ordering::SeqCst), 1);

        fs::write(&file, "seond\n").unwrap();
        let third = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(third.events, first.events);
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn file_cache_hits_until_the_file_changes() {
        let scratch = scratch_dir("usage-cache-file");
        let cache = scratch.join("cache");
        let file = scratch.join("session.jsonl");
        fs::write(&file, "first\n").unwrap();
        let calls = AtomicUsize::new(0);
        let parse = |calls: &AtomicUsize| {
            calls.fetch_add(1, Ordering::SeqCst);
            ReaderResult {
                events: vec![event()],
                skipped: vec!["skipped".to_owned()],
                warnings: vec![ReaderWarning {
                    message: "warning\n".to_owned(),
                }],
            }
        };

        let fp_before = file_fingerprint(&file);
        let first =
            read_source_file_with_cache(file.to_str().unwrap(), "test", Some(&cache), || {
                parse(&calls)
            });
        let second =
            read_source_file_with_cache(file.to_str().unwrap(), "test", Some(&cache), || {
                parse(&calls)
            });
        assert_eq!(first.events, second.events);
        assert_eq!(first.skipped, second.skipped);
        assert_eq!(first.warnings.len(), second.warnings.len());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(fp_before, file_fingerprint(&file));

        fs::write(&file, "seond\n").unwrap();
        let _ = read_source_file_with_cache(file.to_str().unwrap(), "test", Some(&cache), || {
            parse(&calls)
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn corrupt_envelope_cache_falls_back_then_recovers() {
        let scratch = scratch_dir("usage-cache-corrupt-envelope");
        let source = scratch.join("source");
        let cache = scratch.join("cache");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("session.jsonl"), "first\n").unwrap();
        let reader = CountingReader {
            root: source,
            reads: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch);
        let serialize = |_result: &ReaderResult| "{\"ok\":true}".to_owned();

        let first = read_envelope_with_cache(&reader, &ctx, Some(&cache), serialize);
        assert_eq!(first, "{\"ok\":true}");
        assert_eq!(reader.reads.load(Ordering::SeqCst), 1);
        let cache_files = fs::read_dir(cache.join(CACHE_DIR_NAME)).unwrap();
        let envelope = cache_files
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "envelope"))
            .unwrap();
        fs::write(envelope, "corrupt").unwrap();

        let second = read_envelope_with_cache(&reader, &ctx, Some(&cache), serialize);
        assert_eq!(second, first);
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
        let third = read_envelope_with_cache(&reader, &ctx, Some(&cache), serialize);
        assert_eq!(third, first);
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[test]
    fn nested_symlink_targets_are_not_recursively_fingerprinted() {
        use std::os::unix::fs::symlink;

        let scratch = scratch_dir("usage-cache-symlink");
        let source = scratch.join("source");
        let cache = scratch.join("cache");
        let target = scratch.join("target.jsonl");
        fs::create_dir_all(&source).unwrap();
        fs::write(&target, "first\n").unwrap();
        symlink(&target, source.join("session.jsonl")).unwrap();
        let reader = CountingReader {
            root: source.clone(),
            reads: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch);

        let fingerprint = fingerprint_roots(&[source]);
        assert_eq!(fingerprint.entries.len(), 2);
        assert!(
            fingerprint
                .entries
                .iter()
                .all(|entry| entry.path != path_key(&target))
        );
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(reader.reads.load(Ordering::SeqCst), 1);
        fs::write(&target, "second\n").unwrap();
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(reader.reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn empty_file_cache_entries_distinguish_readable_files() {
        let scratch = scratch_dir("usage-cache-empty-readable");
        let file = scratch.join("empty.jsonl");
        fs::write(&file, "").unwrap();
        let fingerprint = file_fingerprint(&file).unwrap();
        assert_eq!(fingerprint.entries[0].samples.len(), 1);
        assert_eq!(fingerprint.entries[0].samples[0].len, 0);
    }

    #[cfg(unix)]
    #[test]
    fn cache_files_are_owner_private() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = scratch_dir("usage-cache-private");
        let path = scratch.join("artifact.bin");
        write_bytes_atomic(&path, b"payload");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn cache_inside_a_source_root_is_detected_through_dotdot_aliases() {
        let scratch = scratch_dir("usage-cache-nested-alias");
        let source = scratch.join("source");
        fs::create_dir_all(&source).unwrap();
        let cache = source.join("..").join("source").join("cache");
        let reader = CountingReader {
            root: source,
            reads: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch);
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cache_inside_root_is_detected_through_missing_dotdot_components() {
        let scratch = scratch_dir("usage-cache-missing-dotdot-alias");
        let source = scratch.join("source");
        fs::create_dir_all(&source).unwrap();
        let cache = scratch
            .join("missing")
            .join("..")
            .join("source")
            .join("cache");
        assert!(cache_inside_roots(&cache, &[source]));
    }

    #[test]
    fn cache_sweep_removes_oldest_artifacts_above_the_size_bound() {
        let scratch = scratch_dir("usage-cache-sweep");
        let cache = scratch.join("cache");
        let root = cache.join(CACHE_DIR_NAME);
        fs::create_dir_all(&root).unwrap();
        let old = root.join("old.bin");
        let new = root.join("new.bin");
        fs::write(&old, vec![0_u8; 8]).unwrap();
        fs::write(&new, vec![0_u8; 8]).unwrap();
        let old_time = UNIX_EPOCH + std::time::Duration::from_secs(1);
        let new_time = UNIX_EPOCH + std::time::Duration::from_secs(2);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&new)
            .unwrap()
            .set_modified(new_time)
            .unwrap();

        sweep_cache_with_limit(&cache, 12, 8);

        assert!(!old.exists());
        assert!(new.exists());
    }

    #[test]
    fn due_file_cache_sweep_removes_oldest_artifacts() {
        let scratch = scratch_dir("usage-cache-file-sweep");
        let cache = scratch.join("cache");
        let root = cache.join(CACHE_DIR_NAME);
        fs::create_dir_all(&root).unwrap();
        let old = root.join("old.bin");
        let new = root.join("new.bin");
        fs::write(&old, vec![0_u8; 8]).unwrap();
        fs::write(&new, vec![0_u8; 8]).unwrap();
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&new)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(2))
            .unwrap();

        sweep_cache_if_due_with_limit(&cache, 12, 8);

        assert!(!old.exists());
        assert!(new.exists());
        assert!(sweep_marker(&cache).exists());
    }

    #[test]
    fn cache_inside_a_source_root_is_not_used() {
        let scratch = scratch_dir("usage-cache-nested");
        let source = scratch.join("source");
        let cache = source.join("cache");
        fs::create_dir_all(&source).unwrap();
        let reader = CountingReader {
            root: source,
            reads: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch);
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
    }

    struct CacheContextReader {
        root: PathBuf,
        saw_cache: AtomicUsize,
    }

    impl Reader for CacheContextReader {
        fn harness_id(&self) -> &'static str {
            "claude"
        }

        fn read(&self, ctx: &ReaderContext) -> ReaderResult {
            if ctx.usage_cache_dir().is_some() {
                self.saw_cache.fetch_add(1, Ordering::SeqCst);
            }
            ReaderResult::default()
        }

        fn cache_roots(&self, _ctx: &ReaderContext) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
    }

    #[test]
    fn cache_inside_a_source_root_disables_file_level_caching() {
        let scratch = scratch_dir("usage-cache-nested-file-level");
        let source = scratch.join("source");
        let cache = source.join("cache");
        fs::create_dir_all(&source).unwrap();
        let reader = CacheContextReader {
            root: source,
            saw_cache: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch).with_usage_cache_dir(&cache);
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(reader.saw_cache.load(Ordering::SeqCst), 0);
    }

    struct MutatingReader {
        root: PathBuf,
        file: PathBuf,
        reads: AtomicUsize,
    }

    impl Reader for MutatingReader {
        fn harness_id(&self) -> &'static str {
            "claude"
        }

        fn read(&self, _ctx: &ReaderContext) -> ReaderResult {
            let read = self.reads.fetch_add(1, Ordering::SeqCst);
            fs::write(&self.file, format!("mutation-{read}\n")).unwrap();
            ReaderResult::default()
        }

        fn cache_roots(&self, _ctx: &ReaderContext) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
    }

    #[test]
    fn unstable_sources_are_not_written_to_the_cache() {
        let scratch = scratch_dir("usage-cache-unstable-source");
        let source = scratch.join("source");
        let cache = scratch.join("cache");
        fs::create_dir_all(&source).unwrap();
        let file = source.join("session.jsonl");
        fs::write(&file, "initial\n").unwrap();
        let reader = MutatingReader {
            root: source,
            file,
            reads: AtomicUsize::new(0),
        };
        let ctx = ReaderContext::new(&*scratch);
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        let _ = read_with_cache(&reader, &ctx, Some(&cache));
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
    }
}
