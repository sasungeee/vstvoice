use std::ptr;

pub(super) struct Buses {
    ports: Vec<Bus>,
    main: usize,
    max_frames: usize,
}

struct Bus {
    samples: Vec<f32>,
    channels: Vec<*mut f32>,
}

// Channel pointers are rebuilt from the owned buffers before each native process call.
unsafe impl Send for Buses {}

impl Buses {
    pub fn new(layout: &[usize], main: usize, max_frames: usize) -> Result<Self, String> {
        if layout.get(main).is_none_or(|&channels| channels == 0) {
            return Err("The plugin requires a main audio input and output.".into());
        }
        if layout.len() > 256
            || layout.iter().any(|&channels| channels > 64)
            || layout.iter().sum::<usize>() > 256
        {
            return Err("The plugin reports an unsupported audio bus layout.".into());
        }
        let ports = layout
            .iter()
            .map(|&channels| Bus {
                samples: vec![0.0; channels * max_frames],
                channels: vec![ptr::null_mut(); channels],
            })
            .collect();
        Ok(Self {
            ports,
            main,
            max_frames,
        })
    }

    pub fn clear(&mut self, frames: usize) {
        for bus in &mut self.ports {
            for channel in bus.samples.chunks_exact_mut(self.max_frames) {
                channel[..frames].fill(0.0);
            }
        }
    }

    pub fn prepare_input(&mut self, samples: &[f32]) {
        for (index, bus) in self.ports.iter_mut().enumerate() {
            for channel in bus.samples.chunks_exact_mut(self.max_frames) {
                let channel = &mut channel[..samples.len()];
                if index == self.main {
                    channel.copy_from_slice(samples);
                } else {
                    channel.fill(0.0);
                }
            }
        }
    }

    pub fn copy_output(&self, samples: &mut [f32]) {
        let bus = &self.ports[self.main];
        match bus.channels.len() {
            1 => samples.copy_from_slice(&bus.samples[..samples.len()]),
            2 => {
                let (left, right) = bus.samples.split_at(self.max_frames);
                for ((sample, left), right) in samples.iter_mut().zip(left).zip(right) {
                    *sample = left * 0.5 + right * 0.5;
                }
            }
            channels => {
                let channels = channels as f32;
                samples.fill(0.0);
                for channel in bus.samples.chunks_exact(self.max_frames) {
                    for (sample, value) in samples.iter_mut().zip(channel) {
                        *sample += value / channels;
                    }
                }
            }
        }
    }

    pub fn buffers(&mut self) -> impl Iterator<Item = (usize, *mut *mut f32)> {
        self.ports.iter_mut().map(|bus| {
            let base = bus.samples.as_mut_ptr();
            for (index, channel) in bus.channels.iter_mut().enumerate() {
                *channel = base.wrapping_add(index * self.max_frames);
            }
            let pointers = if bus.channels.is_empty() {
                ptr::null_mut()
            } else {
                bus.channels.as_mut_ptr()
            };
            (bus.channels.len(), pointers)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_mono_into_the_main_bus_and_silences_auxiliary_inputs() {
        let mut buses = Buses::new(&[1, 2, 0, 1], 1, 4).unwrap();
        for bus in &mut buses.ports {
            bus.samples.fill(9.0);
        }

        buses.prepare_input(&[1.0, 2.0]);

        assert_eq!(buses.ports[0].samples, [0.0, 0.0, 9.0, 9.0]);
        assert_eq!(
            buses.ports[1].samples,
            [1.0, 2.0, 9.0, 9.0, 1.0, 2.0, 9.0, 9.0]
        );
        assert!(buses.ports[2].samples.is_empty());
        assert_eq!(buses.ports[3].samples, [0.0, 0.0, 9.0, 9.0]);
    }

    #[test]
    fn reads_only_the_main_output_and_averages_its_channels() {
        for (channels, output) in [
            (1, vec![f32::MAX, 0.0, 9.0]),
            (2, vec![f32::MAX, 1.0, 9.0, f32::MAX, -1.0, 9.0]),
            (3, vec![3.0, 1.0, 9.0, 6.0, 1.0, 9.0, 9.0, -2.0, 9.0]),
        ] {
            let mut buses = Buses::new(&[1, channels], 1, 3).unwrap();
            buses.ports[0].samples.fill(-10.0);
            buses.ports[1].samples.copy_from_slice(&output);
            let mut samples = [9.0; 2];

            buses.copy_output(&mut samples);

            assert_eq!(samples, [if channels == 3 { 6.0 } else { f32::MAX }, 0.0]);
        }
    }
}
