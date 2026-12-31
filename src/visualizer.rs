use std::sync::{Arc, Mutex};

use rodio::Source;

pub const BANDS: usize = 40;
const WINDOW: usize = 1024;

/// Smoothed frequency-band levels (0.0..=1.0) shared between the audio thread
/// and the TUI.
#[derive(Clone)]
pub struct Spectrum {
    inner: Arc<Mutex<Vec<f32>>>,
}

impl Default for Spectrum {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(vec![0.0; BANDS])),
        }
    }
}

impl Spectrum {
    pub fn snapshot(&self) -> Vec<f32> {
        self.inner.lock().unwrap().clone()
    }

    fn update(&self, bands: &[f32]) {
        if let Ok(mut cur) = self.inner.lock() {
            for (dst, src) in cur.iter_mut().zip(bands) {
                // Fast attack, slower decay like cava's smoothing.
                *dst = if *src > *dst {
                    *dst + (*src - *dst) * 0.65
                } else {
                    *dst + (*src - *dst) * 0.22
                };
            }
        }
    }
}

/// Wrap a rodio `Source` and compute a spectrum from its audio samples as they
/// are pulled for playback. No loopback device or external cava needed.
pub struct AudioTap<S> {
    inner: S,
    spectrum: Spectrum,
    samples: Vec<f32>,
}

impl<S: Source<Item = f32>> AudioTap<S> {
    pub fn new(inner: S, spectrum: Spectrum) -> Self {
        Self {
            inner,
            spectrum,
            samples: Vec::with_capacity(WINDOW),
        }
    }

    fn analyze(&mut self) {
        // Mix down to mono with a Hann window.
        let mut buf = [0.0f32; WINDOW];
        let n = self.samples.len().min(WINDOW);
        for i in 0..n {
            let win = 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (WINDOW - 1) as f32).cos());
            buf[i] = self.samples[i] * win;
        }
        let mut spec = [0.0f32; WINDOW / 2];
        fft(&mut buf, &mut spec);

        // Map FFT bins logarithmically onto visual bands (40 Hz .. ~14 kHz).
        let sr = self.inner.sample_rate().get() as f32;
        let bin_hz = sr / WINDOW as f32;
        let min_bin = (40.0 / bin_hz).max(1.0);
        let max_bin = (14_000.0 / bin_hz).min((WINDOW / 2 - 1) as f32);
        let mut bands = vec![0.0f32; BANDS];
        for b in 0..BANDS {
            let lo = min_bin * (max_bin / min_bin).powf(b as f32 / BANDS as f32);
            let hi = min_bin * (max_bin / min_bin).powf((b + 1) as f32 / BANDS as f32);
            let start = (lo as usize).min(WINDOW / 2 - 1);
            let end = ((hi.ceil() as usize).max(start + 1)).min(WINDOW / 2);
            let peak = spec[start..end]
                .iter()
                .fold(0.0f32, |m, &v| m.max(v));
            // Gentle tilt so higher frequencies (usually quieter) stay visible.
            let tilted = peak * (1.0 + b as f32 * 0.055);
            bands[b] = (tilted / 900.0).clamp(0.0, 1.0);
        }
        self.spectrum.update(&bands);
    }
}

impl<S: Source<Item = f32>> Iterator for AudioTap<S> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let s = self.inner.next()?;
        self.samples.push(s);
        if self.samples.len() >= WINDOW {
            self.analyze();
            self.samples.clear();
        }
        Some(s)
    }
}

impl<S: Source<Item = f32>> Source for AudioTap<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn channels(&self) -> std::num::NonZeroU16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> std::num::NonZeroU32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<std::time::Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: std::time::Duration) -> Result<(), rodio::source::SeekError> {
        self.samples.clear();
        self.inner.try_seek(pos)
    }
}

/// Iterative radix-2 Cooley-Tukey FFT; writes magnitudes into `out`.
fn fft(data: &mut [f32; WINDOW], out: &mut [f32; WINDOW / 2]) {
    let n = WINDOW;
    let mut re = [0.0f32; WINDOW];
    let mut im = [0.0f32; WINDOW];
    re.copy_from_slice(data);

    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let half = len / 2;
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        let wlen_r = ang.cos();
        let wlen_i = ang.sin();
        let mut i = 0;
        while i < n {
            let mut wr = 1.0f32;
            let mut wi = 0.0f32;
            for k in 0..half {
                let ar = re[i + k];
                let ai = im[i + k];
                let br = re[i + k + half];
                let bi = im[i + k + half];
                let tr = br * wr - bi * wi;
                let ti = br * wi + bi * wr;
                re[i + k] = ar + tr;
                im[i + k] = ai + ti;
                re[i + k + half] = ar - tr;
                im[i + k + half] = ai - ti;
                let next_wr = wr * wlen_r - wi * wlen_i;
                wi = wr * wlen_i + wi * wlen_r;
                wr = next_wr;
            }
            i += len;
        }
        len <<= 1;
    }
    for (k, o) in out.iter_mut().enumerate() {
        *o = (re[k].powi(2) + im[k].powi(2)).sqrt() / n as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_detects_sine_peak() {
        let mut data = [0.0f32; WINDOW];
        let mut mags = [0.0f32; WINDOW / 2];
        // Bin 20 sine wave.
        for (i, v) in data.iter_mut().enumerate() {
            *v = (2.0 * std::f32::consts::PI * 20.0 * i as f32 / WINDOW as f32).sin();
        }
        fft(&mut data, &mut mags);
        let peak = mags.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        assert!((peak as i32 - 20).abs() <= 1, "peak was at bin {peak}");
    }
}
