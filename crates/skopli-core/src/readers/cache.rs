//! Persistent whole-harness read cache with source-tree metadata invalidation.
//!
//! The cache is opt-in. A warm hit validates every file and directory currently
//! visible under the reader's declared roots using path, kind, length,
//! modification/change metadata, permissions, and bounded content samples.
//! Equality is deliberately conservative: unrelated files inside a source root
//! can invalidate a harness, while files outside the declared roots are never
//! part of that harness's input contract.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use super::reader::{Reader, ReaderContext};
use super::shared::{ReaderResult, ReaderWarning};
use crate::types::UsageEvent;

const CACHE_FORMAT_VERSION: u32 = 3;
const PARSER_GENERATION: u32 = 1;
const CACHE_DIR_NAME: &str = "usage-v1";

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
struct CacheMeta {
    identity: String,
    fingerprint: SourceFingerprint,
}

#[derive(Serialize, Deserialize)]
struct CachedTokenCounts {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write1h: Option<u64>,
    reasoning: u64,
}

#[derive(Serialize, Deserialize)]
struct CachedUsageEvent {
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

fn cached_event(event: &UsageEvent) -> CachedUsageEvent {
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

fn uncached_event(event: CachedUsageEvent) -> UsageEvent {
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

fn cached_events(events: &[UsageEvent]) -> Vec<CachedUsageEvent> {
    events.iter().map(cached_event).collect()
}

fn uncached_events(events: Vec<CachedUsageEvent>) -> Vec<UsageEvent> {
    events.into_iter().map(uncached_event).collect()
}

#[derive(Serialize, Deserialize)]
struct CachedHarness {
    identity: String,
    fingerprint: SourceFingerprint,
    events: Vec<CachedUsageEvent>,
    skipped: Vec<String>,
    warnings: Vec<String>,
}

/// Expand SQLite database paths with the journal/WAL sidecars that can change
/// the bytes SQLite reads without changing the main database file.
pub fn sqlite_source_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(paths.len() * 4);
    for path in paths {
        out.push(path.clone());
        for suffix in ["-wal", "-shm", "-journal"] {
            out.push(PathBuf::from(format!("{}{suffix}", path.to_string_lossy())));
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
    if len == 0 {
        return Vec::new();
    }
    let mut offsets = vec![0, len / 2, len.saturating_sub(SAMPLE_LEN)];
    offsets.sort_unstable();
    offsets.dedup();
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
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
        path: path.to_string_lossy().into_owned(),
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

fn fingerprint_roots(roots: &[PathBuf]) -> Option<SourceFingerprint> {
    let mut entries = Vec::new();
    let mut roots = roots.to_vec();
    roots.sort();
    roots.dedup();
    for root in roots {
        let metadata = match fs::metadata(&root) {
            Ok(metadata) => metadata,
            Err(_) => {
                entries.push(FingerprintEntry {
                    path: root.to_string_lossy().into_owned(),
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
        for entry in WalkDir::new(&root).sort_by_file_name() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let path = entry.path();
            let metadata = match fs::metadata(path) {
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
            entries.push(metadata_entry(path, kind, &metadata));
        }
    }
    Some(SourceFingerprint { entries })
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn identity_for(harness: &str, roots: &[PathBuf]) -> String {
    let mut roots = roots
        .iter()
        .map(|root| root.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    roots.sort();
    roots.dedup();
    format!(
        "skopli-usage-cache\0{}\0{CACHE_FORMAT_VERSION}\0{PARSER_GENERATION}\0{harness}\0{}",
        env!("CARGO_PKG_VERSION"),
        roots.join("\0")
    )
}

fn cache_file(cache_dir: &Path, identity: &str) -> PathBuf {
    let hash = fnv1a64(identity.as_bytes());
    cache_dir
        .join(CACHE_DIR_NAME)
        .join(format!("{hash:016x}.bin"))
}

fn meta_file(path: &Path) -> PathBuf {
    path.with_extension("meta")
}

fn envelope_file(path: &Path) -> PathBuf {
    path.with_extension("json")
}

fn envelope_meta_file(path: &Path) -> PathBuf {
    path.with_extension("emeta")
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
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
    if fs::write(&tmp, bytes).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    let _ = fs::rename(tmp, path);
}

fn write_meta(meta_path: PathBuf, identity: &str, fingerprint: &SourceFingerprint) {
    if let Ok(bytes) = bincode::serialize(&CacheMeta {
        identity: identity.to_owned(),
        fingerprint: fingerprint.clone(),
    }) {
        write_bytes_atomic(&meta_path, &bytes);
    }
}

fn write_cache(path: &Path, cached: &CachedHarness) {
    if let Ok(bytes) = bincode::serialize(cached) {
        write_bytes_atomic(path, &bytes);
    }
    write_meta(meta_file(path), &cached.identity, &cached.fingerprint);
}

fn write_envelope_cache(
    path: &Path,
    identity: &str,
    fingerprint: &SourceFingerprint,
    envelope_json: &str,
) {
    write_bytes_atomic(&envelope_file(path), envelope_json.as_bytes());
    write_meta(envelope_meta_file(path), identity, fingerprint);
}

fn meta_valid(meta_path: &Path, identity: &str, fingerprint: &SourceFingerprint) -> bool {
    let Ok(bytes) = fs::read(meta_path) else {
        return false;
    };
    let Ok(meta) = bincode::deserialize::<CacheMeta>(&bytes) else {
        return false;
    };
    meta.identity == identity && meta.fingerprint == *fingerprint
}

fn cache_valid(path: &Path, identity: &str, fingerprint: &SourceFingerprint) -> bool {
    meta_valid(&meta_file(path), identity, fingerprint)
}

fn envelope_cache_valid(path: &Path, identity: &str, fingerprint: &SourceFingerprint) -> bool {
    meta_valid(&envelope_meta_file(path), identity, fingerprint)
}

fn read_cache(path: &Path) -> Option<CachedHarness> {
    let bytes = fs::read(path).ok()?;
    bincode::deserialize(&bytes).ok()
}

#[derive(Serialize, Deserialize)]
struct CachedFile {
    identity: String,
    fingerprint: SourceFingerprint,
    events: Vec<CachedUsageEvent>,
    skipped: Vec<String>,
    warnings: Vec<String>,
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
    let hash = fnv1a64(identity.as_bytes());
    cache_dir
        .join(CACHE_DIR_NAME)
        .join("files")
        .join(format!("{hash:016x}.bin"))
}

fn write_file_cache(path: &Path, cached: &CachedFile) {
    if let Ok(bytes) = bincode::serialize(cached) {
        write_bytes_atomic(path, &bytes);
    }
}

fn read_file_cache(path: &Path) -> Option<CachedFile> {
    let bytes = fs::read(path).ok()?;
    bincode::deserialize(&bytes).ok()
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
    if let Some(cached) = read_file_cache(&cache_path)
        && cached.identity == identity
        && cached.fingerprint == fingerprint
    {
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
    let result = parse();
    write_file_cache(
        &cache_path,
        &CachedFile {
            identity,
            fingerprint,
            events: cached_events(&result.events),
            skipped: result.skipped.clone(),
            warnings: result
                .warnings
                .iter()
                .map(|warning| warning.message.clone())
                .collect(),
        },
    );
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
    if roots.is_empty() || roots.iter().any(|root| cache_dir.starts_with(root)) {
        return reader.read(ctx);
    }
    let identity = identity_for(reader.harness_id(), &roots);
    let fingerprint = fingerprint_roots(&roots);
    let path = cache_file(cache_dir, &identity);
    if let Some(fingerprint) = &fingerprint
        && cache_valid(&path, &identity, fingerprint)
        && let Some(cached) = read_cache(&path)
        && cached.identity == identity
        && cached.fingerprint == *fingerprint
    {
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

    let result = reader.read(ctx);
    if let Some(fingerprint) = fingerprint {
        write_cache(
            &path,
            &CachedHarness {
                identity,
                fingerprint,
                events: cached_events(&result.events),
                skipped: result.skipped.clone(),
                warnings: result
                    .warnings
                    .iter()
                    .map(|warning| warning.message.clone())
                    .collect(),
            },
        );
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
    if roots.is_empty() || roots.iter().any(|root| cache_dir.starts_with(root)) {
        return serialize(&reader.read(ctx));
    }
    let identity = identity_for(reader.harness_id(), &roots);
    let fingerprint = fingerprint_roots(&roots);
    let path = cache_file(cache_dir, &identity);
    if let Some(fingerprint) = &fingerprint
        && envelope_cache_valid(&path, &identity, fingerprint)
        && let Ok(envelope) = fs::read_to_string(envelope_file(&path))
    {
        return envelope;
    }

    let result = reader.read(ctx);
    let envelope = serialize(&result);
    if let Some(fingerprint) = fingerprint {
        write_envelope_cache(&path, &identity, &fingerprint, &envelope);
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
}
