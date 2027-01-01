use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use rodio::{source::SeekError, Source};

/// Seconds of decoded PCM buffered ahead of the audio callback.
const BUFFER_SECONDS: usize = 3;
/// Fraction of a second of decoded PCM ready before playback starts.
/// The background worker keeps filling to `BUFFER_SECONDS` during playback, so
/// only a small preroll is needed to avoid blocking the first audio callback.
const PREROLL_SECONDS: f32 = 0.25;
const BATCH_SAMPLES: usize = 4096;

struct State {
    samples: VecDeque<f32>,
    capacity: usize,
    low_watermark: usize,
    channels: u16,
    sample_rate: u32,
    total_duration: Option<Duration>,
    eof: bool,
    stopped: bool,
    seek: Option<Duration>,
    seek_done: bool,
    seek_error: Option<Arc<dyn std::error::Error + Send + Sync + 'static>>,
}

/// Pulls decoded PCM on a background thread so the OS audio callback only ever
/// pops ready samples from memory — never waiting on HTTP, decryption, cache
/// writes, or codec initialization. This eliminates startup/mid-song stutter.
pub struct PcmSource {
    state: Arc<(Mutex<State>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl PcmSource {
    pub fn spawn(mut decoder: Box<dyn Source<Item = f32> + Send>) -> Self {
        let channels = decoder.channels().get();
        let sample_rate = decoder.sample_rate().get();
        let total_duration = decoder.total_duration();
        let frame_rate = (channels as usize * sample_rate as usize).max(1);
        let capacity = (frame_rate * BUFFER_SECONDS).max(BATCH_SAMPLES * 4);
        let preroll = ((frame_rate as f32 * PREROLL_SECONDS) as usize)
            .min(capacity / 2)
            .max(BATCH_SAMPLES);
        let state = Arc::new((
            Mutex::new(State {
                samples: VecDeque::with_capacity(capacity),
                capacity,
                low_watermark: capacity / 2,
                channels,
                sample_rate,
                total_duration,
                eof: false,
                stopped: false,
                seek: None,
                seek_done: false,
                seek_error: None,
            }),
            Condvar::new(),
        ));
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            let (lock, cv) = &*worker_state;
            let mut batch = Vec::with_capacity(BATCH_SAMPLES);
            loop {
                let mut s = lock.lock().unwrap();
                if let Some(pos) = s.seek.take() {
                    s.samples.clear();
                    s.eof = false;
                    s.seek_done = false;
                    drop(s);
                    let res = decoder
                        .try_seek(pos)
                        .map_err(|e| Arc::new(io::Error::other(e.to_string()))
                            as Arc<dyn std::error::Error + Send + Sync + 'static>);
                    let mut s = lock.lock().unwrap();
                    s.samples.clear();
                    s.seek_error = res.err();
                    s.seek_done = true;
                    cv.notify_all();
                    continue;
                }
                if s.stopped {
                    break;
                }
                if s.samples.len() >= s.capacity || s.eof {
                    let (guard, _) = cv.wait_timeout(s, Duration::from_millis(100)).unwrap();
                    s = guard;
                    continue;
                }
                drop(s);

                batch.clear();
                let pulled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    for _ in 0..BATCH_SAMPLES {
                        match decoder.next() {
                            Some(sample) => batch.push(sample),
                            None => break,
                        }
                    }
                    true
                }));
                if pulled.is_err() {
                    log::warn!("decoder panicked; ending playback cleanly");
                    let mut s = lock.lock().unwrap();
                    s.eof = true;
                    cv.notify_all();
                    break;
                }
                let short = batch.len() < BATCH_SAMPLES;
                let mut s = lock.lock().unwrap();
                if s.stopped || s.seek.is_some() {
                    batch.clear();
                    continue;
                }
                s.samples.extend(batch.drain(..));
                if short {
                    s.eof = true;
                }
                cv.notify_all();
            }
        });

        // Pre-roll decoded audio before handing the source to rodio, so the
        // first output callback is guaranteed to have PCM available immediately.
        let deadline = Instant::now() + Duration::from_millis(3000);
        let (lock, cv) = &*state;
        let mut s = lock.lock().unwrap();
        while s.samples.len() < preroll && !s.eof && !s.stopped && Instant::now() < deadline {
            let (guard, _) = cv.wait_timeout(s, Duration::from_millis(50)).unwrap();
            s = guard;
        }
        drop(s);

        Self {
            state,
            worker: Some(worker),
        }
    }
}

impl Drop for PcmSource {
    fn drop(&mut self) {
        // Signal the worker to exit; don't join here because `stop()` may run
        // on the UI thread while the decoder is blocked on a network read.
        if let Ok(mut s) = self.state.0.lock() {
            s.stopped = true;
        }
        self.state.1.notify_all();
        self.worker.take();
    }
}

impl Iterator for PcmSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let (lock, cv) = &*self.state;
        let mut s = lock.lock().unwrap();
        loop {
            if let Some(sample) = s.samples.pop_front() {
                if s.samples.len() < s.low_watermark {
                    cv.notify_one();
                }
                return Some(sample);
            }
            if s.eof || s.stopped {
                return None;
            }
            let (guard, _) = cv.wait_timeout(s, Duration::from_millis(100)).unwrap();
            s = guard;
        }
    }
}

impl Source for PcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> std::num::NonZeroU16 {
        std::num::NonZeroU16::new(self.state.0.lock().unwrap().channels)
            .unwrap_or(std::num::NonZeroU16::new(2).unwrap())
    }

    fn sample_rate(&self) -> std::num::NonZeroU32 {
        std::num::NonZeroU32::new(self.state.0.lock().unwrap().sample_rate)
            .unwrap_or(std::num::NonZeroU32::new(44_100).unwrap())
    }

    fn total_duration(&self) -> Option<Duration> {
        self.state.0.lock().unwrap().total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let (lock, cv) = &*self.state;
        let mut s = lock.lock().unwrap();
        s.seek = Some(pos);
        s.seek_done = false;
        s.seek_error = None;
        s.samples.clear();
        cv.notify_one();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !s.seek_done && !s.stopped && Instant::now() < deadline {
            let (guard, _) = cv.wait_timeout(s, Duration::from_millis(50)).unwrap();
            s = guard;
        }
        if let Some(err) = s.seek_error.take() {
            return Err(SeekError::Other(err));
        }
        if !s.seek_done {
            return Err(SeekError::Other(Arc::new(io::Error::other("seek timed out"))));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rodio::{buffer::SamplesBuffer, source::SineWave};

    use super::*;

    #[test]
    fn prerolls_and_delivers_every_sample() {
        let expected = 24_000; // 0.5s of 48 kHz mono
        let src = SineWave::new(440.0).take_duration(Duration::from_millis(500));
        let mut pcm = PcmSource::spawn(Box::new(src));
        assert_eq!(pcm.channels().get(), 1);
        assert_eq!(pcm.sample_rate().get(), 48_000);
        let mut count = 0;
        while pcm.next().is_some() {
            count += 1;
        }
        assert_eq!(count, expected);
    }

    #[test]
    fn seek_is_forwarded_to_decoder() {
        let samples: Vec<f32> = (0..44_100).map(|i| i as f32 / 44_100.0).collect();
        let buf = SamplesBuffer::new(
            std::num::NonZeroU16::new(1).unwrap(),
            std::num::NonZeroU32::new(44_100).unwrap(),
            samples,
        );
        let mut pcm = PcmSource::spawn(Box::new(buf));
        assert_eq!(pcm.next(), Some(0.0));
        pcm.try_seek(Duration::from_millis(500)).unwrap();
        let after = pcm.next().unwrap();
        assert!((after - 0.5).abs() < 0.001, "unexpected sample {after}");
    }
}
