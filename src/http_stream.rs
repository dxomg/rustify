use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use blowfish::Blowfish;
use byteorder::BigEndian;
use cipher::array::Array;
use cipher::{BlockCipherDecrypt, KeyInit};
#[cfg(test)]
use cipher::BlockCipherEncrypt;
use md5::{Digest, Md5};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE,
    USER_AGENT,
};

use crate::{player::PlayerError, sources::AudioSource};

/// Smaller chunks keep the network mutex responsive to decoder reads while
/// background prefetch is filling headroom (important for slow proxies).
const READ_CHUNK: usize = 16 * 1024;
/// Upper bound on the in-memory sliding window for backward seeks.
const MAX_BUFFER: u64 = 64 * 1024 * 1024;
/// Default read-ahead headroom (MB) prefetched by the background thread.
const DEFAULT_HEADROOM_MB: u64 = 16;
/// Minimum audio bytes buffered before playback begins (avoids start stutter).
const START_BUFFER: u64 = 16 * 1024;
static HEADROOM_BYTES: AtomicU64 = AtomicU64::new(DEFAULT_HEADROOM_MB * 1024 * 1024);

/// Configure how many MB of audio ahead of the playhead to keep buffered.
/// `0` disables background prefetching.
pub fn set_headroom_mb(mb: u64) {
    HEADROOM_BYTES.store(mb.clamp(0, 256) * 1024 * 1024, Ordering::Relaxed);
}

/// Deezer's Blowfish master key. Full-track streams use BF_CBC_STRIPE:
/// the stream is split into 2048-byte stripes; every 3rd stripe (indices
/// 0, 3, 6, …) is encrypted with Blowfish-CBC, no padding, fixed IV.
/// The per-track key is derived from MD5(track_id) XOR the master key.
const DEEZER_MASTER_KEY: &[u8; 16] = b"g4el58wc0zvf9na1";
pub(crate) const CIPHER_IV: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
pub(crate) const STRIPE: usize = 2048;

fn http_client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(6)) // fail fast on stalled proxy streams
            .build()
            .expect("failed to build HTTP client")
    })
}

/// Warm the blocking HTTP client's connection pool for a known proxy host so
/// the first audio stream of a session doesn't pay a fresh TLS handshake.
pub fn preconnect(url: &str) {
    let url = url.to_string();
    std::thread::spawn(move || {
        let _ = http_client()
            .get(&url)
            .header(ACCEPT_ENCODING, HeaderValue::from_static("identity"))
            .timeout(Duration::from_secs(6))
            .send();
    });
}

fn build_headers(source: &AudioSource) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in &source.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    // Always send a single User-Agent; two UA headers trigger 403 on CDNs.
    if !headers.contains_key(USER_AGENT) {
        headers.insert(USER_AGENT, HeaderValue::from_static("rustify/0.1"));
    }
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers
}

/// Derive the per-track Blowfish key from a Deezer track ID.
pub(crate) fn track_key(track_id: u64) -> [u8; 16] {
    let hash = Md5::digest(track_id.to_string().as_bytes());
    let hex_str = hex::encode(hash);
    let hex_bytes = hex_str.as_bytes();
    let mut key = [0u8; 16];
    for i in 0..16 {
        key[i] = hex_bytes[i] ^ hex_bytes[i + 16] ^ DEEZER_MASTER_KEY[i];
    }
    key
}

/// Decrypt one 8-byte Blowfish block in place, CBC-chaining with `prev_ct`
/// (the IV for the first block of a stripe).
fn bf_decrypt_8(out: &mut [u8; 8], cipher: &mut Blowfish<BigEndian>, prev_ct: &[u8; 8]) {
    let mut ct = *out;
    #[allow(deprecated)]
    cipher.decrypt_block(Array::from_mut_slice(&mut ct));
    for i in 0..8 {
        out[i] = ct[i] ^ prev_ct[i];
    }
}

/// Decrypt a complete 2048-byte stripe in place (CBC with fixed IV, no padding).
fn decrypt_stripe(key: &[u8; 16], block_index: u64, data: &mut [u8]) {
    if block_index % 3 != 0 || data.len() != STRIPE {
        return;
    }
    let mut cipher = Blowfish::<BigEndian>::new_from_slice(key).unwrap();
    let mut prev = CIPHER_IV;
    for i in (0..STRIPE).step_by(8) {
        let mut block: [u8; 8] = data[i..i + 8].try_into().unwrap();
        let ct = block;
        bf_decrypt_8(&mut block, &mut cipher, &prev);
        data[i..i + 8].copy_from_slice(&block);
        prev = ct;
    }
}

/// Network/connection half of the stream (may block on socket reads).
struct Net {
    client: &'static reqwest::blocking::Client,
    url: String,
    label: String,
    headers: HeaderMap,
    response: Option<reqwest::blocking::Response>,
    skip: u64,
}

/// In-memory buffer half of the stream (never held during network I/O by the
/// prefetch thread, so playback can always read already-buffered audio).
struct Buf {
    buf: Vec<u8>,
    /// Absolute file offset of `buf[0]`. For encrypted streams always stripe-aligned.
    base: u64,
    /// Absolute file offset of the next byte to return to the caller.
    pos: u64,
    total: Option<u64>,
    eof: bool,
    bf_key: Option<[u8; 16]>,
    next_stripe: u64,
    stopped: bool,
}

impl Buf {
    fn buffered_ahead(&self) -> u64 {
        (self.base + self.buf.len() as u64).saturating_sub(self.pos)
    }

    /// Decrypt all complete encrypted stripes that are fully buffered.
    fn decrypt_new(&mut self) {
        let Some(key) = self.bf_key else { return };
        loop {
            let abs_idx = self.next_stripe;
            let stripe_start = abs_idx * STRIPE as u64;
            if stripe_start < self.base {
                self.next_stripe += 1;
                continue;
            }
            let block_start = (stripe_start - self.base) as usize;
            let stripe_len = std::cmp::min(
                STRIPE as u64,
                self.total.unwrap_or(u64::MAX).saturating_sub(stripe_start),
            ) as usize;
            let block_end = block_start + stripe_len;
            if block_end > self.buf.len() {
                break;
            }
            if stripe_len == STRIPE {
                decrypt_stripe(&key, abs_idx, &mut self.buf[block_start..block_end]);
            }
            self.next_stripe += 1;
        }
    }

    /// Bytes safe to serve: only decrypted stripes (plus final tail at EOF).
    fn readable_end(&self) -> u64 {
        if self.bf_key.is_none() || self.eof {
            self.buf.len() as u64
        } else {
            self.next_stripe
                .saturating_mul(STRIPE as u64)
                .saturating_sub(self.base)
                .min(self.buf.len() as u64)
        }
    }

    fn trim(&mut self) {
        let limit = MAX_BUFFER.max(HEADROOM_BYTES.load(Ordering::Relaxed) + 8 * 1024 * 1024);
        if self.buf.len() as u64 > limit && self.pos > self.base + limit / 2 {
            let mut drop = (self.pos - self.base - limit / 2) as usize;
            if self.bf_key.is_some() {
                drop = drop / STRIPE * STRIPE;
            }
            if drop > 0 {
                self.buf.drain(..drop);
                self.base += drop as u64;
            }
        }
    }
}

impl Net {
    /// Establish a connection delivering bytes from `aligned` while keeping
    /// logical read position at `start`. For encrypted streams `aligned` is
    /// rounded down to a stripe boundary so CBC chains are never broken.
    fn connect(&mut self, start: u64, b: &mut Buf) -> Result<(), PlayerError> {
        let enc = b.bf_key.is_some();
        let aligned = if enc { start / STRIPE as u64 * STRIPE as u64 } else { start };
        let mut headers = self.headers.clone();
        if aligned > 0 {
            headers.insert(
                RANGE,
                HeaderValue::from_str(&format!("bytes={aligned}-"))
                    .map_err(|_| PlayerError::Sink("invalid range header".into()))?,
            );
        }
        let res = self.client.get(&self.url).headers(headers).send()?;
        let status = res.status();
        if status.as_u16() == 403 {
            return Err(PlayerError::Forbidden(self.label.clone()));
        }
        if !(status.is_success() || status.as_u16() == 206) {
            return Err(PlayerError::Status(self.label.clone(), status.as_u16()));
        }
        if let Some(cr) = res.headers().get(CONTENT_RANGE) {
            if let Some(total) = cr.to_str().ok().and_then(|s| s.rsplit('/').next()) {
                b.total = total.parse().ok();
            }
        } else if let Some(cl) = res.headers().get(CONTENT_LENGTH) {
            b.total = cl.to_str().ok().and_then(|s| s.parse().ok());
        }
        let is_partial = status.as_u16() == 206;
        self.response = Some(res);
        self.skip = if is_partial { 0 } else { aligned };
        b.base = aligned;
        b.pos = start;
        b.eof = false;
        b.next_stripe = aligned / STRIPE as u64;
        b.buf.clear();
        Ok(())
    }

    /// Read one chunk from the HTTP response, resuming dropped connections via
    /// Range. Appends decrypted-ready bytes into `b.buf`.
    fn read_chunk(&mut self, b: &mut Buf) -> io::Result<bool> {
        let mut chunk = [0u8; READ_CHUNK];
        for attempt in 0..2 {
            let Some(res) = self.response.as_mut() else {
                self.connect(b.base + b.buf.len() as u64 + self.skip, b)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                continue;
            };
            match res.read(&mut chunk) {
                Ok(0) => {
                    let downloaded = b.base + b.buf.len() as u64 + self.skip;
                    if b.total.is_some_and(|t| downloaded < t) && attempt < 1 {
                        log::debug!("audio stream ended early at {downloaded}; resuming via Range");
                        std::thread::sleep(Duration::from_millis(100 * (attempt + 1) as u64));
                        if let Err(e) = self.connect(downloaded, b) {
                            log::warn!("audio stream resume failed: {e}");
                        }
                        continue;
                    }
                    b.eof = true;
                    return Ok(false);
                }
                Ok(n) => {
                    if self.skip > 0 {
                        let skipped = (self.skip as usize).min(n);
                        self.skip -= skipped as u64;
                        if skipped == n {
                            continue;
                        }
                        b.buf.extend_from_slice(&chunk[skipped..n]);
                    } else {
                        b.buf.extend_from_slice(&chunk[..n]);
                    }
                    return Ok(true);
                }
                Err(e) => {
                    log::warn!("audio stream read error ({e}); resuming via Range");
                    let downloaded = b.base + b.buf.len() as u64 + self.skip;
                    std::thread::sleep(Duration::from_millis(100 * (attempt + 1) as u64));
                    if let Err(err) = self.connect(downloaded, b) {
                        log::warn!("audio stream resume failed: {err}");
                    }
                }
            }
        }
        Err(io::Error::other("audio stream repeatedly interrupted"))
    }
}

/// A `Read + Seek` adapter over an HTTP audio stream with background
/// read-ahead ("headroom") and transparent BF_CBC_STRIPE decryption.
///
/// A prefetch thread keeps up to `headroom_mb` of audio buffered ahead of the
/// playhead, so transient network stalls never interrupt playback. Seeks are
/// served from the buffer when possible, otherwise via HTTP Range.
pub struct HttpStream {
    net: Arc<Mutex<Net>>,
    buf: Arc<Mutex<Buf>>,
    cv: Arc<Condvar>,
    prefetch: Option<JoinHandle<()>>,
}

/// Check the leading bytes for a known audio/container signature. Used to
/// catch proxies that answer HTTP 200 with an HTML/JSON error body, which
/// otherwise surfaces as an opaque "format of the data has not been recognized".
fn looks_like_audio(head: &[u8]) -> bool {
    head.len() >= 4
        && (head.starts_with(b"\x1a\x45\xdf\xa3") // EBML (WebM/Matroska)
            || head.starts_with(b"ID3")
            || head.starts_with(b"fLaC")
            || head.starts_with(b"OggS")
            || (head[0] == 0xff && head[1] & 0xe0 == 0xe0) // MP3 / ADTS AAC
            || (head.len() >= 8 && &head[4..8] == b"ftyp")) // MP4 / M4A
}

impl HttpStream {
    /// Open an HTTP audio stream. If `deezer_track_id` is `Some`, the stream
    /// is BF_CBC_STRIPE encrypted and is decrypted transparently.
    pub fn open(source: &AudioSource, deezer_track_id: Option<u64>) -> Result<Self, PlayerError> {
        Self::open_from(source, deezer_track_id, 0)
    }

    /// Open an HTTP audio stream positioned at `start`. Used when continuing a
    /// cached prefix so the already-downloaded bytes are never fetched again.
    /// For encrypted Deezer streams `connect` rounds down to a stripe boundary,
    /// keeping the Blowfish CBC chains intact.
    pub fn open_from(
        source: &AudioSource,
        deezer_track_id: Option<u64>,
        start: u64,
    ) -> Result<Self, PlayerError> {
        let net = Arc::new(Mutex::new(Net {
            client: http_client(),
            url: source.url.clone(),
            label: source.label.clone(),
            headers: build_headers(source),
            response: None,
            skip: 0,
        }));
        let buf = Arc::new(Mutex::new(Buf {
            buf: Vec::new(),
            base: 0,
            pos: 0,
            total: None,
            eof: false,
            bf_key: deezer_track_id.map(track_key),
            next_stripe: 0,
            stopped: false,
        }));
        let cv = Arc::new(Condvar::new());
        let open_started = Instant::now();
        {
            let mut n = net.lock().unwrap();
            let mut b = buf.lock().unwrap();
            n.connect(start, &mut b)?;
        }

        // Peek the first (decrypted) bytes to skip ID3v2 tags that confuse
        // Symphonia's metadata parser (Deezer previews use a zero-size ID3v2.4)
        // and to reject proxies that return an HTML/JSON error body with HTTP 200.
        // When resuming a cached prefix the caller already owns the container
        // header, so only sniff at byte 0.
        if start == 0 {
            let mut b = buf.lock().unwrap();
            let mut n = net.lock().unwrap();
            let mut head = [0u8; 12];
            for attempt in 0..2 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(150));
                    n.connect(0, &mut b)?;
                }
                while b.readable_end().saturating_sub(b.pos.saturating_sub(b.base)) < 12 {
                    b.decrypt_new();
                    if !n.read_chunk(&mut b)? {
                        break;
                    }
                }
                b.decrypt_new();
                let readable = b.readable_end() as usize;
                let offset = (b.pos - b.base) as usize;
                let count = 12.min(readable.saturating_sub(offset));
                head[..count].copy_from_slice(&b.buf[offset..offset + count]);
                // Encrypted Deezer stripes start with ciphertext, so only check
                // magic on plain streams.
                if deezer_track_id.is_some() || looks_like_audio(&head[..count]) {
                    break;
                }
                if attempt == 1 {
                    let snippet = String::from_utf8_lossy(&head[..count]);
                    log::warn!("non-audio stream from {}: {:?}", source.label, snippet);
                    return Err(PlayerError::NotAudio(source.label.clone()));
                }
            }
            if head[0..3] == *b"ID3" {
                let size = ((head[6] as u64 & 0x7f) << 21)
                    | ((head[7] as u64 & 0x7f) << 14)
                    | ((head[8] as u64 & 0x7f) << 7)
                    | (head[9] as u64 & 0x7f);
                let skip_to = 10 + size + if head[5] & 0x10 != 0 { 10 } else { 0 };
                let readable = b.readable_end() as u64;
                if skip_to >= b.base && skip_to <= b.base + readable {
                    b.pos = skip_to;
                }
            }
        }

        // Background prefetch thread keeps headroom filled without ever
        // blocking the audio thread on network reads.
        let prefetch = {
            let net = net.clone();
            let buf = buf.clone();
            let cv = cv.clone();
            Some(std::thread::spawn(move || loop {
                let headroom = HEADROOM_BYTES.load(Ordering::Relaxed);
                {
                    let b = buf.lock().unwrap();
                    if b.stopped {
                        break;
                    }
                    if headroom == 0 || b.eof || b.buffered_ahead() >= headroom {
                        let (guard, _) = cv.wait_timeout(b, Duration::from_millis(150)).unwrap();
                        if guard.stopped {
                            break;
                        }
                        continue;
                    }
                }
                let res = {
                    let mut n = net.lock().unwrap();
                    let mut b = buf.lock().unwrap();
                    if b.stopped {
                        break;
                    }
                    n.read_chunk(&mut b)
                };
                match res {
                    Ok(true) => {
                        let mut b = buf.lock().unwrap();
                        b.decrypt_new();
                        cv.notify_all();
                    }
                    Ok(false) => cv.notify_all(),
                    Err(e) => {
                        log::debug!("prefetch paused: {e}");
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }))
        };
        // Wait briefly for a small startup cushion so the decoder starts with
        // audio already in memory instead of stuttering on the first chunks.
        let target = START_BUFFER.min(
            HEADROOM_BYTES
                .load(Ordering::Relaxed)
                .max(START_BUFFER / 2),
        );
        let deadline = Instant::now() + Duration::from_millis(600);
        let mut b = buf.lock().unwrap();
        while !b.eof && b.buffered_ahead() < target && Instant::now() < deadline {
            let (guard, _) = cv.wait_timeout(b, Duration::from_millis(100)).unwrap();
            b = guard;
        }
        drop(b);
        let total_hint = buf.lock().unwrap().total;
        log::info!(
            "HttpStream::open '{}' in {:?} (total={total_hint:?}, enc={})",
            source.label,
            open_started.elapsed(),
            deezer_track_id.is_some()
        );

        Ok(Self {
            net,
            buf,
            cv,
            prefetch,
        })
    }

    pub fn total_len(&self) -> Option<u64> {
        self.buf.lock().unwrap().total
    }
}

impl Read for HttpStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut b = self.buf.lock().unwrap();
        b.trim();
        loop {
            b.decrypt_new();
            let readable = b.readable_end();
            if b.pos < b.base + readable {
                break;
            }
            let before = b.buf.len();
            let got_data = {
                let mut n = self.net.lock().unwrap();
                n.read_chunk(&mut b)?
            };
            if !got_data {
                if b.buf.len() == before && b.pos >= b.base + b.buf.len() as u64 {
                    return Ok(0);
                }
                b.decrypt_new();
                if b.pos >= b.base + b.buf.len() as u64 {
                    return Ok(0);
                }
                break;
            }
        }
        let offset = (b.pos - b.base) as usize;
        let readable = b.readable_end() as usize;
        let n = out.len().min(readable.saturating_sub(offset));
        out[..n].copy_from_slice(&b.buf[offset..offset + n]);
        b.pos += n as u64;
        self.cv.notify_all();
        Ok(n)
    }
}

impl Seek for HttpStream {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let mut n = self.net.lock().unwrap();
        let mut b = self.buf.lock().unwrap();
        let end = b.total.unwrap_or(b.base + b.buf.len() as u64) as i64;
        let target = match style {
            SeekFrom::Start(v) => v as i64,
            SeekFrom::Current(v) => b.pos as i64 + v,
            SeekFrom::End(v) => end + v,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative seek in audio stream",
            ));
        }
        let t = target as u64;
        if t >= b.base && t <= b.base + b.readable_end() {
            b.pos = t;
            self.cv.notify_all();
            return Ok(t);
        }
        n.connect(t, &mut b)
            .map_err(|e| io::Error::other(e.to_string()))?;
        b.trim();
        self.cv.notify_all();
        Ok(t)
    }
}

impl Drop for HttpStream {
    fn drop(&mut self) {
        if let Ok(mut b) = self.buf.lock() {
            b.stopped = true;
        }
        self.cv.notify_all();
        // Detach the prefetch thread: it exits on its next wake/read.
        self.prefetch.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headroom_setting_is_clamped() {
        set_headroom_mb(32);
        assert_eq!(HEADROOM_BYTES.load(Ordering::Relaxed), 32 * 1024 * 1024);
        set_headroom_mb(0);
        assert_eq!(HEADROOM_BYTES.load(Ordering::Relaxed), 0);
        set_headroom_mb(DEFAULT_HEADROOM_MB);
    }

    #[test]
    fn buffered_ahead_tracks_playhead() {
        let b = Buf {
            buf: vec![0; 1000],
            base: 5000,
            pos: 5500,
            total: Some(10_000),
            eof: false,
            bf_key: None,
            next_stripe: 0,
            stopped: false,
        };
        assert_eq!(b.buffered_ahead(), 500);
    }

    #[test]
    fn stripe_decrypt_roundtrip() {
        let key = track_key(3129775);
        let mut plain: [u8; STRIPE] = std::array::from_fn(|i| (i % 251) as u8);
        let mut enc = plain;
        let mut cipher = Blowfish::<BigEndian>::new_from_slice(&key).unwrap();
        let mut prev = CIPHER_IV;
        for i in (0..STRIPE).step_by(8) {
            let mut pt: [u8; 8] = enc[i..i + 8].try_into().unwrap();
            // CBC encrypt: C_i = E(P_i XOR C_{i-1})
            for j in 0..8 {
                pt[j] ^= prev[j];
            }
            #[allow(deprecated)]
            cipher.encrypt_block(Array::from_mut_slice(&mut pt));
            enc[i..i + 8].copy_from_slice(&pt);
            prev = pt;
        }
        let mut out = enc;
        decrypt_stripe(&key, 3, &mut out);
        assert_eq!(
            &out[..16], &plain[..16],
            "first 16 bytes mismatch: out={:02x?} plain={:02x?} enc={:02x?}",
            &out[..16], &plain[..16], &enc[..16]
        );
        assert_eq!(out, plain);
        let mut passthrough = [0u8; STRIPE];
        decrypt_stripe(&key, 4, &mut passthrough);
        assert!(passthrough.iter().all(|b| *b == 0));
    }

    #[test]
    #[ignore = "requires network access to a live dzmedia proxy"]
    fn dzmedia_stream_decrypts_to_mp3() {
        let cfg = crate::config::Config::default();
        let client = reqwest::blocking::Client::new();
        let body = serde_json::json!({ "formats": ["MP3_320"], "ids": [3129775u32] });
        let text = client
            .post(format!(
                "{}/get_url",
                cfg.dzmedia_url.as_ref().unwrap().trim_end_matches('/')
            ))
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let url = v["data"][0]["media"][0]["sources"][0]["url"]
            .as_str()
            .unwrap()
            .to_string();
        let source = AudioSource {
            url,
            headers: Vec::new(),
            via: crate::config::Source::Deezer,
            label: "Deezer full track via dzmedia".into(),
            deezer_id: Some(3129775),
            cached_path: None, fingerprint: None,
        };
        let mut stream = HttpStream::open(&source, Some(3129775)).unwrap();
        assert!(stream.total_len().unwrap_or(0) > 100_000);

        // Read a long stretch in small chunks (like a decoder does) to catch
        // partial-stripe decryption bugs.
        let mut all = Vec::new();
        let mut small = [0u8; 777];
        while all.len() < 200_000 {
            let n = stream.read(&mut small).unwrap();
            assert!(n > 0, "unexpected EOF at {}", all.len());
            all.extend_from_slice(&small[..n]);
        }
        assert_eq!(&all[..4], b"\xff\xfb\xe0\x64");

        // Verify MPEG frame syncs are present regularly across the whole
        // decrypted stretch (i.e. no corrupted stripes).
        let mut syncs = 0;
        for w in all.windows(2) {
            if w[0] == 0xFF && (w[1] & 0xE0) == 0xE0 {
                syncs += 1;
            }
        }
        assert!(syncs > 100, "too few MPEG frame syncs: {syncs}");

        // Seek into the middle and verify Symphonia can still decode.
        stream.seek(SeekFrom::Start(50_000)).unwrap();
        rodio::Decoder::builder()
            .with_data(stream)
            .build()
            .expect("valid decrypted mp3 across stripes");
    }

    #[test]
    #[ignore = "requires network access to a live dzmedia proxy"]
    fn dzmedia_full_stream_matches_decrypted_file() {
        let cfg = crate::config::Config::default();
        let client = reqwest::blocking::Client::new();
        let body = serde_json::json!({ "formats": ["MP3_320"], "ids": [3129775u32] });
        let text = client
            .post(format!(
                "{}/get_url",
                cfg.dzmedia_url.as_ref().unwrap().trim_end_matches('/')
            ))
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let url = v["data"][0]["media"][0]["sources"][0]["url"]
            .as_str()
            .unwrap()
            .to_string();
        let mut expected = client
            .get(&url)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .unwrap()
            .to_vec();
        let key = track_key(3129775);
        for (idx, chunk) in expected.chunks_mut(STRIPE).enumerate() {
            if idx % 3 == 0 && chunk.len() == STRIPE {
                decrypt_stripe(&key, idx as u64, chunk);
            }
        }
        let source = AudioSource {
            url,
            headers: Vec::new(),
            via: crate::config::Source::Deezer,
            label: "dzmedia".into(),
            deezer_id: Some(3129775),
            cached_path: None, fingerprint: None,
        };
        let mut stream = HttpStream::open(&source, Some(3129775)).unwrap();
        let mut actual = Vec::new();
        let mut tmp = [0u8; 777]; // odd-sized reads cross stripe boundaries
        loop {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            actual.extend_from_slice(&tmp[..n]);
        }
        assert_eq!(actual.len(), expected.len());
        let mismatch = actual
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len());
        assert_eq!(
            mismatch,
            actual.len(),
            "stream differs from decrypted file at offset {mismatch} (stripe {})",
            mismatch / STRIPE
        );
    }
}
