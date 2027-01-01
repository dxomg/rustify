use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Serialize, de::DeserializeOwned};

use crate::config::{Config, ConfigError};

#[derive(Debug, serde::Serialize, serde::Deserialize, Default)]
struct MetaFile {
    entries: HashMap<String, (u64, serde_json::Value)>,
}

/// Persistent JSON metadata cache with time-based freshness and stale fallback.
pub struct MetaCache {
    path: PathBuf,
    inner: Mutex<MetaFile>,
}

impl MetaCache {
    fn new(path: PathBuf) -> Self {
        let inner = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            inner: Mutex::new(inner),
        }
    }

    /// Return a fresh cached value (within `ttl_secs`), or `None` if missing/expired.
    pub fn get<T: DeserializeOwned>(&self, key: &str, ttl_secs: u64) -> Option<T> {
        let guard = self.inner.lock().ok()?;
        let (saved, json) = guard.entries.get(key)?;
        if now_secs().saturating_sub(*saved) >= ttl_secs {
            return None;
        }
        serde_json::from_value(json.clone()).ok()
    }

    /// Return a cached value even if expired (used when offline / refresh fails).
    pub fn get_stale<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let guard = self.inner.lock().ok()?;
        let (_, json) = guard.entries.get(key)?;
        serde_json::from_value(json.clone()).ok()
    }

    pub fn set<T: Serialize>(&self, key: &str, value: &T) {
        let Ok(json) = serde_json::to_value(value) else { return };
        let Ok(mut guard) = self.inner.lock() else { return };
        guard.entries.insert(key.to_string(), (now_secs(), json));
        self.save(&guard);
    }

    /// Remove all entries, or only those whose key starts with `prefix`.
    pub fn invalidate(&self, prefix: Option<&str>) {
        let Ok(mut guard) = self.inner.lock() else { return };
        match prefix {
            Some(p) => guard.entries.retain(|k, _| !k.starts_with(p)),
            None => guard.entries.clear(),
        }
        self.save(&guard);
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.entries.len()).unwrap_or(0)
    }

    fn save(&self, file: &MetaFile) {
        let Ok(bytes) = serde_json::to_vec(file) else { return };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        }
    }
}

/// Bounded on-disk cache of downloaded songs with LRU eviction.
pub struct AudioCache {
    dir: PathBuf,
    max_bytes: AtomicU64,
}

impl AudioCache {
    #[cfg(test)]
    pub fn for_test(dir: PathBuf, max_mb: u64) -> Self {
        Self::new(dir, max_mb)
    }

    fn new(dir: PathBuf, max_mb: u64) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self {
            dir,
            max_bytes: AtomicU64::new(max_mb.saturating_mul(1024 * 1024)),
        }
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    pub fn set_limit_mb(&self, max_mb: u64) {
        self.max_bytes
            .store(max_mb.saturating_mul(1024 * 1024), Ordering::Relaxed);
        self.enforce_limit();
    }

    /// Stable, filesystem-safe cache key for a played track/quality/source.
    pub fn key(&self, track_uri: &str, quality: &str, via: &str) -> String {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        format!("{track_uri}|{quality}|{via}").hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.audio"))
    }

    fn marker_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.done"))
    }

    fn temp_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.part"))
    }

    /// Only return a cache entry that was completely downloaded (`.done` marker).
    /// Legacy or interrupted `.audio` files without the marker are removed so
    /// they are re-streamed instead of playing as truncated songs.
    pub fn get(&self, key: &str) -> Option<PathBuf> {
        if self.max_bytes() == 0 {
            return None;
        }
        let path = self.path(key);
        if !path.exists() {
            return None;
        }
        if !self.marker_path(key).exists() {
            log::warn!("discarding incomplete cached song {}", path.display());
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(path)
    }

    pub fn begin_write(&self, key: &str) -> io::Result<(PathBuf, fs::File)> {
        if self.max_bytes() == 0 {
            return Err(io::Error::other("song cache disabled"));
        }
        let tmp = self.temp_path(key);
        Ok((tmp.clone(), fs::File::create(tmp)?))
    }

    pub fn commit(&self, key: &str, tmp: &Path) -> io::Result<()> {
        if self.max_bytes() == 0 {
            let _ = fs::remove_file(tmp);
            return Ok(());
        }
        let final_path = self.path(key);
        fs::rename(tmp, &final_path)?;
        // Marker is written only after a complete stream; `get()` treats any
        // `.audio` without a marker as partial and re-streams it.
        let _ = fs::write(self.marker_path(key), b"done");
        self.enforce_limit();
        Ok(())
    }

    pub fn abort(&self, tmp: &Path) {
        let _ = fs::remove_file(tmp);
    }

    /// Total bytes used by cached songs (excluding in-progress temp files).
    pub fn usage_bytes(&self) -> u64 {
        fs::read_dir(&self.dir)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "audio"))
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0)
    }

    pub fn file_count(&self) -> usize {
        fs::read_dir(&self.dir)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "audio"))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Delete least-recently-modified songs until usage is within the limit.
    pub fn enforce_limit(&self) {
        let limit = self.max_bytes();
        if limit == 0 {
            self.clear();
            return;
        }
        let mut files: Vec<(u64, u128, PathBuf)> = fs::read_dir(&self.dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "audio"))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                let modified = meta
                    .modified()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                Some((meta.len(), modified, e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|(len, _, _)| *len).sum();
        files.sort_by_key(|(_, modified, _)| *modified);
        for (len, _, path) in files {
            if total <= limit {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                if let Some(stem) = path.file_stem() {
                    let _ = fs::remove_file(self.dir.join(format!("{}.done", stem.to_string_lossy())));
                }
                total = total.saturating_sub(len);
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Handle for finalizing (or discarding) an in-progress song cache write.
pub struct CacheTicket {
    key: String,
    tmp: PathBuf,
    ok: Arc<AtomicBool>,
    complete: Arc<AtomicBool>,
}

impl CacheTicket {
    /// Commit only when the entire stream was read sequentially to EOF.
    pub fn commit(self, cache: &AudioCache) {
        let Self { key, tmp, ok, complete } = self;
        if ok.load(Ordering::SeqCst) && complete.load(Ordering::SeqCst) {
            if let Err(e) = cache.commit(&key, &tmp) {
                log::warn!("song cache commit failed: {e}");
                cache.abort(&tmp);
            }
        } else {
            cache.abort(&tmp);
        }
    }

    pub fn abort(self, cache: &AudioCache) {
        cache.abort(&self.tmp);
    }
}

/// A `Read + Seek` wrapper that mirrors bytes read from an HTTP stream into a
/// temporary cache file while playback proceeds. Seeking, write errors, or
/// stopping before EOF discards the temp file.
pub struct CachedReader<R: Read + Seek> {
    inner: R,
    writer: Option<io::BufWriter<fs::File>>,
    written: u64,
    pos: u64,
    ok: Arc<AtomicBool>,
    complete: Arc<AtomicBool>,
}

impl<R: Read + Seek> CachedReader<R> {
    pub fn new(inner: R, cache: &AudioCache, key: String) -> io::Result<(Self, CacheTicket)> {
        let (tmp, writer) = cache.begin_write(&key)?;
        let ok = Arc::new(AtomicBool::new(true));
        let complete = Arc::new(AtomicBool::new(false));
        let ticket = CacheTicket {
            key,
            tmp,
            ok: ok.clone(),
            complete: complete.clone(),
        };
        Ok((
            Self {
                inner,
                writer: Some(io::BufWriter::with_capacity(64 * 1024, writer)),
                written: 0,
                pos: 0,
                ok,
                complete,
            },
            ticket,
        ))
    }
}

impl<R: Read + Seek> Read for CachedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = self.pos;
        let n = self.inner.read(buf)?;
        if n == 0 {
            if let Some(writer) = self.writer.as_mut() {
                let _ = writer.flush();
            }
            self.complete.store(true, Ordering::SeqCst);
        }
        if n > 0 {
            if let Some(writer) = &mut self.writer {
                // The writer follows sequential reads; any deviation aborts caching.
                // Buffered writes avoid a disk syscall on every decoder read.
                if self.written == start && writer.write_all(&buf[..n]).is_ok() {
                    self.written += n as u64;
                } else {
                    self.writer.take();
                    self.ok.store(false, Ordering::SeqCst);
                }
            }
            self.pos += n as u64;
        }
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for CachedReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = self.inner.seek(pos)?;
        if new_pos != self.pos {
            self.writer.take();
            self.ok.store(false, Ordering::SeqCst);
        }
        self.pos = new_pos;
        Ok(new_pos)
    }
}

static META: OnceLock<MetaCache> = OnceLock::new();
static AUDIO: OnceLock<AudioCache> = OnceLock::new();

pub fn init(cfg: &Config) -> Result<(), ConfigError> {
    let dir = Config::dir()?.join("cache");
    let _ = META.set(MetaCache::new(dir.join("meta.json")));
    let _ = AUDIO.set(AudioCache::new(
        dir.join("audio"),
        cfg.cache.max_songs_mb,
    ));
    Ok(())
}

pub fn meta() -> &'static MetaCache {
    META.get_or_init(|| MetaCache::new(Config::dir().unwrap_or_default().join("cache/meta.json")))
}

pub fn audio() -> &'static AudioCache {
    AUDIO.get_or_init(|| {
        AudioCache::new(Config::dir().unwrap_or_default().join("cache/audio"), 0)
    })
}

/// Reconfigure the audio cache limit live (from settings).
pub fn set_audio_limit(max_mb: u64) {
    audio().set_limit_mb(max_mb);
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Parse a human size such as `512`, `512MB`, `1.5GB` into megabytes.
pub fn parse_size_mb(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = s.strip_suffix("gb") {
        (n.trim(), 1024.0)
    } else if let Some(n) = s.strip_suffix("mb") {
        (n.trim(), 1.0)
    } else if let Some(n) = s.strip_suffix('g') {
        (n.trim(), 1024.0)
    } else if let Some(n) = s.strip_suffix('m') {
        (n.trim(), 1.0)
    } else {
        (s.as_str(), 1.0)
    };
    let value: f64 = num.parse().ok()?;
    if value < 0.0 || !value.is_finite() {
        return None;
    }
    Some((value * mult).round() as u64)
}

pub fn format_size_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_size_strings() {
        assert_eq!(parse_size_mb("512"), Some(512));
        assert_eq!(parse_size_mb("512MB"), Some(512));
        assert_eq!(parse_size_mb("1GB"), Some(1024));
        assert_eq!(parse_size_mb("1.5 GB"), Some(1536));
        assert_eq!(parse_size_mb("0"), Some(0));
        assert_eq!(parse_size_mb("nope"), None);
        assert_eq!(parse_size_mb("-5"), None);
        assert_eq!(format_size_mb(1536), "1.5 GB");
        assert_eq!(format_size_mb(512), "512 MB");
    }

    #[test]
    fn cached_reader_mirrors_sequential_reads() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-test-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 10);
        let data = b"hello world audio bytes".to_vec();
        let (mut reader, ticket) =
            CachedReader::new(std::io::Cursor::new(data.clone()), &cache, "k".into()).unwrap();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
        drop(reader);
        ticket.commit(&cache);
        let saved = fs::read(dir.join("k.audio")).unwrap();
        assert_eq!(saved, data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_reads_are_not_committed() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-partial-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 10);
        let (mut reader, ticket) = CachedReader::new(
            std::io::Cursor::new(b"full song data".to_vec()),
            &cache,
            "partial".into(),
        )
        .unwrap();
        let mut head = [0u8; 4];
        reader.read_exact(&mut head).unwrap();
        drop(reader);
        ticket.commit(&cache);
        assert!(cache.get("partial").is_none());
        assert!(!dir.join("partial.audio").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_partial_files_are_rejected() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-legacy-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 10);
        fs::write(dir.join("old.audio"), b"truncated").unwrap();
        assert!(cache.get("old").is_none());
        assert!(!dir.join("old.audio").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audio_cache_evicts_oldest() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-evict-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 2);
        for name in ["a.audio", "b.audio", "c.audio"] {
            fs::write(dir.join(name), vec![0u8; 1024 * 1024]).unwrap();
        }
        cache.enforce_limit();
        assert!(cache.usage_bytes() <= 2 * 1024 * 1024);
        assert_eq!(cache.file_count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
