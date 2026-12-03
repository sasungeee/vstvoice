//! Audio processing and persistent settings shared by application frontends.

mod analyzer;
mod catalog;
mod chain;
mod settings;

pub use analyzer::{SPECTRUM_BANDS, Spectrum, spectrum_frequency};
pub use catalog::{CatalogRequest, PluginCatalog};
pub use chain::{PluginChain, SlotId, SlotView};
pub use settings::{AudioBuffer, ConfiguredPlugin, Settings, SettingsStore};

use std::sync::{Arc, Mutex};

use analyzer::{Analyzer, FFT_SIZE, History};

pub const SAMPLE_RATE: u32 = 48_000;
pub const MAX_BLOCK_FRAMES: usize = 1024;

#[derive(Clone, Default)]
pub struct Meter(Arc<MeterState>);

#[derive(Default)]
struct MeterState {
    pending: Mutex<Option<MeterFrame>>,
    analyzer: Mutex<(Analyzer, Spectrum)>,
}

struct MeterFrame {
    samples: [f32; FFT_SIZE],
    peak: f32,
}

impl Default for MeterFrame {
    fn default() -> Self {
        Self {
            samples: [0.0; FFT_SIZE],
            peak: 0.0,
        }
    }
}

impl Meter {
    pub fn snapshot(&self) -> Spectrum {
        let mut readout = self.0.analyzer.lock().unwrap();
        let frame = self.0.pending.lock().unwrap().take();
        // The reader runs the FFT after releasing the audio publisher's lock.
        if let Some(frame) = frame {
            readout.1 = readout.0.analyze(&frame.samples, frame.peak);
        }
        readout.1
    }

    fn publish(&self, history: &[f32; FFT_SIZE], start: usize, peak: f32) -> bool {
        let Ok(mut pending) = self.0.pending.try_lock() else {
            return false;
        };
        let frame = pending.get_or_insert_with(MeterFrame::default);
        let (tail, head) = frame.samples.split_at_mut(FFT_SIZE - start);
        tail.copy_from_slice(&history[start..]);
        head.copy_from_slice(&history[..start]);
        // Keep transient peaks even when a newer FFT frame replaces unread samples.
        frame.peak = frame.peak.max(peak);
        true
    }

    fn reset(&self) {
        *self.0.pending.lock().unwrap() = Some(MeterFrame::default());
    }
}

pub struct AudioProcessor {
    chain: PluginChain,
    history: History,
    meter: Meter,
}

impl AudioProcessor {
    pub fn new(chain: PluginChain, meter: Meter) -> Self {
        Self {
            chain,
            history: History::default(),
            meter,
        }
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        self.chain.process(samples);
        self.history.push(samples, &self.meter);
    }

    pub fn reset_meter(&mut self) {
        self.history = History::default();
        self.meter.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_capture_clears_the_meter_and_its_pending_frame() {
        let meter = Meter::default();
        let mut processor = AudioProcessor::new(PluginChain::default(), meter.clone());
        processor.process(&mut [0.5; FFT_SIZE]);
        assert!(meter.snapshot().peak_db > -10.0);
        processor.process(&mut [0.5; FFT_SIZE]);

        processor.reset_meter();
        assert_eq!(meter.snapshot(), Spectrum::default());
    }
}
