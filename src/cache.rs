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

use serde::{Deserialize, Serialize, de::DeserializeOwned};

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

/// Minimum downloaded bytes before a partial cache file is worth resuming.
/// Anything smaller holds < ~1s of audio and would just block on the network
/// before producing sound, defeating instant start.
const MIN_PARTIAL_BYTES: u64 = 128 * 1024;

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

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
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

    fn partial_meta_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.part.json"))
    }

    /// Start playing immediately from a previously downloaded prefix while the
    /// fresh stream URL resolves. Returns `(path, byte_len, format_fingerprint)`.
    pub fn partial(&self, key: &str) -> Option<(PathBuf, u64, String)> {
        if self.max_bytes() == 0 {
            return None;
        }
        #[derive(Deserialize)]
        struct Meta {
            fingerprint: String,
            len: u64,
        }
        let meta: Meta = serde_json::from_str(
            &fs::read_to_string(self.partial_meta_path(key)).ok()?,
        )
        .ok()?;
        let path = self.temp_path(key);
        let len = fs::metadata(&path).ok()?.len();
        if len < MIN_PARTIAL_BYTES || len != meta.len {
            // Tiny stubs hold no meaningful audio; discard them.
            if len < MIN_PARTIAL_BYTES {
                self.remove_partial(key);
            }
            return None;
        }
        Some((path, len, meta.fingerprint))
    }

    pub fn write_partial_meta(&self, key: &str, fingerprint: &str, len: u64) {
        #[derive(Serialize)]
        struct Meta<'a> {
            fingerprint: &'a str,
            len: u64,
        }
        if let Ok(json) = serde_json::to_vec(&Meta { fingerprint, len }) {
            let _ = fs::write(self.partial_meta_path(key), json);
        }
    }

    pub fn remove_partial(&self, key: &str) {
        let _ = fs::remove_file(self.temp_path(key));
        let _ = fs::remove_file(self.partial_meta_path(key));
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

    #[cfg(test)]
    pub fn begin_write(&self, key: &str) -> io::Result<(PathBuf, fs::File)> {
        self.begin_write_tagged(key)
    }

    /// Start a fresh partial cache file tagged with the resolved format fingerprint.
    pub fn begin_write_tagged(&self, key: &str) -> io::Result<(PathBuf, fs::File)> {
        if self.max_bytes() == 0 {
            return Err(io::Error::other("song cache disabled"));
        }
        let tmp = self.temp_path(key);
        let file = fs::File::create(&tmp)?;
        // Clear any old sidecar until a meaningful prefix is actually kept.
        let _ = fs::remove_file(self.partial_meta_path(key));
        Ok((tmp, file))
    }

    /// Append to a partial cache file starting at `offset` (after a seamless
    /// handoff from cached bytes to the live stream).
    pub fn begin_append(&self, key: &str, offset: u64) -> io::Result<(PathBuf, fs::File)> {
        if self.max_bytes() == 0 {
            return Err(io::Error::other("song cache disabled"));
        }
        let tmp = self.temp_path(key);
        let file = fs::OpenOptions::new().append(true).open(&tmp)?;
        if file.metadata()?.len() != offset {
            return Err(io::Error::other("partial cache size mismatch"));
        }
        Ok((tmp, file))
    }

    pub fn commit(&self, key: &str, tmp: &Path) -> io::Result<()> {
        if self.max_bytes() == 0 {
            let _ = fs::remove_file(tmp);
            let _ = fs::remove_file(self.partial_meta_path(key));
            return Ok(());
        }
        let final_path = self.path(key);
        fs::rename(tmp, &final_path)?;
        // Marker is written only after a complete stream; `get()` treats any
        // `.audio` without a marker as partial and re-streams it.
        let _ = fs::write(self.marker_path(key), b"done");
        let _ = fs::remove_file(self.partial_meta_path(key));
        self.enforce_limit();
        Ok(())
    }

    pub fn abort(&self, tmp: &Path) {
        let _ = fs::remove_file(tmp);
        if let Some(stem) = tmp.file_stem() {
            let _ = fs::remove_file(self.dir.join(format!("{}.part.json", stem.to_string_lossy())));
        }
    }

    /// Total bytes used by cached songs (excluding in-progress temp files).
    pub fn usage_bytes(&self) -> u64 {
        fs::read_dir(&self.dir)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| {
                        e.path().extension().is_some_and(|x| x == "audio" || x == "part")
                    })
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
                    .filter(|e| e.path().extension().is_some_and(|x| x == "audio" || x == "part"))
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
            .filter(|e| e.path().extension().is_some_and(|x| x == "audio" || x == "part"))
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
                    let stem = stem.to_string_lossy();
                    let _ = fs::remove_file(self.dir.join(format!("{stem}.done")));
                    let _ = fs::remove_file(self.dir.join(format!("{stem}.part.json")));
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

struct WriterState {
    writer: Option<io::BufWriter<fs::File>>,
    written: u64,
    fingerprint: String,
    tmp: PathBuf,
    key: String,
}

/// Handle for finalizing, keeping, or discarding an in-progress song cache write.
pub struct CacheTicket {
    state: Arc<Mutex<WriterState>>,
    ok: Arc<AtomicBool>,
    complete: Arc<AtomicBool>,
}

impl CacheTicket {
    /// Commit only when the entire stream was read sequentially to EOF.
    pub fn commit(self, cache: &AudioCache) {
        if self.ok.load(Ordering::SeqCst) && self.complete.load(Ordering::SeqCst) {
            let mut st = self.state.lock().unwrap();
            if let Some(w) = st.writer.as_mut() {
                let _ = w.flush();
            }
            if let Err(e) = cache.commit(&st.key, &st.tmp) {
                log::warn!("song cache commit failed: {e}");
                cache.abort(&st.tmp);
            } else {
                log::info!("committed full cached song {}", st.key);
            }
        } else {
            self.abort(cache);
        }
    }

    pub fn abort(self, cache: &AudioCache) {
        let mut st = self.state.lock().unwrap();
        st.writer.take();
        cache.abort(&st.tmp);
    }

    /// Flush and keep the downloaded prefix so the next play starts instantly
    /// from disk and seamlessly hands off to streaming at `written`.
    pub fn keep_partial(self, cache: &AudioCache) {
        let mut st = self.state.lock().unwrap();
        if let Some(mut w) = st.writer.take() {
            let _ = w.flush();
        }
        if st.written >= MIN_PARTIAL_BYTES {
            log::info!("kept partial cache {} ({} bytes, fp={})", st.key, st.written, st.fingerprint);
            cache.write_partial_meta(&st.key, &st.fingerprint, st.written);
        } else {
            log::info!("discarded tiny partial cache {} ({} bytes)", st.key, st.written);
            cache.abort(&st.tmp);
        }
    }
}

/// A `Read + Seek` wrapper that mirrors bytes read from an HTTP stream into a
/// temporary cache file while playback proceeds. Seeking or write errors stop
/// caching for this playback; stopping normally keeps the prefix for instant
/// start on the next play.
pub struct CachedReader<R: Read + Seek> {
    inner: R,
    state: Arc<Mutex<WriterState>>,
    pos: u64,
    ok: Arc<AtomicBool>,
    complete: Arc<AtomicBool>,
}

impl<R: Read + Seek> CachedReader<R> {
    #[cfg(test)]
    pub fn new(inner: R, cache: &AudioCache, key: String) -> io::Result<(Self, CacheTicket)> {
        Self::new_tagged(inner, cache, key, "", 0)
    }

    /// Start (or append at `offset`) a partial cache tagged with the resolved
    /// format fingerprint so mismatched streams never get spliced together.
    pub fn new_tagged(
        inner: R,
        cache: &AudioCache,
        key: String,
        fingerprint: &str,
        offset: u64,
    ) -> io::Result<(Self, CacheTicket)> {
        let (tmp, file) = if offset > 0 {
            cache.begin_append(&key, offset)?
        } else {
            cache.begin_write_tagged(&key)?
        };
        let ok = Arc::new(AtomicBool::new(true));
        let complete = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(WriterState {
            writer: Some(io::BufWriter::with_capacity(64 * 1024, file)),
            written: offset,
            fingerprint: fingerprint.to_string(),
            tmp,
            key,
        }));
        let ticket = CacheTicket {
            state: state.clone(),
            ok: ok.clone(),
            complete: complete.clone(),
        };
        Ok((
            Self { inner, state, pos: offset, ok, complete },
            ticket,
        ))
    }
}

impl<R: Read + Seek> Read for CachedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = self.pos;
        let n = self.inner.read(buf)?;
        let mut st = self.state.lock().unwrap();
        if n == 0 {
            if let Some(w) = st.writer.as_mut() {
                let _ = w.flush();
            }
            self.complete.store(true, Ordering::SeqCst);
        }
        if n > 0 {
            let written = st.written;
            if let Some(w) = st.writer.as_mut() {
                // The writer follows sequential reads; any deviation aborts caching.
                // Buffered writes avoid a disk syscall on every decoder read.
                if written == start && w.write_all(&buf[..n]).is_ok() {
                    st.written += n as u64;
                } else {
                    st.writer.take();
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
            let mut st = self.state.lock().unwrap();
            let written = st.written;
            if let Some(w) = st.writer.as_mut() {
                if new_pos <= written {
                    // Backward seek (common while demuxing WebM/MKV): rewind
                    // and truncate the cache writer so `.part` stays a valid
                    // contiguous prefix instead of aborting caching entirely.
                    let _ = w.flush();
                    let file = w.get_mut();
                    if file.set_len(new_pos).is_ok()
                        && file.seek(SeekFrom::Start(new_pos)).is_ok()
                    {
                        st.written = new_pos;
                    } else {
                        st.writer.take();
                        self.ok.store(false, Ordering::SeqCst);
                    }
                } else {
                    // Forward seek past cached bytes: the gap can't be mirrored.
                    st.writer.take();
                    self.ok.store(false, Ordering::SeqCst);
                }
            }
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
    fn partial_cache_can_keep_and_append_then_commit() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-splice-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 10);
        let data: Vec<u8> = (0..(MIN_PARTIAL_BYTES as usize * 2))
            .map(|i| (i % 251) as u8)
            .collect();
        let (mut reader, ticket) = CachedReader::new_tagged(
            std::io::Cursor::new(data.clone()),
            &cache,
            "k".into(),
            "mp3:128",
            0,
        )
        .unwrap();
        let mut prefix = vec![0u8; MIN_PARTIAL_BYTES as usize];
        reader.read_exact(&mut prefix).unwrap();
        drop(reader);
        ticket.keep_partial(&cache);

        let (path, len, fp) = cache.partial("k").expect("reusable cached prefix");
        assert_eq!(&prefix[..], &data[..prefix.len()]);
        assert_eq!(len, MIN_PARTIAL_BYTES);
        assert_eq!(fp, "mp3:128");
        assert_eq!(fs::read(&path).unwrap(), prefix);

        // Resume from offset 10 and finish the song.
        let (mut tail_reader, tail_ticket) = CachedReader::new_tagged(
            std::io::Cursor::new(data[MIN_PARTIAL_BYTES as usize..].to_vec()),
            &cache,
            "k".into(),
            "mp3:128",
            len,
        )
        .unwrap();
        let mut tail = Vec::new();
        tail_reader.read_to_end(&mut tail).unwrap();
        drop(tail_reader);
        tail_ticket.commit(&cache);

        assert_eq!(cache.get("k"), Some(dir.join("k.audio")));
        assert_eq!(fs::read(dir.join("k.audio")).unwrap(), data);
        assert!(cache.partial("k").is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backward_seek_keeps_caching_contiguous_prefix() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-seek-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 10);
        let data: Vec<u8> = (0..(MIN_PARTIAL_BYTES as usize * 2))
            .map(|i| (i % 251) as u8)
            .collect();
        let (mut reader, ticket) = CachedReader::new_tagged(
            std::io::Cursor::new(data.clone()),
            &cache,
            "seek".into(),
            "mp3:128",
            0,
        )
        .unwrap();
        let mut head = vec![0u8; MIN_PARTIAL_BYTES as usize];
        reader.read_exact(&mut head).unwrap();
        // Demuxers like Symphonia's MKV reader seek backward while probing.
        reader.seek(SeekFrom::Start(32)).unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        drop(reader);
        ticket.keep_partial(&cache);
        let (_, len, _) = cache.partial("seek").expect("cache kept after backward seek");
        assert_eq!(len, data.len() as u64);
        assert_eq!(fs::read(dir.join("seek.part")).unwrap(), data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tiny_partial_prefixes_are_discarded() {
        let dir = std::env::temp_dir().join(format!("rustify-cache-tiny-{}", now_secs()));
        let cache = AudioCache::new(dir.clone(), 10);
        let (mut reader, ticket) = CachedReader::new_tagged(
            std::io::Cursor::new(b"tiny stub".to_vec()),
            &cache,
            "tiny".into(),
            "mp3:128",
            0,
        )
        .unwrap();
        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).unwrap();
        drop(reader);
        ticket.keep_partial(&cache);
        assert!(cache.partial("tiny").is_none());
        assert!(!dir.join("tiny.part").exists());
        assert!(!dir.join("tiny.part.json").exists());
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
