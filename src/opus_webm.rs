use std::{
    io::{self, Read, Seek},
    num::{NonZeroU16, NonZeroU32},
    sync::{Arc, Mutex},
    time::Duration,
};

use opus_decoder::OpusDecoder;
use rodio::{source::SeekError, Source};
use symphonia::{
    core::{
        codecs::CODEC_TYPE_OPUS,
        errors::Error as SymphoniaError,
        formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
        io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
        probe::Hint,
        units::Time,
    },
    default::get_probe,
};

use crate::player::PlayerError;

/// Adapt any `Read + Seek + Send` stream to Symphonia's `Send + Sync` MediaSource.
struct SyncMedia<R> {
    inner: Mutex<R>,
    len: u64,
}

impl<R: Read + Seek + Send> MediaSource for SyncMedia<R> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl<R: Read + Seek> Read for SyncMedia<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.lock().map_err(|_| io::Error::other("media lock poisoned"))?.read(buf)
    }
}

impl<R: Read + Seek> Seek for SyncMedia<R> {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.lock().map_err(|_| io::Error::other("media lock poisoned"))?.seek(pos)
    }
}

/// A rodio `Source` that demuxes WebM/Matroska via Symphonia and decodes
/// Opus packets with the pure-Rust `opus-decoder` crate. This lets rustify
/// play YouTube Music's higher-bitrate Opus/WebM streams without ffmpeg.
pub struct WebmOpusSource {
    format: Box<dyn FormatReader>,
    track_id: u32,
    decoder: OpusDecoder,
    channels: NonZeroU16,
    sample_rate: NonZeroU32,
    scratch: Vec<f32>,
    buf: Vec<f32>,
    pos: usize,
    done: bool,
}

impl WebmOpusSource {
    pub fn open<R: Read + Seek + Send + 'static>(
        input: R,
        byte_len: Option<u64>,
    ) -> Result<Self, PlayerError> {
        let mut hint = Hint::new();
        hint.with_extension("webm");
        let mss = MediaSourceStream::new(
            Box::new(SyncMedia {
                inner: Mutex::new(input),
                len: byte_len.unwrap_or(u64::MAX),
            }) as Box<dyn MediaSource>,
            MediaSourceStreamOptions {
                buffer_len: 64 * 1024,
            },
        );
        let probed = get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .map_err(|e| {
                log::warn!("webm probe failed: {e:?}");
                PlayerError::Rodio(rodio::decoder::DecoderError::UnrecognizedFormat)
            })?;
        let track = probed
            .format
            .default_track()
            .or_else(|| probed.format.tracks().first())
            .ok_or(PlayerError::Rodio(rodio::decoder::DecoderError::NoStreams))?;
        let track_id = track.id;
        let codec = track.codec_params.codec;
        let sample_rate = NonZeroU32::new(track.codec_params.sample_rate.unwrap_or(48_000))
            .ok_or(PlayerError::Rodio(rodio::decoder::DecoderError::UnrecognizedFormat))?;
        let channels = NonZeroU16::new(track.codec_params.channels.map(|c| c.count() as u16).unwrap_or(2))
            .ok_or(PlayerError::Rodio(rodio::decoder::DecoderError::UnrecognizedFormat))?;
        if codec != CODEC_TYPE_OPUS {
            log::warn!("webm track codec {codec:?} is not Opus");
            return Err(PlayerError::Rodio(rodio::decoder::DecoderError::UnrecognizedFormat));
        }
        let decoder = OpusDecoder::new(sample_rate.get(), channels.get() as usize)
            .map_err(|e| PlayerError::Rodio(rodio::decoder::DecoderError::IoError(e.to_string())))?;
        let scratch = vec![0.0f32; decoder.max_frame_size_per_channel() * channels.get() as usize];
        Ok(Self {
            format: probed.format,
            track_id,
            decoder,
            channels,
            sample_rate,
            scratch,
            buf: Vec::new(),
            pos: 0,
            done: false,
        })
    }

    fn refill(&mut self) -> bool {
        loop {
            match self.format.next_packet() {
                Ok(packet) => {
                    if packet.track_id() != self.track_id {
                        continue;
                    }
                    // opus-decoder has a few debug-mode overflow panics on unusual
                    // CELT packets; catch them so one bad packet never kills the
                    // PCM prefetch thread (or hangs playback).
                    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.decoder.decode_float(&packet.data, &mut self.scratch, false)
                    }));
                    match decoded {
                        Ok(Ok(n)) => {
                            let len = n * self.channels.get() as usize;
                            self.buf.clear();
                            self.buf.extend_from_slice(&self.scratch[..len]);
                            self.pos = 0;
                            return true;
                        }
                        Ok(Err(err)) => {
                            log::warn!("opus decode error: {err}");
                            continue;
                        }
                        Err(_) => {
                            log::warn!("opus decoder panicked on a packet; skipping");
                            continue;
                        }
                    }
                }
                Err(SymphoniaError::IoError(e))
                    if e.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    self.done = true;
                    return false;
                }
                Err(err) => {
                    // Truncated cached prefixes normally end with an EOF /
                    // "past master element" error when the handoff is reached.
                    log::debug!("webm demux ended: {err}");
                    self.done = true;
                    return false;
                }
            }
        }
    }
}

impl Iterator for WebmOpusSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.pos < self.buf.len() {
                let sample = self.buf[self.pos];
                self.pos += 1;
                return Some(sample);
            }
            if self.done || !self.refill() {
                return None;
            }
        }
    }
}

impl Source for WebmOpusSource {
    fn current_span_len(&self) -> Option<usize> {
        let remaining = self.buf.len().saturating_sub(self.pos);
        let ch = self.channels.get() as usize;
        Some(remaining / ch * ch)
    }

    fn channels(&self) -> NonZeroU16 {
        self.channels
    }

    fn sample_rate(&self) -> NonZeroU32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let secs = pos.as_secs_f64();
        let time = Time::new(secs.trunc() as u64, secs.fract());
        self.format
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| SeekError::Other(Arc::new(e)))?;
        self.decoder.reset();
        self.buf.clear();
        self.pos = 0;
        self.done = false;
        Ok(())
    }
}
