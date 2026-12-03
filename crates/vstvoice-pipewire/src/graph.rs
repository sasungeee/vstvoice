use std::collections::VecDeque;

use vstvoice_core::{AudioProcessor, MAX_BLOCK_FRAMES};

const QUEUE_FRAMES: usize = 4096;

struct Output {
    streaming: bool,
    primed: bool,
    queue: VecDeque<f32>,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            streaming: false,
            primed: false,
            queue: VecDeque::with_capacity(QUEUE_FRAMES),
        }
    }
}

impl Output {
    fn push(&mut self, samples: &[f32]) {
        if self.streaming {
            let overflow = (self.queue.len() + samples.len()).saturating_sub(QUEUE_FRAMES);
            self.queue.drain(..overflow);
            self.queue.extend(samples);
        }
    }

    fn render(&mut self, destination: &mut [f32], capture_frames: usize) {
        let frames = destination.len();
        if frames == 0 {
            return;
        }
        // Keep one block in reserve. Use the actual callback sizes so a large
        // capture block can still feed several smaller output requests.
        let limit = frames.saturating_add(frames.max(capture_frames));
        let surplus = self.queue.len().saturating_sub(limit);
        if surplus > 0 {
            // Discard a backlog after a stall. For slow clock drift, spread a
            // one-sample correction across the block to avoid an abrupt splice.
            if surplus == 1 && frames >= 2 {
                self.render_adjusted(destination, frames + 1);
                return;
            }
            self.queue.drain(..surplus);
        } else if self.primed
            && self.queue.len() >= 2
            && self.queue.len() + 1 == frames
            && frames <= QUEUE_FRAMES
        {
            self.render_adjusted(destination, frames - 1);
            return;
        }

        // Keep a quantum in reserve at startup and after a short read. The capture
        // and output callbacks can arrive in either order, even with a shared clock.
        let required = if self.primed {
            frames
        } else {
            frames.saturating_mul(2)
        };
        if self.queue.len() < required.min(QUEUE_FRAMES) {
            self.primed = false;
            destination.fill(0.0);
            return;
        }

        let available = destination.len().min(self.queue.len());
        let (head, tail) = self.queue.as_slices();
        let split = available.min(head.len());
        destination[..split].copy_from_slice(&head[..split]);
        destination[split..available].copy_from_slice(&tail[..available - split]);
        self.queue.drain(..available);
        destination[available..].fill(0.0);
        self.primed = available == frames;
    }

    fn render_adjusted(&mut self, destination: &mut [f32], consumed: usize) {
        let scale = (consumed - 1) as f32 / (destination.len() - 1) as f32;
        for (index, sample) in destination.iter_mut().enumerate() {
            let position = index as f32 * scale;
            let left = position as usize;
            let right = (left + 1).min(consumed - 1);
            *sample = self.queue[left] + (self.queue[right] - self.queue[left]) * position.fract();
        }
        self.queue.drain(..consumed);
        self.primed = true;
    }

    fn set_streaming(&mut self, streaming: bool) {
        self.streaming = streaming;
        self.clear();
    }

    fn clear(&mut self) {
        self.primed = false;
        self.queue.clear();
    }
}

pub(crate) struct AudioGraph {
    processor: AudioProcessor,
    source: Output,
    monitor: Output,
    scratch: [f32; MAX_BLOCK_FRAMES],
}

impl AudioGraph {
    pub fn new(processor: AudioProcessor) -> Self {
        Self {
            processor,
            source: Output::default(),
            monitor: Output::default(),
            scratch: [0.0; MAX_BLOCK_FRAMES],
        }
    }

    pub fn capture(&mut self, input: &[f32]) {
        for block in input.chunks(MAX_BLOCK_FRAMES) {
            let samples = &mut self.scratch[..block.len()];
            samples.copy_from_slice(block);
            self.processor.process(samples);
            self.source.push(samples);
            self.monitor.push(samples);
        }
    }

    pub fn reset_capture(&mut self) {
        self.source.clear();
        self.monitor.clear();
        self.processor.reset_meter();
    }

    pub fn set_output_streaming(&mut self, monitor: bool, streaming: bool) {
        self.output(monitor).set_streaming(streaming);
    }

    pub fn render(&mut self, monitor: bool, destination: &mut [f32], capture_frames: usize) {
        self.output(monitor).render(destination, capture_frames);
    }

    fn output(&mut self, monitor: bool) -> &mut Output {
        if monitor {
            &mut self.monitor
        } else {
            &mut self.source
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_source_continues_when_monitoring_is_stopped() {
        let mut graph =
            AudioGraph::new(AudioProcessor::new(Default::default(), Default::default()));
        graph.set_output_streaming(false, true);
        graph.set_output_streaming(true, true);
        graph.capture(&[0.1, 0.2, 0.3, 0.4]);

        let mut samples = [0.0; 2];
        graph.render(true, &mut samples, 4);
        assert_eq!(samples, [0.1, 0.2]);

        graph.set_output_streaming(true, false);
        graph.render(true, &mut samples, 4);
        assert_eq!(samples, [0.0; 2]);
        graph.render(false, &mut samples, 4);
        assert_eq!(samples, [0.1, 0.2]);
        graph.render(false, &mut samples, 4);
        assert_eq!(samples, [0.3, 0.4]);
    }

    #[test]
    fn renders_wrapped_output_in_order() {
        let mut output = Output::default();
        output.set_streaming(true);
        output.push(&[1.0; QUEUE_FRAMES]);
        output.render(&mut [0.0; QUEUE_FRAMES - 1], QUEUE_FRAMES);
        output.push(&[2.0, 3.0, 4.0]);

        let mut rendered = [0.0; 4];
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn plays_continuous_audio_when_capture_is_one_callback_late() {
        let mut output = Output::default();
        output.set_streaming(true);
        let mut rendered = [0.0; 2];

        output.push(&[1.0, 2.0]);
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [0.0; 2]);
        output.push(&[3.0, 4.0]);
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [1.0, 2.0]);

        output.render(&mut rendered, 4);
        assert_eq!(rendered, [3.0, 4.0]);
        output.push(&[5.0, 6.0, 7.0, 8.0]);
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [5.0, 6.0]);
    }

    #[test]
    fn keeps_partial_audio_when_rebuffering_after_an_underrun() {
        let mut output = Output::default();
        output.set_streaming(true);
        let mut rendered = [0.0; 2];
        output.push(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        output.render(&mut rendered, 4);
        output.render(&mut rendered, 4);

        output.render(&mut rendered, 4);
        assert_eq!(rendered, [0.0; 2]);
        output.push(&[6.0, 7.0]);
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [0.0; 2]);
        output.push(&[8.0]);
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [5.0, 6.0]);
        output.render(&mut rendered, 4);
        assert_eq!(rendered, [7.0, 8.0]);
    }

    #[test]
    fn monitoring_stays_current_when_device_clocks_drift_for_thirty_minutes() {
        const FRAMES: usize = 256;
        const BLOCKS: usize = 30 * 60 * 48_000 / FRAMES;
        for extra_frame in [false, true] {
            let mut output = Output::default();
            output.set_streaming(true);
            output.push(&[1.0; FRAMES]);
            let mut rendered = [0.0; FRAMES];
            for block in 1..=BLOCKS {
                // One extra or missing frame every 40 blocks is about 98 ppm.
                let captured = match (block % 40, extra_frame) {
                    (0, true) => FRAMES + 1,
                    (0, false) => FRAMES - 1,
                    _ => FRAMES,
                };
                output.push(&[block as f32; FRAMES + 1][..captured]);
                output.render(&mut rendered, captured);
                assert!(rendered[0] >= (block.saturating_sub(2)).max(1) as f32);
                assert!(rendered[FRAMES - 1] <= block as f32);
                assert!(output.queue.len() <= FRAMES + 1);
            }
        }
    }

    #[test]
    fn skips_stale_audio_after_a_stall_but_preserves_larger_capture_blocks() {
        let mut output = Output::default();
        output.set_streaming(true);
        for stamp in 1..=32 {
            output.push(&[stamp as f32; 512]);
        }
        for stamp in [31.0, 32.0, 32.0, 32.0, 32.0] {
            let mut rendered = [0.0; 128];
            output.render(&mut rendered, 512);
            assert_eq!(rendered, [stamp; 128]);
        }
    }

    #[test]
    fn can_render_requests_larger_than_the_queue_capacity() {
        let mut output = Output::default();
        output.set_streaming(true);
        output.push(&[1.0; QUEUE_FRAMES]);
        let mut rendered = [0.0; QUEUE_FRAMES + 1];
        output.render(&mut rendered, 4);

        assert_eq!(rendered[..QUEUE_FRAMES], [1.0; QUEUE_FRAMES]);
        assert_eq!(rendered[QUEUE_FRAMES], 0.0);
    }
}
