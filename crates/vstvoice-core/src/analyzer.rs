use std::{array, f32::consts::TAU};

use crate::{Meter, SAMPLE_RATE};

pub const SPECTRUM_BANDS: usize = 40;
pub(crate) const FFT_SIZE: usize = 2048;
const HOP_SIZE: usize = 1536;
const FLOOR_DB: f32 = -80.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spectrum {
    pub peak_db: f32,
    pub bands_db: [f32; SPECTRUM_BANDS],
}

impl Default for Spectrum {
    fn default() -> Self {
        Self {
            peak_db: FLOOR_DB,
            bands_db: [FLOOR_DB; SPECTRUM_BANDS],
        }
    }
}

pub fn spectrum_frequency(fraction: f32) -> f32 {
    45.0 * (16_000.0_f32 / 45.0).powf(fraction)
}

pub(crate) struct History {
    history: [f32; FFT_SIZE],
    written: usize,
    pending: usize,
    peak: f32,
}

impl Default for History {
    fn default() -> Self {
        Self {
            history: [0.0; FFT_SIZE],
            written: 0,
            pending: FFT_SIZE,
            peak: 0.0,
        }
    }
}

impl History {
    pub fn push(&mut self, mut samples: &[f32], meter: &Meter) {
        while !samples.is_empty() {
            let count = samples.len().min(self.pending).min(FFT_SIZE - self.written);
            let end = self.written + count;
            let (block, remaining) = samples.split_at(count);
            let mut peak = self.peak;
            for (stored, &sample) in self.history[self.written..end].iter_mut().zip(block) {
                let sample = if sample.is_finite() { sample } else { 0.0 };
                *stored = sample;
                peak = peak.max(sample.abs());
            }
            self.peak = peak;
            self.written = end % FFT_SIZE;
            self.pending -= count;
            if self.pending == 0 {
                self.pending = HOP_SIZE;
                if meter.publish(&self.history, self.written, self.peak) {
                    self.peak = 0.0;
                }
            }
            samples = remaining;
        }
    }
}

pub(crate) struct Analyzer {
    window: [f32; FFT_SIZE],
    twiddles: [(f32, f32); FFT_SIZE / 2],
    bins: [(f32, f32); FFT_SIZE],
    ranges: [(usize, usize); SPECTRUM_BANDS],
}

impl Default for Analyzer {
    fn default() -> Self {
        Self {
            window: array::from_fn(|i| 0.5 - 0.5 * (TAU * i as f32 / FFT_SIZE as f32).cos()),
            twiddles: array::from_fn(|i| {
                let (sin, cos) = (-TAU * i as f32 / FFT_SIZE as f32).sin_cos();
                (cos, sin)
            }),
            bins: [(0.0, 0.0); FFT_SIZE],
            ranges: array::from_fn(|i| {
                let to_bin = |edge| {
                    spectrum_frequency(edge as f32 / SPECTRUM_BANDS as f32) * FFT_SIZE as f32
                        / SAMPLE_RATE as f32
                };
                let first = to_bin(i).round() as usize;
                let last = (to_bin(i + 1).round() as usize).max(first + 1);
                (first, last)
            }),
        }
    }
}

impl Analyzer {
    pub fn analyze(&mut self, history: &[f32; FFT_SIZE], peak: f32) -> Spectrum {
        for (i, &sample) in history.iter().enumerate() {
            let reversed = i.reverse_bits() >> (usize::BITS - FFT_SIZE.ilog2());
            self.bins[reversed] = (sample * self.window[i], 0.0);
        }

        let mut stride = 2;
        while stride <= FFT_SIZE {
            for block in self.bins.chunks_exact_mut(stride) {
                let (left, right) = block.split_at_mut(stride / 2);
                for (i, (even, odd)) in left.iter_mut().zip(right).enumerate() {
                    let (re, im) = self.twiddles[i * FFT_SIZE / stride];
                    let odd_re = odd.0 * re - odd.1 * im;
                    let odd_im = odd.0 * im + odd.1 * re;
                    *odd = (even.0 - odd_re, even.1 - odd_im);
                    *even = (even.0 + odd_re, even.1 + odd_im);
                }
            }
            stride *= 2;
        }

        let to_db = |amplitude: f32| (20.0 * amplitude.log10()).max(FLOOR_DB);
        Spectrum {
            peak_db: to_db(peak),
            bands_db: self.ranges.map(|(first, last)| {
                let power = self.bins[first..last]
                    .iter()
                    .map(|(re, im)| re * re + im * im)
                    .fold(0.0_f32, f32::max);
                to_db(power.sqrt() * 4.0 / FFT_SIZE as f32).min(0.0)
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_the_level_and_frequency_of_a_sine_wave() {
        let meter = Meter::default();
        let samples: [f32; FFT_SIZE] =
            array::from_fn(|i| 0.5 * (TAU * 1000.0 * i as f32 / SAMPLE_RATE as f32).sin());
        History::default().push(&samples, &meter);

        let spectrum = meter.snapshot();
        assert!((spectrum.peak_db + 6.02).abs() < 0.05);
        let strongest = spectrum
            .bands_db
            .iter()
            .enumerate()
            .max_by(|(_, left), (_, right)| left.total_cmp(right))
            .unwrap()
            .0;

        assert!(spectrum_frequency(strongest as f32 / SPECTRUM_BANDS as f32) < 1000.0);
        assert!(spectrum_frequency((strongest + 1) as f32 / SPECTRUM_BANDS as f32) > 1000.0);
    }

    #[test]
    fn preserves_an_overload_when_newer_audio_replaces_the_spectrum_frame() {
        let meter = Meter::default();
        let mut history = History::default();
        let mut clipped = [0.0; FFT_SIZE];
        clipped[0] = -2.0;
        history.push(&clipped, &meter);
        history.push(&[0.0; FFT_SIZE], &meter);

        let snapshot = meter.snapshot();
        assert!((snapshot.peak_db - 6.02).abs() < 0.05);
        assert_eq!(snapshot.bands_db, [FLOOR_DB; SPECTRUM_BANDS]);

        history.push(&[0.0; HOP_SIZE], &meter);
        assert_eq!(meter.snapshot(), Spectrum::default());
    }

    #[test]
    fn publishes_the_latest_window_in_order_across_wrapped_history() {
        let meter = Meter::default();
        let mut history = History::default();
        let mut samples: [f32; FFT_SIZE + 2 * HOP_SIZE] = array::from_fn(|i| i as f32);
        samples[FFT_SIZE + HOP_SIZE] = f32::NAN;

        for block in samples.chunks(257) {
            history.push(block, &meter);
        }

        samples[FFT_SIZE + HOP_SIZE] = 0.0;
        let pending = meter.0.pending.lock().unwrap();
        let frame = pending.as_ref().unwrap();
        assert_eq!(frame.samples, samples[2 * HOP_SIZE..]);
        assert_eq!(frame.peak, *samples.last().unwrap());
    }
}
