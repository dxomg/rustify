use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
use thiserror::Error;

use crate::{http_stream::HttpStream, opus_webm::WebmOpusSource, sources::AudioSource};

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("audio download failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("audio stream I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0} returned HTTP {1}")]
    Status(String, u16),
    #[error("403 Forbidden from {0} (stream URL may be expired or blocked); press `r` to switch source, or for YouTube add cookies to yt-dlp's config")]
    Forbidden(String),
    #[error("audio decode/playback failed: {0}")]
    Rodio(#[from] rodio::decoder::DecoderError),
    #[error("cannot open audio output: {0}")]
    Sink(String),
    #[error("invalid HTTP header: {0}")]
    Header(#[from] reqwest::header::InvalidHeaderName),
    #[error("invalid HTTP header value: {0}")]
    HeaderValue(#[from] reqwest::header::InvalidHeaderValue),
}

struct Inner {
    player: Mutex<Option<Player>>,
    done: AtomicBool,
    paused: AtomicBool,
    volume_milli: AtomicU32,
    error: Mutex<Option<String>>,
}

/// Non-blocking, controllable audio-only player.
#[derive(Clone)]
pub struct AudioPlayer {
    inner: Arc<Inner>,
}

impl AudioPlayer {
    pub fn new(volume: f32) -> Self {
        Self {
            inner: Arc::new(Inner {
                player: Mutex::new(None),
                done: AtomicBool::new(true),
                paused: AtomicBool::new(false),
                volume_milli: AtomicU32::new((volume.clamp(0.0, 1.0) * 1000.0) as u32),
                error: Mutex::new(None),
            }),
        }
    }

    pub fn volume(&self) -> f32 {
        self.inner.volume_milli.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn set_volume(&self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        self.inner
            .volume_milli
            .store((v * 1000.0) as u32, Ordering::Relaxed);
        if let Ok(guard) = self.inner.player.lock() {
            if let Some(player) = guard.as_ref() {
                player.set_volume(v);
            }
        }
    }

    pub fn is_done(&self) -> bool {
        self.inner.done.load(Ordering::SeqCst)
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }

    pub fn position(&self) -> Duration {
        self.inner
            .player
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.get_pos()))
            .unwrap_or(Duration::ZERO)
    }

    pub fn seek(&self, pos: Duration) {
        if let Ok(guard) = self.inner.player.lock() {
            if let Some(player) = guard.as_ref() {
                let _ = player.try_seek(pos);
            }
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.error.lock().ok().and_then(|mut e| e.take())
    }

    pub fn toggle_pause(&self) {
        let paused = !self.is_paused();
        self.inner.paused.store(paused, Ordering::SeqCst);
        if let Ok(guard) = self.inner.player.lock() {
            if let Some(player) = guard.as_ref() {
                if paused {
                    player.pause();
                } else {
                    player.play();
                }
            }
        }
    }

    pub fn stop(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
        self.inner.done.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.inner.player.lock() {
            if let Some(player) = guard.as_ref() {
                player.stop();
            }
        }
    }

    /// Start downloading and playing `source` on a background thread.
    /// Returns immediately; poll `is_done()` / `position()` from the UI loop.
    pub fn play(&self, source: AudioSource) {
        self.inner.done.store(false, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::SeqCst);
        if let Ok(mut e) = self.inner.error.lock() {
            *e = None;
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            if let Err(err) = play_inner(&inner, &source) {
                if let Ok(mut e) = inner.error.lock() {
                    *e = Some(err.to_string());
                }
                inner.done.store(true, Ordering::SeqCst);
            }
        });
    }
}

/// Create a decoder for `source` (WebM/Opus or anything Symphonia supports).
fn open_decoder(source: &AudioSource) -> Result<Box<dyn Source<Item = f32> + Send>, PlayerError> {
    // YouTube Music's highest-bitrate audio is Opus inside WebM. Symphonia
    // has an MKV demuxer but no Opus decoder, so use our pure-Rust
    // WebM/Opus source directly for those streams.
    let is_webm = source.label.contains("(webm)");
    if is_webm {
        let stream = HttpStream::open(source, source.deezer_id)?;
        let len = stream.total_len();
        return Ok(Box::new(WebmOpusSource::open(stream, len)?));
    }
    let stream = HttpStream::open(source, source.deezer_id)?;
    let total = stream.total_len();
    let mut builder = Decoder::builder().with_data(stream);
    if let Some(len) = total {
        builder = builder.with_byte_len(len);
    }
    match builder.build() {
        Ok(decoder) => Ok(Box::new(decoder)),
        Err(rodio::decoder::DecoderError::UnrecognizedFormat) => {
            let stream = HttpStream::open(source, source.deezer_id)?;
            let len = stream.total_len();
            Ok(Box::new(WebmOpusSource::open(stream, len)?))
        }
        Err(err) => Err(err.into()),
    }
}

/// Open the default output device with a generous buffer (avoids ALSA xrun /
/// `snd_pcm_avail_delay` EIO errors on dmix/PipeWire/PulseAudio) and a custom
/// error callback that signals recovery instead of printing to stderr.
fn open_sink(
    errored: Arc<AtomicBool>,
) -> Result<rodio::stream::MixerDeviceSink, PlayerError> {
    let builder = DeviceSinkBuilder::from_default_device()
        .map_err(|e| PlayerError::Sink(e.to_string()))?
        .with_buffer_size(rodio::cpal::BufferSize::Fixed(4096))
        .with_error_callback(move |err| {
            log::warn!("audio stream error: {err}");
            errored.store(true, Ordering::SeqCst);
        });
    let mut sink = builder
        .open_sink_or_fallback()
        .map_err(|e| PlayerError::Sink(e.to_string()))?;
    // Rodio prints a message to stderr every time a DeviceSink is dropped
    // (i.e. on every song switch) unless disabled.
    sink.log_on_drop(false);
    Ok(sink)
}

fn play_inner(inner: &Inner, source: &AudioSource) -> Result<(), PlayerError> {
    let mut resume_at = Duration::ZERO;
    let mut last_err = String::new();
    for attempt in 0..4 {
        let errored = Arc::new(AtomicBool::new(false));
        let playable = open_decoder(source)?;
        let mut sink = match open_sink(errored.clone()) {
            Ok(sink) => sink,
            Err(err) => {
                last_err = err.to_string();
                log::warn!("opening audio sink failed (attempt {}): {last_err}", attempt + 1);
                if attempt + 1 < 4 {
                    std::thread::sleep(Duration::from_millis(300 * (attempt + 1) as u64));
                    continue;
                }
                return Err(err);
            }
        };
        let player = Player::connect_new(sink.mixer());
        player.set_volume(inner.volume_milli.load(Ordering::Relaxed) as f32 / 1000.0);
        if inner.paused.load(Ordering::SeqCst) {
            player.pause();
        }
        player.append(playable);
        if !resume_at.is_zero() {
            let _ = player.try_seek(resume_at);
        }
        *inner.player.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? = Some(player);

        let mut recovery_pos = None;
        loop {
            if errored.load(Ordering::SeqCst) {
                recovery_pos = inner
                    .player
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|p| p.get_pos()));
                break;
            }
            let empty = inner
                .player
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|p| p.empty()))
                .unwrap_or(true);
            if empty {
                *inner.player.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? = None;
                inner.paused.store(false, Ordering::SeqCst);
                inner.done.store(true, Ordering::SeqCst);
                drop(sink);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        *inner.player.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? = None;
        drop(sink);
        if let Some(pos) = recovery_pos {
            resume_at = pos;
        }
        if attempt + 1 < 4 {
            log::warn!("audio stream interrupted; recreating sink and resuming at {resume_at:?}");
            std::thread::sleep(Duration::from_millis(250 * (attempt + 1) as u64));
        } else {
            return Err(PlayerError::Sink(format!(
                "audio output failed repeatedly ({last_err})"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Source;

    #[test]
    #[ignore = "requires network access to Deezer"]
    fn streams_and_decodes_deezer_preview() {
        use std::io::{Read, Seek, SeekFrom};

        let client = reqwest::blocking::Client::new();
        let search: serde_json::Value = client
            .get("https://api.deezer.com/search/track")
            .query(&[("q", r#"artist:"Daft Punk" track:"Around the World""#), ("limit", "1")])
            .send()
            .unwrap()
            .json()
            .unwrap();
        let url = search["data"][0]["preview"].as_str().unwrap().to_string();
        let source = AudioSource {
            url,
            headers: Vec::new(),
            via: Source::Preview,
            label: "Deezer 30s preview".into(),
            deezer_id: None,
        };
        let mut stream = HttpStream::open(&source, None).unwrap();
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"\xff\xfb\x92\x64"); // ID3 skipped, at first MPEG frame
        stream.seek(SeekFrom::Start(100_000)).unwrap();
        stream.read_exact(&mut head).unwrap(); // Range request to seek
        assert!(stream.total_len().unwrap_or(0) > 10_000);
        Decoder::builder()
            .with_data(stream)
            .build()
            .expect("valid mp3");
    }

    #[test]
    #[ignore = "requires network access and yt-dlp"]
    fn streams_and_decodes_ytm_audio() {
        use crate::config::Config;

        let bin = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(crate::sources::ytdlp_binary(&Config::default()))
            .unwrap();
        let out = std::process::Command::new(bin)
            .args([
                "--no-playlist",
                "--no-warnings",
                "-f",
                crate::config::AudioQuality::High.ytdlp_format(),
                "-j",
                "ytsearch1:Daft Punk - Around the World",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let headers = info["http_headers"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let source = AudioSource {
            url: info["url"].as_str().unwrap().to_string(),
            headers,
            via: Source::Ytm,
            label: "YouTube Music audio".into(),
            deezer_id: None,
        };
        let stream = HttpStream::open(&source, None).unwrap();
        Decoder::builder()
            .with_data(stream)
            .build()
            .expect("valid ytm audio");
    }

    #[test]
    #[ignore = "requires network access and yt-dlp"]
    fn streams_and_decodes_ytm_best_quality() {
        use crate::config::{AudioQuality, Config};

        let cfg = Config {
            audio_quality: AudioQuality::Best,
            ..Default::default()
        };
        let bin = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(crate::sources::ytdlp_binary(&cfg))
            .unwrap();
        let out = std::process::Command::new(bin)
            .args([
                "--no-playlist",
                "--no-warnings",
                "-f",
                AudioQuality::Best.ytdlp_format(),
                "-j",
                "ytsearch1:AC/DC - Thunderstruck",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let headers = info["http_headers"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let source = AudioSource {
            url: info["url"].as_str().unwrap().to_string(),
            headers,
            via: Source::Ytm,
            label: format!("YouTube Music audio ({})", info["ext"].as_str().unwrap_or("?")),
            deezer_id: None,
        };
        eprintln!("best format: {} {}", source.label, info["acodec"].as_str().unwrap_or("?"));
        let stream = HttpStream::open(&source, None).unwrap();
        let mut playable: Box<dyn rodio::Source<Item = f32> + Send> =
            match Decoder::builder().with_data(stream).build() {
                Ok(d) => Box::new(d),
                Err(rodio::decoder::DecoderError::UnrecognizedFormat) => {
                    let stream = HttpStream::open(&source, None).unwrap();
                    let len = stream.total_len();
                    Box::new(crate::opus_webm::WebmOpusSource::open(stream, len)
                        .expect("valid WebM/Opus audio"))
                }
                Err(e) => panic!("decode failed: {e}"),
            };
        let samples: Vec<f32> = playable.by_ref().take(48000 * 2).collect();
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        eprintln!("decoded {} samples, peak={peak}", samples.len());
        assert!(samples.len() >= 4800, "should decode samples");
        assert!(peak > 0.001, "decoded audio should be non-silent");
    }

    #[test]
    #[ignore = "requires network access to a live dzmedia proxy"]
    fn streams_and_decodes_dzmedia_full_track() {
        use crate::config::Config;
        let cfg = Config::default();
        assert!(cfg.dzmedia_url.is_some(), "dzmedia_url should be set by default");

        let client = reqwest::blocking::Client::new();
        // Daft Punk "Around the World" Deezer track id
        let body = serde_json::json!({
            "formats": ["MP3_320", "MP3_128"],
            "ids": [3129775u32]
        });
        let text = client
            .post(format!("{}/get_url", cfg.dzmedia_url.as_ref().unwrap().trim_end_matches('/')))
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let url = v
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|arr| arr.iter().next())
            .and_then(|item| item.get("media"))
            .and_then(|m| m.as_array())
            .and_then(|arr| arr.iter().next())
            .and_then(|item| item.get("sources"))
            .and_then(|s| s.as_array())
            .and_then(|arr| arr.iter().next())
            .and_then(|s| s.get("url"))
            .and_then(|u| u.as_str())
            .expect("no media URL in dzmedia response")
            .to_string();
        let source = AudioSource {
            url,
            headers: Vec::new(),
            via: Source::Deezer,
            label: "Deezer full track via dzmedia".into(),
            deezer_id: Some(3129775),
        };
        let stream = HttpStream::open(&source, Some(3129775)).unwrap();
        assert!(stream.total_len().unwrap_or(0) > 100_000); // full track, not a 30s preview
        Decoder::builder()
            .with_data(stream)
            .build()
            .expect("valid dzmedia mp3 (decrypted)");
    }
}
