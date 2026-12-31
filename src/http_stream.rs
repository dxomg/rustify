use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::OnceLock,
    time::Duration,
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

const READ_CHUNK: usize = 64 * 1024;
/// Keep at most ~8 MB of already-read audio for backward seeks.
const MAX_BUFFER: u64 = 8 * 1024 * 1024;

/// Deezer's Blowfish master key. Full-track streams use BF_CBC_STRIPE:
/// the stream is split into 2048-byte stripes; every 3rd stripe (indices
/// 0, 3, 6, …) is encrypted with Blowfish-CBC, no padding, fixed IV.
/// The per-track key is derived from MD5(track_id) XOR the master key.
const DEEZER_MASTER_KEY: &[u8; 16] = b"g4el58wc0zvf9na1";
const CIPHER_IV: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
const STRIPE: usize = 2048;

fn http_client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build HTTP client")
    })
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
fn track_key(track_id: u64) -> [u8; 16] {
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

/// A `Read + Seek` adapter over an HTTP audio stream, with transparent
/// BF_CBC_STRIPE decryption for encrypted Deezer full-track URLs.
///
/// Downloads only what the decoder asks for, resumes dropped connections via
/// HTTP Range requests, and serves backward seeks from a bounded in-memory
/// buffer. For encrypted streams, `base` and every Range request are always
/// aligned to 2048-byte stripe boundaries, and a stripe is only decrypted
/// once all of its bytes have arrived.
pub struct HttpStream {
    client: &'static reqwest::blocking::Client,
    url: String,
    label: String,
    headers: HeaderMap,
    response: Option<reqwest::blocking::Response>,
    buf: Vec<u8>,
    /// Absolute file offset of `buf[0]`. For encrypted streams this is
    /// always a multiple of STRIPE.
    base: u64,
    /// Absolute file offset of the next byte to return to the caller.
    pos: u64,
    /// Bytes to discard from the HTTP response before appending to `buf`.
    skip: u64,
    total: Option<u64>,
    eof: bool,
    /// Per-track Blowfish key, when this stream is BF_CBC_STRIPE encrypted.
    bf_key: Option<[u8; 16]>,
    /// First stripe index (relative to file start) that has not yet been
    /// decrypted / marked readable.
    next_stripe: u64,
}

impl HttpStream {
    /// Open an HTTP audio stream. If `deezer_track_id` is `Some`, the stream
    /// is BF_CBC_STRIPE encrypted and is decrypted transparently.
    pub fn open(source: &AudioSource, deezer_track_id: Option<u64>) -> Result<Self, PlayerError> {
        let mut stream = Self {
            client: http_client(),
            url: source.url.clone(),
            label: source.label.clone(),
            headers: build_headers(source),
            response: None,
            buf: Vec::new(),
            base: 0,
            pos: 0,
            skip: 0,
            total: None,
            eof: false,
            bf_key: deezer_track_id.map(track_key),
            next_stripe: 0,
        };
        stream.connect(0)?;

        // Peek the first (decrypted) bytes to skip ID3v2 tags that confuse
        // Symphonia's metadata parser (Deezer previews use a zero-size
        // ID3v2.4 header; encrypted full tracks start directly with frames).
        let mut head = [0u8; 10];
        if let Ok(n) = stream.read(&mut head) {
            if n == 10 && &head[0..3] == b"ID3" {
                let size = ((head[6] as u64 & 0x7f) << 21)
                    | ((head[7] as u64 & 0x7f) << 14)
                    | ((head[8] as u64 & 0x7f) << 7)
                    | (head[9] as u64 & 0x7f);
                let offset = 10 + size + if head[5] & 0x10 != 0 { 10 } else { 0 };
                stream.seek(SeekFrom::Start(offset))?;
            } else {
                stream.seek(SeekFrom::Start(0))?;
            }
        }
        Ok(stream)
    }

    pub fn total_len(&self) -> Option<u64> {
        self.total
    }

    /// Establish a connection delivering bytes from `aligned` (computed from
    /// `start`), and keep the logical read position at `start`. For encrypted
    /// streams `aligned` is rounded down to a stripe boundary so that every
    /// stripe is decrypted from its first byte, including after a seek or
    /// connection resume.
    fn connect(&mut self, start: u64) -> Result<(), PlayerError> {
        let enc = self.bf_key.is_some();
        let aligned = if enc {
            start / STRIPE as u64 * STRIPE as u64
        } else {
            start
        };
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
                self.total = total.parse().ok();
            }
        } else if let Some(cl) = res.headers().get(CONTENT_LENGTH) {
            self.total = cl.to_str().ok().and_then(|s| s.parse().ok());
        }
        let is_partial = status.as_u16() == 206;
        // In both cases `buf[0]` will correspond to file offset `aligned`:
        // a 206 response begins at `aligned` (skip 0), while a 200 response
        // begins at 0 and we discard `aligned` bytes from it.
        self.base = aligned;
        self.skip = if is_partial { 0 } else { aligned };
        self.buf.clear();
        self.pos = start;
        self.eof = false;
        self.next_stripe = aligned / STRIPE as u64;
        self.response = Some(res);
        Ok(())
    }

    /// Append a chunk of the HTTP response to `buf`. Returns `true` if any
    /// bytes were appended, `false` on true EOF.
    fn read_new(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; READ_CHUNK];
        for _ in 0..3 {
            let Some(res) = self.response.as_mut() else {
                self.connect(self.base + self.buf.len() as u64)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                continue;
            };
            match res.read(&mut chunk) {
                Ok(0) => {
                    let downloaded = self.base + self.buf.len() as u64 + self.skip;
                    if self.total.is_some_and(|t| downloaded < t) {
                        // Connection ended early; resume via Range.
                        self.connect(downloaded)
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        continue;
                    }
                    self.eof = true;
                    return Ok(false);
                }
                Ok(n) => {
                    if self.skip > 0 {
                        let skipped = (self.skip as usize).min(n);
                        self.skip -= skipped as u64;
                        if skipped == n {
                            continue;
                        }
                        self.buf.extend_from_slice(&chunk[skipped..n]);
                    } else {
                        self.buf.extend_from_slice(&chunk[..n]);
                    }
                    return Ok(true);
                }
                Err(e) => {
                    log::warn!("audio stream read error ({e}); resuming via Range");
                    let downloaded = self.base + self.buf.len() as u64 + self.skip;
                    self.connect(downloaded)
                        .map_err(|err| io::Error::other(err.to_string()))?;
                }
            }
        }
        Err(io::Error::other("audio stream repeatedly interrupted"))
    }

    /// Decrypt all complete encrypted stripes that are fully buffered.
    /// A partial stripe is left untouched until the rest of it arrives, so
    /// the CBC chain and stripe alignment are never broken.
    fn decrypt_new(&mut self) {
        if self.bf_key.is_none() {
            return;
        }
        let key = self.bf_key.unwrap();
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

    /// Number of bytes in `buf` that are safe to serve: only decrypted
    /// stripes (plus final unencrypted tail at EOF) for encrypted streams.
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
        if self.buf.len() as u64 > MAX_BUFFER && self.pos > self.base + MAX_BUFFER / 2 {
            let mut drop = (self.pos - self.base - MAX_BUFFER / 2) as usize;
            if self.bf_key.is_some() {
                // Keep `base` stripe-aligned.
                drop = drop / STRIPE * STRIPE;
            }
            if drop > 0 {
                self.buf.drain(..drop);
                self.base += drop as u64;
            }
        }
    }
}

impl Read for HttpStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        self.trim();
        loop {
            self.decrypt_new();
            let readable = self.readable_end();
            if self.pos < self.base + readable {
                break;
            }
            let before = self.buf.len();
            let got_data = self.read_new()?;
            if !got_data {
                if self.buf.len() == before && self.pos >= self.base + self.buf.len() as u64 {
                    return Ok(0);
                }
                self.decrypt_new();
                if self.pos >= self.base + self.buf.len() as u64 {
                    return Ok(0);
                }
                break;
            }
        }
        let offset = (self.pos - self.base) as usize;
        let readable = self.readable_end() as usize;
        let n = out.len().min(readable.saturating_sub(offset));
        out[..n].copy_from_slice(&self.buf[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HttpStream {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let end = self.total.unwrap_or(self.base + self.buf.len() as u64) as i64;
        let target = match style {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::Current(n) => self.pos as i64 + n,
            SeekFrom::End(n) => end + n,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative seek in audio stream",
            ));
        }
        let t = target as u64;
        if t >= self.base && t <= self.base + self.readable_end() {
            // Already buffered (and decrypted) — serve in place.
            self.pos = t;
            return Ok(t);
        }
        self.connect(t)
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.trim();
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            cached_path: None,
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
            cached_path: None,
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
