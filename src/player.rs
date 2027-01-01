use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
use thiserror::Error;

use crate::{
    cache::{self, AudioCache, CacheTicket},
    http_stream::HttpStream,
    opus_webm::WebmOpusSource,
    pcm_prefetch::PcmSource,
    sources::AudioSource,
    visualizer::{AudioTap, Spectrum},
};

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("audio download failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("audio stream I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0} returned HTTP {1}")]
    Status(String, u16),
    #[error("{0} returned non-audio data (proxy may have returned an error page or an expired stream URL)")]
    NotAudio(String),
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
    /// (playback generation, active player) — stale generations never mutate state.
    player: Mutex<Option<(u64, Player)>>,
    generation: AtomicU64,
    done: AtomicBool,
    paused: AtomicBool,
    volume_milli: AtomicU32,
    error: Mutex<Option<String>>,
    spectrum: Spectrum,
    sink: Mutex<Option<rodio::stream::MixerDeviceSink>>,
    stream_error: Arc<AtomicBool>,
    /// Active cache ticket, finalized synchronously in `stop()` so a restarted
    /// track immediately sees its freshly downloaded prefix.
    ticket: Arc<Mutex<Option<CacheTicket>>>,
    /// One-shot position to seek to when the next track starts (resume).
    resume_at: Mutex<Duration>,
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
                generation: AtomicU64::new(0),
                done: AtomicBool::new(true),
                paused: AtomicBool::new(false),
                volume_milli: AtomicU32::new((volume.clamp(0.0, 1.0) * 1000.0) as u32),
                error: Mutex::new(None),
                spectrum: Spectrum::default(),
                sink: Mutex::new(None),
                stream_error: Arc::new(AtomicBool::new(false)),
                ticket: Arc::new(Mutex::new(None)),
                resume_at: Mutex::new(Duration::ZERO),
            }),
        }
    }

    /// Live frequency-band levels for the cava-style visualizer.
    pub fn spectrum(&self) -> Spectrum {
        self.inner.spectrum.clone()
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
            if let Some((_, player)) = guard.as_ref() {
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
            .and_then(|g| g.as_ref().map(|(_, p)| p.get_pos()))
            .unwrap_or(Duration::ZERO)
    }

    pub fn seek(&self, pos: Duration) {
        if let Ok(guard) = self.inner.player.lock() {
            if let Some((_, player)) = guard.as_ref() {
                let _ = player.try_seek(pos);
            }
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.error.lock().ok().and_then(|mut e| e.take())
    }

    /// Seek to `pos` once when the next track starts (used to resume playback).
    pub fn set_resume_position(&self, pos: Duration) {
        if let Ok(mut slot) = self.inner.resume_at.lock() {
            *slot = pos;
        }
    }

    fn take_resume_position(&self) -> Duration {
        self.inner
            .resume_at
            .lock()
            .ok()
            .map(|mut slot| std::mem::take(&mut *slot))
            .unwrap_or(Duration::ZERO)
    }

    pub fn toggle_pause(&self) {
        let paused = !self.is_paused();
        self.inner.paused.store(paused, Ordering::SeqCst);
        if let Ok(guard) = self.inner.player.lock() {
            if let Some((_, player)) = guard.as_ref() {
                if paused {
                    player.pause();
                } else {
                    player.play();
                }
            }
        }
    }

    pub fn stop(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::SeqCst);
        self.inner.done.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.inner.player.lock() {
            if let Some((_, player)) = guard.take() {
                player.stop();
            }
        }
        // Flush and publish the downloaded prefix *before* returning, so
        // `play_current` sees it immediately when restarting this track.
        if let Ok(mut slot) = self.inner.ticket.lock() {
            if let Some(ticket) = slot.take() {
                ticket.keep_partial(cache::audio());
            }
        }
    }

    /// Start downloading and playing `source` on a background thread.
    /// `pending` lets playback start instantly from cached bytes and seamlessly
    /// splice into the freshly resolved stream once it arrives.
    pub fn play(
        &self,
        source: AudioSource,
        cache_key: Option<String>,
        pending: Option<PendingStream>,
        on_ready: Option<Box<dyn FnOnce() + Send>>,
    ) {
        let gen = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.done.store(false, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::SeqCst);
        if let Ok(mut e) = self.inner.error.lock() {
            *e = None;
        }
        log::info!("play() gen={gen} label='{}' pending={}", source.label, pending.is_some());
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            if let Err(err) = play_inner(&inner, &source, cache_key, gen, pending, on_ready) {
                log::warn!("play_inner gen={gen} failed: {err}");
                if inner.generation.load(Ordering::SeqCst) == gen {
                    if let Ok(mut e) = inner.error.lock() {
                        *e = Some(err.to_string());
                    }
                    inner.done.store(true, Ordering::SeqCst);
                }
            }
        });
    }
}

/// Freshly resolved audio stream that replaces a cached prefix once it arrives.
pub struct PendingStream {
    pub rx: tokio::sync::oneshot::Receiver<AudioSource>,
    pub cached_path: PathBuf,
    pub cached_len: u64,
    pub expected_fingerprint: String,
}

/// Input stream used by decoders: local cached file, HTTP stream, an HTTP
/// stream mirrored into the song cache, or a cached prefix seamlessly joined
/// to the live HTTP stream.
enum AudioInput {
    File(fs::File),
    Http(HttpStream),
    Caching(cache::CachedReader<HttpStream>),
    Hybrid(HybridInput),
}

impl Read for AudioInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(r) => r.read(buf),
            Self::Http(r) => r.read(buf),
            Self::Caching(r) => r.read(buf),
            Self::Hybrid(r) => r.read(buf),
        }
    }
}

impl Seek for AudioInput {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Self::File(r) => r.seek(pos),
            Self::Http(r) => r.seek(pos),
            Self::Caching(r) => r.seek(pos),
            Self::Hybrid(r) => r.seek(pos),
        }
    }
}

/// Source wrapper that replays samples pulled during format probing.
struct Prefixed {
    prefix: std::vec::IntoIter<f32>,
    inner: Box<dyn Source<Item = f32> + Send>,
}

impl Iterator for Prefixed {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        self.prefix.next().or_else(|| self.inner.next())
    }
}

impl Source for Prefixed {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> std::num::NonZeroU16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> std::num::NonZeroU32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.prefix = Vec::new().into_iter();
        self.inner.try_seek(pos)
    }
}

/// Discard the decoded samples corresponding to a cached prefix when opening
/// the same stream from byte 0, so the live half begins at the exact sample
/// where the cached prefix ended.
struct SkipSamples {
    inner: Box<dyn Source<Item = f32> + Send>,
    remaining: u64,
}

impl SkipSamples {
    fn new(inner: Box<dyn Source<Item = f32> + Send>, remaining: u64) -> Self {
        Self { inner, remaining }
    }
}

impl Iterator for SkipSamples {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        while self.remaining > 0 {
            self.inner.next()?;
            self.remaining -= 1;
        }
        self.inner.next()
    }
}

impl Source for SkipSamples {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> std::num::NonZeroU16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> std::num::NonZeroU32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.remaining = 0;
        self.inner.try_seek(pos)
    }
}

/// Presents `[0..prefix_len)` from the cached prefix file followed by the live
/// HTTP stream, so demuxers always see the container header at byte 0 while
/// the prefix is never re-downloaded.
struct HybridInput {
    prefix: fs::File,
    prefix_len: u64,
    tail: Box<AudioInput>,
    pos: u64,
    total: Option<u64>,
}

impl HybridInput {
    fn open(
        source: &AudioSource,
        cache: &AudioCache,
        cache_key: Option<String>,
        prefix_path: &Path,
        prefix_len: u64,
    ) -> Result<(Self, Option<CacheTicket>), PlayerError> {
        let prefix = fs::File::open(prefix_path)?;
        if prefix.metadata()?.len() < prefix_len {
            return Err(io::Error::other("cached prefix shorter than expected").into());
        }
        let stream = HttpStream::open_from(source, source.deezer_id, prefix_len)?;
        let total = stream.total_len();
        let (tail, ticket) = if let Some(key) = cache_key {
            let fingerprint = source.fingerprint.clone().unwrap_or_default();
            let (reader, ticket) = cache::CachedReader::new_tagged(
                stream,
                cache,
                key,
                &fingerprint,
                prefix_len,
            )?;
            (AudioInput::Caching(reader), Some(ticket))
        } else {
            (AudioInput::Http(stream), None)
        };
        Ok((
            Self { prefix, prefix_len, tail: Box::new(tail), pos: 0, total },
            ticket,
        ))
    }
}

impl Read for HybridInput {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.prefix_len {
            let want = (out.len() as u64).min(self.prefix_len - self.pos) as usize;
            let n = self.prefix.read(&mut out[..want])?;
            if n > 0 {
                self.pos += n as u64;
            }
            return Ok(n);
        }
        let n = self.tail.read(out)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HybridInput {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let end = self.total.unwrap_or(self.prefix_len) as i64;
        let target = match style {
            SeekFrom::Start(v) => v as i64,
            SeekFrom::Current(v) => self.pos as i64 + v,
            SeekFrom::End(v) => end + v,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative seek in hybrid audio stream",
            ));
        }
        let t = target as u64;
        if t <= self.prefix_len {
            if self.pos > self.prefix_len {
                // Reset the tail to the handoff boundary; for a CachedReader
                // this rewinds/truncates the appended cache to prefix_len.
                self.tail.seek(SeekFrom::Start(self.prefix_len))?;
            }
            let p = self.prefix.seek(SeekFrom::Start(t))?;
            self.pos = p;
            Ok(p)
        } else {
            let p = self.tail.seek(SeekFrom::Start(t))?;
            self.pos = p;
            Ok(p)
        }
    }
}

/// Decode a cached prefix first, then seamlessly continue with decoded PCM
/// from the freshly resolved live stream. Both halves are the same container
/// from byte 0, so sample boundaries line up exactly on the handoff.
struct SpliceSource<'a> {
    first: Option<Box<dyn Source<Item = f32> + Send>>,
    first_samples: u64,
    pending: Option<PendingStream>,
    cache: &'a AudioCache,
    cache_key: Option<String>,
    ticket_slot: Arc<Mutex<Option<CacheTicket>>>,
    channels: std::num::NonZeroU16,
    sample_rate: std::num::NonZeroU32,
    total_duration: Option<Duration>,
}

impl<'a> SpliceSource<'a> {
    fn new(
        first: Box<dyn Source<Item = f32> + Send>,
        pending: PendingStream,
        cache: &'a AudioCache,
        cache_key: Option<String>,
        ticket_slot: Arc<Mutex<Option<CacheTicket>>>,
    ) -> Self {
        let channels = first.channels();
        let sample_rate = first.sample_rate();
        let total_duration = first.total_duration();
        Self {
            first: Some(first),
            first_samples: 0,
            pending: Some(pending),
            cache,
            cache_key,
            ticket_slot,
            channels,
            sample_rate,
            total_duration,
        }
    }

    fn switch_to_live(&mut self) -> Option<Box<dyn Source<Item = f32> + Send>> {
        let pending = self.pending.take()?;
        let resolved = pending.rx.blocking_recv().ok()?;
        let key = self.cache_key.clone();
        let same_fmt = resolved.fingerprint.as_deref() == Some(pending.expected_fingerprint.as_str());
        if !same_fmt {
            log::info!("resolved audio format changed; restarting cache handoff");
            if let Some(k) = &key {
                self.cache.remove_partial(k);
            }
        }
        let mut spliced = false;
        let opened = if same_fmt {
            match open_spliced_decoder(
                &resolved,
                self.cache,
                key.clone(),
                &pending.cached_path,
                pending.cached_len,
                self.first_samples,
            ) {
                Ok(ok) => {
                    spliced = true;
                    Ok(ok)
                }
                Err(e) => {
                    log::warn!("spliced live handoff failed ({e}); restarting stream from byte 0");
                    if let Some(k) = &key {
                        self.cache.remove_partial(k);
                    }
                    open_decoder(&resolved, key.clone())
                }
            }
        } else {
            if let Some(k) = &key {
                self.cache.remove_partial(k);
            }
            open_decoder(&resolved, key.clone())
        };
        match opened {
            Ok((mut decoder, ticket)) => {
                if !spliced {
                    let frame_rate =
                        self.channels.get() as f64 * self.sample_rate.get() as f64;
                    let pos = Duration::from_secs_f64(self.first_samples as f64 / frame_rate);
                    if !pos.is_zero() {
                        if let Err(e) = decoder.try_seek(pos) {
                            log::warn!("seek after cache handoff failed: {e}");
                        }
                    }
                }
                *self.ticket_slot.lock().unwrap() = ticket;
                Some(decoder)
            }
            Err(e) => {
                log::warn!("failed to start live handoff: {e}");
                None
            }
        }
    }
}

impl Iterator for SpliceSource<'_> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(first) = self.first.as_mut() {
                if let Some(sample) = first.next() {
                    self.first_samples += 1;
                    return Some(sample);
                }
            }
            self.first = None;
            self.first = Some(self.switch_to_live()?);
        }
    }
}

impl Source for SpliceSource<'_> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> std::num::NonZeroU16 {
        self.channels
    }

    fn sample_rate(&self) -> std::num::NonZeroU32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        use rodio::source::SeekError;
        if let Some(pending) = self.pending.take() {
            // Seeking during the cached-prefix phase: jump straight to the
            // requested position on the live stream instead of continuing from
            // the cached prefix boundary.
            let resolved = pending
                .rx
                .blocking_recv()
                .map_err(|_| SeekError::Other(Arc::new(io::Error::other("live stream unavailable"))))?;
            let (mut decoder, _ticket) = open_decoder(&resolved, None)
                .map_err(|e| SeekError::Other(Arc::new(io::Error::other(e.to_string()))))?;
            decoder.try_seek(pos)?;
            if let Some(t) = self.ticket_slot.lock().unwrap().take() {
                t.keep_partial(self.cache);
            }
            self.first = Some(decoder);
            return Ok(());
        }
        if let Some(first) = self.first.as_mut() {
            first.try_seek(pos)
        } else {
            Err(SeekError::NotSupported {
                underlying_source: "SpliceSource",
            })
        }
    }
}

/// Open a spliced decoder whose input is the cached prefix joined to the live
/// stream. `skip_samples` is the exact number of decoded samples in the prefix.
fn open_spliced_decoder(
    source: &AudioSource,
    cache: &AudioCache,
    cache_key: Option<String>,
    prefix_path: &Path,
    prefix_len: u64,
    skip_samples: u64,
) -> Result<(Box<dyn Source<Item = f32> + Send>, Option<CacheTicket>), PlayerError> {
    let (decoder, ticket) = open_decoder_with(|| {
        HybridInput::open(source, cache, cache_key.clone(), prefix_path, prefix_len).map(
            |(input, ticket)| {
                let total = input.total;
                (AudioInput::Hybrid(input), total, ticket)
            },
        )
    })?;
    let decoder: Box<dyn Source<Item = f32> + Send> = if skip_samples > 0 {
        Box::new(SkipSamples::new(decoder, skip_samples))
    } else {
        decoder
    };
    Ok((decoder, ticket))
}

/// Create a decoder for `source` (WebM/Opus or anything Symphonia supports),
/// optionally mirroring the stream into the song cache.
pub(crate) fn open_decoder(
    source: &AudioSource,
    cache_key: Option<String>,
) -> Result<(Box<dyn Source<Item = f32> + Send>, Option<CacheTicket>), PlayerError> {
    open_decoder_with(|| reopen_input(source, cache_key.clone()))
}

/// Probe from byte 0 (never mid-container) and pick WebM/Opus or Symphonia,
/// falling back to the other decoder when probing fails or yields no PCM.
fn open_decoder_with<F>(
    mut make_input: F,
) -> Result<(Box<dyn Source<Item = f32> + Send>, Option<CacheTicket>), PlayerError>
where
    F: FnMut() -> Result<(AudioInput, Option<u64>, Option<CacheTicket>), PlayerError>,
{
    let (mut input, total, ticket) = make_input()?;
    let mut magic = [0u8; 12];
    let _ = input.read(&mut magic);
    input.seek(SeekFrom::Start(0))?;
    let is_webm = magic.starts_with(b"\x1a\x45\xdf\xa3");
    if is_webm {
        match WebmOpusSource::open(input, total) {
            Ok(decoder) => return Ok((Box::new(decoder), ticket)),
            Err(err) => {
                log::warn!("WebM/Opus decoder failed ({err}); retrying Symphonia");
            }
        }
        drop(ticket);
        let (input, total, ticket) = make_input()?;
        let mut builder = Decoder::builder().with_data(input).with_coarse_seek(true);
        if let Some(len) = total {
            builder = builder.with_byte_len(len);
        }
        return Ok((Box::new(builder.build()?), ticket));
    }
    // Coarse seek avoids `AccurateSeekNotSupported` on streams without a time
    // base and keeps seeks fast on cached files and HTTP Range streams.
    let mut builder = Decoder::builder().with_data(input).with_coarse_seek(true);
    if let Some(len) = total {
        builder = builder.with_byte_len(len);
    }
    match builder.build() {
        Ok(mut decoder) => {
            // Some codecs (e.g. HE-AAC / mp4a.40.5) are recognized by the
            // demuxer but yield zero PCM samples. Detect that here so we can
            // fall back to the WebM/Opus decoder instead of "playing" silence.
            let mut first = Vec::with_capacity(256);
            for sample in decoder.by_ref().take(256) {
                first.push(sample);
            }
            if !first.is_empty() {
                return Ok((Box::new(Prefixed { prefix: first.into_iter(), inner: Box::new(decoder) }), ticket));
            }
        }
        Err(rodio::decoder::DecoderError::UnrecognizedFormat) => {}
        Err(err) => return Err(err.into()),
    }
    // Retry as WebM/Opus with a fresh input, preserving the cache ticket.
    drop(ticket);
    let (input, total, ticket) = make_input()?;
    Ok((Box::new(WebmOpusSource::open(input, total)?), ticket))
}

fn reopen_input(
    source: &AudioSource,
    cache_key: Option<String>,
) -> Result<(AudioInput, Option<u64>, Option<CacheTicket>), PlayerError> {
    if let Some(path) = &source.cached_path {
        let file = fs::File::open(path)?;
        let len = file.metadata().ok().map(|m| m.len());
        return Ok((AudioInput::File(file), len, None));
    }
    let stream = HttpStream::open(source, source.deezer_id)?;
    let len = stream.total_len();
    if let Some(key) = cache_key {
        let fingerprint = source.fingerprint.clone().unwrap_or_default();
        let (reader, ticket) =
            cache::CachedReader::new_tagged(stream, cache::audio(), key, &fingerprint, 0)?;
        Ok((AudioInput::Caching(reader), len, Some(ticket)))
    } else {
        Ok((AudioInput::Http(stream), len, None))
    }
}

/// Open the default output device with a generous buffer (avoids ALSA xrun /
/// `snd_pcm_avail_delay` EIO errors on dmix/PipeWire/PulseAudio) and a custom
/// error callback that signals recovery instead of printing to stderr.
impl Inner {
    fn take_resume_position(&self) -> Duration {
        self.resume_at
            .lock()
            .ok()
            .map(|mut slot| std::mem::take(&mut *slot))
            .unwrap_or(Duration::ZERO)
    }

    /// Open the default output device with a generous buffer (avoids ALSA xrun /
    /// `snd_pcm_avail_delay` EIO errors) and a custom error callback that
    /// signals recovery instead of printing to stderr.
    fn open_sink(&self) -> Result<rodio::stream::MixerDeviceSink, PlayerError> {
        let errored = self.stream_error.clone();
        let builder = DeviceSinkBuilder::from_default_device()
            .map_err(|e| PlayerError::Sink(e.to_string()))?
            .with_buffer_size(rodio::cpal::BufferSize::Fixed(8192))
            .with_error_callback(move |err| {
                log::warn!("audio stream error: {err}");
                errored.store(true, Ordering::SeqCst);
            });
        let mut sink = builder
            .open_sink_or_fallback()
            .map_err(|e| PlayerError::Sink(e.to_string()))?;
        sink.log_on_drop(false);
        Ok(sink)
    }
}

fn finish_ticket(slot: &Arc<Mutex<Option<CacheTicket>>>, action: &str) {
    let Some(ticket) = slot.lock().unwrap().take() else { return };
    log::info!("cache ticket {action}");
    match action {
        "commit" => ticket.commit(cache::audio()),
        "keep" => ticket.keep_partial(cache::audio()),
        _ => ticket.abort(cache::audio()),
    }
}

fn play_inner(
    inner: &Inner,
    source: &AudioSource,
    cache_key: Option<String>,
    gen: u64,
    mut pending: Option<PendingStream>,
    mut on_ready: Option<Box<dyn FnOnce() + Send>>,
) -> Result<(), PlayerError> {
    let current = || inner.generation.load(Ordering::SeqCst) == gen;
    if !current() {
        return Ok(());
    }
    // Keep the ALSA/WASAPI sink open across tracks so switching songs doesn't
    // close and reopen the device mid-transition.
    let mut sink_guard = inner
        .sink
        .lock()
        .map_err(|_| PlayerError::Sink("sink lock poisoned".into()))?;
    if sink_guard.is_none() {
        *sink_guard = Some(inner.open_sink()?);
    }
    let mut resume_at = inner.take_resume_position();
    let mut last_err = String::new();
    for attempt in 0..4 {
        if !current() {
            finish_ticket(&inner.ticket, "keep");
            return Ok(());
        }
        inner.stream_error.store(false, Ordering::SeqCst);
        finish_ticket(&inner.ticket, "abort");
        let decode_started = Instant::now();
        let (decoder, new_ticket) = open_decoder(
            source,
            if resume_at.is_zero() { cache_key.clone() } else { None },
        )?;
        log::info!("decoder opened gen={gen} in {:?} label='{}'", decode_started.elapsed(), source.label);
        *inner.ticket.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? = new_ticket;
        if !current() {
            finish_ticket(&inner.ticket, "keep");
            return Ok(());
        }
        let base: Box<dyn Source<Item = f32> + Send> = match pending.take() {
            Some(p) => Box::new(SpliceSource::new(
                decoder,
                p,
                cache::audio(),
                cache_key.clone(),
                inner.ticket.clone(),
            )),
            None => decoder,
        };
        // Decode/analyze on a background thread so the OS audio callback only
        // reads ready PCM from memory, eliminating startup and mid-song stutter.
        let preroll_started = Instant::now();
        let tapped = AudioTap::new(base, inner.spectrum.clone());
        let playable: Box<dyn Source<Item = f32> + Send> =
            Box::new(PcmSource::spawn(Box::new(tapped)));
        log::info!("PCM preroll ready gen={gen} in {:?}", preroll_started.elapsed());
        let player = Player::connect_new(sink_guard.as_ref().unwrap().mixer());
        player.set_volume(inner.volume_milli.load(Ordering::Relaxed) as f32 / 1000.0);
        if inner.paused.load(Ordering::SeqCst) {
            player.pause();
        }
        player.append(playable);
        if !resume_at.is_zero() {
            let _ = player.try_seek(resume_at);
        }
        *inner.player.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? =
            Some((gen, player));
        if let Some(cb) = on_ready.take() {
            cb();
        }

        let recovery_pos = loop {
            if !current() {
                break None;
            }
            if inner.stream_error.load(Ordering::SeqCst) {
                let pos = inner
                    .player
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().filter(|(pg, _)| *pg == gen).map(|(_, p)| p.get_pos()));
                *inner.player.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? = None;
                break pos;
            }
            let empty = inner
                .player
                .lock()
                .ok()
                .and_then(|g| g.as_ref().filter(|(pg, _)| *pg == gen).map(|(_, p)| p.empty()))
                .unwrap_or(true);
            if empty {
                *inner.player.lock().map_err(|_| PlayerError::Sink("lock poisoned".into()))? = None;
                if current() {
                    inner.paused.store(false, Ordering::SeqCst);
                    inner.done.store(true, Ordering::SeqCst);
                    finish_ticket(&inner.ticket, "commit");
                } else {
                    finish_ticket(&inner.ticket, "keep");
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(80));
        };
        if !current() {
            finish_ticket(&inner.ticket, "keep");
            return Ok(());
        }
        if let Some(pos) = recovery_pos {
            resume_at = pos;
        }
        if attempt + 1 < 4 {
            log::warn!("audio stream interrupted; recreating sink and resuming at {resume_at:?}");
            *sink_guard = None;
            *sink_guard = match inner.open_sink() {
                Ok(s) => Some(s),
                Err(e) => {
                    last_err = e.to_string();
                    std::thread::sleep(Duration::from_millis(250 * (attempt + 1) as u64));
                    continue;
                }
            };
            std::thread::sleep(Duration::from_millis(250 * (attempt + 1) as u64));
        } else {
            finish_ticket(&inner.ticket, "abort");
            return Err(PlayerError::Sink(format!(
                "audio output failed repeatedly ({last_err})"
            )));
        }
    }
    finish_ticket(&inner.ticket, "abort");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Source;

    #[test]
    #[ignore = "requires network access to public YouTube proxies"]
    fn seek_updates_position_on_real_stream() {
        use crate::config::{AudioQuality, Config};
        use std::time::Duration;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = Config {
            source: Source::Ytm,
            audio_quality: AudioQuality::Best,
            ..Default::default()
        };
        let track = crate::spotify::TrackInfo {
            uri: "spotify:track:seek-test".into(),
            name: "Around the World".into(),
            artists: vec!["Daft Punk".into()],
            artist_uris: Vec::new(),
            album: "Homework".into(),
            album_uri: None,
            cover_url: None,
            isrc: None,
            duration_ms: 430_000,
        };
        let src = rt
            .block_on(crate::sources::resolve(&reqwest::Client::new(), &track, Source::Ytm, &cfg))
            .expect("resolve");
        let player = AudioPlayer::new(0.8);
        player.play(src, None, None, None);
        std::thread::sleep(Duration::from_secs(3));
        let before = player.position();
        player.seek(Duration::from_secs(30));
        std::thread::sleep(Duration::from_secs(2));
        let after = player.position();
        eprintln!("seek position: {before:?} -> {after:?}, error={:?}", player.last_error());
        player.stop();
        assert!(after >= Duration::from_secs(25), "position should follow seek");
    }

    #[test]
    #[ignore = "requires network access to public YouTube proxies"]
    fn cold_start_ytm_timing() {
        use crate::config::{AudioQuality, Config};
        use std::time::Instant;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = Config {
            source: Source::Ytm,
            audio_quality: AudioQuality::Best,
            ..Default::default()
        };
        let track = crate::spotify::TrackInfo {
            uri: "spotify:track:cold-start-timing".into(),
            name: "Around the World".into(),
            artists: vec!["Daft Punk".into()],
            artist_uris: Vec::new(),
            album: "Homework".into(),
            album_uri: None,
            cover_url: None,
            isrc: None,
            duration_ms: 430_000,
        };
        let t0 = Instant::now();
        let src = rt
            .block_on(crate::sources::resolve(&reqwest::Client::new(), &track, Source::Ytm, &cfg))
            .expect("resolve");
        eprintln!("resolve: {:?}", t0.elapsed());
        let t1 = Instant::now();
        let (decoder, _) = open_decoder(&src, None).expect("open_decoder");
        eprintln!("open_decoder: {:?}", t1.elapsed());
        let t2 = Instant::now();
        let tapped = AudioTap::new(decoder, crate::visualizer::Spectrum::default());
        let pcm = PcmSource::spawn(Box::new(tapped));
        eprintln!("pcm_preroll: {:?}, total: {:?}", t2.elapsed(), t0.elapsed());
        let mut pcm = pcm;
        let t3 = Instant::now();
        let first = pcm.next();
        eprintln!("first_sample: {:?} ({}), total: {:?}", t3.elapsed(), first.is_some(), t0.elapsed());
        assert!(first.is_some());
    }

    #[test]
    #[ignore = "requires network access to public YouTube proxies"]
    fn stop_publishes_partial_cache_immediately() {
        use crate::config::{AudioQuality, Config};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = Config {
            source: Source::Ytm,
            audio_quality: AudioQuality::Best,
            ..Default::default()
        };
        let _ = cache::init(&cfg);
        let track = crate::spotify::TrackInfo {
            uri: "spotify:track:stop-flush-test".into(),
            name: "Around the World".into(),
            artists: vec!["Daft Punk".into()],
            artist_uris: Vec::new(),
            album: "Homework".into(),
            album_uri: None,
            cover_url: None,
            isrc: None,
            duration_ms: 430_000,
        };
        let src = rt
            .block_on(crate::sources::resolve(&reqwest::Client::new(), &track, Source::Ytm, &cfg))
            .expect("resolve YTM");
        let fp = src.fingerprint.clone().expect("fingerprint");
        let key = cache::audio().key(&track.uri, "best", "ytm");

        let (mut decoder, ticket) = open_decoder(&src, Some(key.clone())).expect("open decoder");
        use rodio::Source as _;
        // Pull enough audio to exceed the minimum reusable prefix.
        for _ in 0..900_000 {
            if decoder.next().is_none() {
                break;
            }
        }
        let player = AudioPlayer::new(0.8);
        *player.inner.ticket.lock().unwrap() = ticket;
        drop(decoder);

        assert!(cache::audio().partial(&key).is_none(), "sidecar written only on stop/keep");
        player.stop();
        let (_, len, got_fp) = cache::audio().partial(&key).expect("partial published synchronously by stop()");
        eprintln!("stop published {len} bytes with fingerprint {got_fp}");
        assert!(len >= 128 * 1024);
        assert_eq!(got_fp, fp);
        cache::audio().remove_partial(&key);
    }

    #[test]
    #[ignore = "requires network access to public YouTube proxies"]
    fn splices_cached_prefix_into_live_stream() {
        use crate::config::{AudioQuality, Config};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = Config {
            source: Source::Ytm,
            audio_quality: AudioQuality::Best,
            ..Default::default()
        };
        let _ = cache::init(&cfg);
        let track = crate::spotify::TrackInfo {
            uri: "spotify:track:splice-test".into(),
            name: "Around the World".into(),
            artists: vec!["Daft Punk".into()],
            artist_uris: Vec::new(),
            album: "Homework".into(),
            album_uri: None,
            cover_url: None,
            isrc: None,
            duration_ms: 430_000,
        };
        let client = reqwest::Client::new();
        let src = rt
            .block_on(crate::sources::resolve(&client, &track, Source::Ytm, &cfg))
            .expect("resolve YTM");
        let fp = src.fingerprint.clone().expect("fingerprint");
        let key = cache::audio().key(&track.uri, "best", "ytm");

        // Simulate stopping after ~160 KB of cached audio.
        let prefix_len = 160 * 1024u64;
        let (part_path, cached_len) = rt.block_on(async {
            tokio::task::spawn_blocking({
                let src = src.clone();
                let key = key.clone();
                let fp = fp.clone();
                move || {
                    use std::io::Read;
                    let stream = HttpStream::open(&src, None).unwrap();
                    let (mut reader, ticket) = cache::CachedReader::new_tagged(
                        stream,
                        cache::audio(),
                        key,
                        &fp,
                        0,
                    )
                    .unwrap();
                    let mut buf = vec![0u8; prefix_len as usize];
                    reader.read_exact(&mut buf).unwrap();
                    drop(reader);
                    ticket.keep_partial(cache::audio());
                    let (path, len, got_fp) = cache::audio().partial(&cache::audio().key(&track.uri, "best", "ytm")).unwrap();
                    assert_eq!(got_fp, fp);
                    (path, len)
                }
            })
            .await
            .unwrap()
        });
        assert!(cached_len >= prefix_len);

        let partial = AudioSource {
            url: String::new(),
            headers: Vec::new(),
            via: Source::Ytm,
            label: "cached prefix".into(),
            deezer_id: None,
            cached_path: Some(part_path.clone()),
            fingerprint: Some(fp.clone()),
        };
        let (stream_tx, stream_rx) = tokio::sync::oneshot::channel();
        let _ = stream_tx.send(src);
        let ticket_slot = Arc::new(Mutex::new(None));
        let pending = PendingStream {
            rx: stream_rx,
            cached_path: part_path,
            cached_len,
            expected_fingerprint: fp,
        };
        let (mut base, _) = open_decoder(&partial, Some(key.clone())).expect("prefix decoder");
        use rodio::Source as _;
        // The cached prefix alone must yield over a second of PCM so playback
        // starts instantly, before the live stream resolves.
        let mut prefix_samples = 0;
        for _ in 0..100_000 {
            if base.next().is_some() {
                prefix_samples += 1;
            } else {
                break;
            }
        }
        eprintln!("cached prefix decoded {prefix_samples} samples");
        assert!(prefix_samples > 44_100, "prefix must produce >1s of audio");
        let (mut base, _) = open_decoder(&partial, Some(key.clone())).expect("prefix decoder");
        let mut splice = SpliceSource::new(base, pending, cache::audio(), Some(key), ticket_slot.clone());
        let mut total = 0;
        let mut peak = 0.0f32;
        for _ in 0..2_000_000 {
            if let Some(s) = splice.next() {
                total += 1;
                peak = peak.max(s.abs());
            } else {
                break;
            }
        }
        eprintln!("spliced {total} samples, peak={peak}");
        assert!(total > 1_000_000, "should continue past cached prefix");
        assert!(peak > 0.001, "spliced audio should be non-silent");
        assert!(ticket_slot.lock().unwrap().is_some(), "live half cache ticket should be active");
    }

    /// Deterministic regression for encrypted Deezer FLAC cached-prefix handoff.
    /// The container header only exists at byte 0, so probing at the cached
    /// byte offset produced garbage/MP3 junk warnings and WebM codec errors.
    /// Uses a loopback HTTP server serving BF_CBC_STRIPE-encrypted PCM WAV.
    #[test]
    fn splices_encrypted_cached_prefix_from_container_header() {
        use std::io::{Read, Write};
        use blowfish::Blowfish;
        use byteorder::BigEndian;
        use cipher::array::Array;
        use cipher::{BlockCipherEncrypt, KeyInit};

        let track_id = 2673107122u64;
        let fp = format!("deezer:{track_id}:FLAC:true");
        let frames = 40_000usize; // ~1.8s stereo 16-bit PCM (> 128 KB)
        let data_len = frames * 4;
        let mut plain = Vec::with_capacity(44 + data_len);
        plain.extend_from_slice(b"RIFF");
        plain.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
        plain.extend_from_slice(b"WAVEfmt ");
        plain.extend_from_slice(&16u32.to_le_bytes());
        plain.extend_from_slice(&1u16.to_le_bytes()); // PCM
        plain.extend_from_slice(&2u16.to_le_bytes()); // stereo
        plain.extend_from_slice(&44_100u32.to_le_bytes());
        plain.extend_from_slice(&(44_100 * 4u32).to_le_bytes());
        plain.extend_from_slice(&4u16.to_le_bytes());
        plain.extend_from_slice(&16u16.to_le_bytes());
        plain.extend_from_slice(b"data");
        plain.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..frames {
            let l = ((i as f32 * 0.02).sin() * 20_000.0) as i16;
            let r = ((i as f32 * 0.031).sin() * 20_000.0) as i16;
            plain.extend_from_slice(&l.to_le_bytes());
            plain.extend_from_slice(&r.to_le_bytes());
        }

        // Encrypt every third 2048-byte stripe with Deezer's BF_CBC_STRIPE.
        let mut wav = plain.clone();
        let key = crate::http_stream::track_key(track_id);
        for (idx, chunk) in wav
            .chunks_mut(crate::http_stream::STRIPE)
            .enumerate()
        {
            if idx % 3 != 0 || chunk.len() != crate::http_stream::STRIPE {
                continue;
            }
            let mut cipher = Blowfish::<BigEndian>::new_from_slice(&key).unwrap();
            let mut prev = crate::http_stream::CIPHER_IV;
            for i in (0..crate::http_stream::STRIPE).step_by(8) {
                let mut block: [u8; 8] = chunk[i..i + 8].try_into().unwrap();
                for j in 0..8 {
                    block[j] ^= prev[j];
                }
                #[allow(deprecated)]
                cipher.encrypt_block(Array::from_mut_slice(&mut block));
                chunk[i..i + 8].copy_from_slice(&block);
                prev = block;
            }
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = wav.clone();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut req = [0u8; 2048];
                let n = stream.read(&mut req).unwrap_or(0);
                let text = String::from_utf8_lossy(&req[..n]).to_ascii_lowercase();
                let start = text
                    .lines()
                    .find_map(|l| {
                        l.trim()
                            .strip_prefix("range: bytes=")
                            .and_then(|v| v.trim().trim_end_matches('-').parse::<usize>().ok())
                    })
                    .unwrap_or(0)
                    .min(served.len());
                let end = served.len();
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{end}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    end.saturating_sub(1),
                    end - start
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&served[start..end]);
                let _ = stream.flush();
            }
        });

        let cache_dir = std::env::temp_dir().join(format!("rustify-splice-test-{}", cache::now_secs()));
        let ac = AudioCache::for_test(cache_dir.clone(), 16);
        let key = ac.key("spotify:track:encrypted-splice-test", "best", "deezer");
        ac.remove_partial(&key);
        let prefix_len = 132 * 1024u64; // stripe-aligned, > MIN_PARTIAL_BYTES, mid-container
        {
            let (mut reader, ticket) = cache::CachedReader::new_tagged(
                std::io::Cursor::new(plain[..prefix_len as usize].to_vec()),
                &ac,
                key.clone(),
                &fp,
                0,
            )
            .unwrap();
            let mut buf = vec![0u8; prefix_len as usize];
            reader.read_exact(&mut buf).unwrap();
            if buf != plain[..prefix_len as usize] {
                let pos = buf.iter().zip(&plain).position(|(a, b)| a != b).unwrap_or(0);
                panic!("decrypted prefix mismatch at {pos} (stripe {}): got {:02x?} want {:02x?}", pos / crate::http_stream::STRIPE, &buf[pos..pos+16], &plain[pos..pos+16]);
            }
            drop(reader);
            ticket.keep_partial(&ac);
        }
        let (part_path, got_len, got_fp) = ac.partial(&key).expect("cached prefix");
        assert_eq!(got_len, prefix_len);
        assert_eq!(got_fp, fp);

        let reference: Vec<f32> = Decoder::builder()
            .with_data(std::io::Cursor::new(plain.clone()))
            .with_hint("wav")
            .build()
            .unwrap()
            .collect();
        let partial = AudioSource {
            url: String::new(),
            headers: Vec::new(),
            via: Source::Deezer,
            label: "cached prefix".into(),
            deezer_id: None,
            cached_path: Some(part_path.clone()),
            fingerprint: Some(fp.clone()),
        };
        use rodio::Source as _;
        let (prefix_decoder, _) = open_decoder(&partial, None).expect("prefix decoder");
        let prefix_samples: Vec<f32> = prefix_decoder.collect();
        assert!(prefix_samples.len() > 44_100, "prefix must hold >1s of PCM");
        assert_eq!(
            &prefix_samples[..],
            &reference[..prefix_samples.len()],
            "decrypted prefix does not match full stream"
        );

        let src = AudioSource {
            url: format!("http://{addr}/audio"),
            headers: Vec::new(),
            via: Source::Deezer,
            label: "Deezer full track via test (FLAC)".into(),
            deezer_id: Some(track_id),
            cached_path: None,
            fingerprint: Some(fp.clone()),
        };
        let (stream_tx, stream_rx) = tokio::sync::oneshot::channel();
        let _ = stream_tx.send(src);
        let ticket_slot = Arc::new(Mutex::new(None));
        let pending = PendingStream {
            rx: stream_rx,
            cached_path: part_path,
            cached_len: prefix_len,
            expected_fingerprint: fp,
        };
        let (base, _) = open_decoder(&partial, None).expect("prefix decoder");
        let mut splice = SpliceSource::new(base, pending, &ac, Some(key.clone()), ticket_slot.clone());
        let spliced: Vec<f32> = splice.by_ref().collect();
        assert_eq!(spliced.len(), reference.len(), "handoff changed sample count");
        let mismatch = spliced
            .iter()
            .zip(&reference)
            .position(|(a, b)| a != b)
            .unwrap_or(spliced.len());
        assert_eq!(mismatch, spliced.len(), "sample mismatch at {mismatch}");
        let ticket = ticket_slot.lock().unwrap().take().expect("live cache ticket");
        ticket.keep_partial(&ac);
        let (part, len, _) = ac.partial(&key).expect("appended full prefix");
        assert_eq!(len, plain.len() as u64);
        assert_eq!(fs::read(part).unwrap(), plain, "appended cache differs from stream");
        drop(server);
        let _ = fs::remove_dir_all(cache_dir);
    }

    /// Seeking a fully cached song must never terminate the PCM stream.
    #[test]
    fn seek_cached_file_keeps_playing() {
        use crate::visualizer::Spectrum;
        use rodio::Source as _;
        let frames = 44_100 * 4usize;
        let data_len = frames * 4;
        let mut wav = Vec::with_capacity(44 + data_len);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100 * 4u32).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..frames {
            let s = ((i as f32 * 0.03).sin() * 20_000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let dir = std::env::temp_dir().join(format!("rustify-seek-test-{}", cache::now_secs()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.audio");
        fs::write(&path, &wav).unwrap();
        let src = AudioSource {
            url: String::new(),
            headers: Vec::new(),
            via: Source::Deezer,
            label: "cached song".into(),
            deezer_id: None,
            cached_path: Some(path),
            fingerprint: None,
        };
        let (mut decoder, _) = open_decoder(&src, None).expect("open cached wav");
        assert!(decoder.by_ref().take(64).count() > 0);
        decoder
            .try_seek(Duration::from_secs(1))
            .expect("seeking a cached file must succeed");
        assert!(decoder.by_ref().take(64).count() > 0, "playback stopped after seek");

        // Exercise the same AudioTap -> PcmSource chain used by the player.
        let (decoder, _) = open_decoder(&src, None).expect("open cached wav");
        let tapped = AudioTap::new(decoder, Spectrum::default());
        let mut pcm = PcmSource::spawn(Box::new(tapped));
        assert!(pcm.next().is_some());
        for pos in [Duration::from_secs(2), Duration::from_millis(500)] {
            pcm.try_seek(pos).unwrap();
            let samples: Vec<f32> = pcm.by_ref().take(4096).collect();
            assert!(samples.len() > 1000, "playback stopped after seek to {pos:?}");
            assert!(samples.iter().any(|s| s.abs() > 0.01), "silent after seek to {pos:?}");
            assert!(pcm.seek_error().is_none());
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "requires network access to Deezer"]
    fn caches_streamed_audio_to_disk() {
        use std::io::Read;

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
            cached_path: None, fingerprint: None,
        };
        let dir = std::env::temp_dir().join(format!("rustify-audio-cache-{}", cache::now_secs()));
        let ac = cache::AudioCache::for_test(dir.clone(), 16);
        let (mut reader, ticket) =
            cache::CachedReader::new(HttpStream::open(&source, None).unwrap(), &ac, "preview".into())
                .unwrap();
        let mut cached = Vec::new();
        reader.read_to_end(&mut cached).unwrap();
        drop(reader);
        ticket.commit(&ac);

        let saved = fs::read(dir.join("preview.audio")).unwrap();
        assert_eq!(saved, cached);
        assert!(saved.len() > 100_000);
        Decoder::builder()
            .with_data(fs::File::open(dir.join("preview.audio")).unwrap())
            .build()
            .expect("cached audio should decode");
        fs::remove_dir_all(dir).unwrap();
    }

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
            cached_path: None, fingerprint: None,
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
            cached_path: None, fingerprint: None,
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
            cached_path: None, fingerprint: None,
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
    #[ignore = "requires network access and yt-dlp"]
    fn streams_and_decodes_ytm_low_quality() {
        use crate::config::{AudioQuality, Config};

        let cfg = Config {
            audio_quality: AudioQuality::Low,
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
                AudioQuality::Low.ytdlp_format(),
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
            label: format!("YouTube Music audio ({})", info["ext"].as_str().unwrap_or("?")),
            deezer_id: None,
            cached_path: None, fingerprint: None,
        };
        eprintln!(
            "low format: {} {} {}",
            source.label,
            info["acodec"].as_str().unwrap_or("?"),
            info["abr"].as_f64().unwrap_or(0.0)
        );
        let (mut playable, _) = open_decoder(&source, None).expect("valid low-quality YTM audio");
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
            cached_path: None, fingerprint: None,
        };
        let stream = HttpStream::open(&source, Some(3129775)).unwrap();
        assert!(stream.total_len().unwrap_or(0) > 100_000); // full track, not a 30s preview
        Decoder::builder()
            .with_data(stream)
            .build()
            .expect("valid dzmedia mp3 (decrypted)");
    }
}
