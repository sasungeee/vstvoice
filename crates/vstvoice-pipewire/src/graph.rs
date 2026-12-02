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

    fn render(&mut self, destination: &mut [f32]) {
        let frames = destination.len();
        if frames == 0 {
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

    pub fn render(&mut self, monitor: bool, destination: &mut [f32]) {
        self.output(monitor).render(destination);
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
        graph.render(true, &mut samples);
        assert_eq!(samples, [0.1, 0.2]);

        graph.set_output_streaming(true, false);
        graph.render(true, &mut samples);
        assert_eq!(samples, [0.0; 2]);
        graph.render(false, &mut samples);
        assert_eq!(samples, [0.1, 0.2]);
        graph.render(false, &mut samples);
        assert_eq!(samples, [0.3, 0.4]);
    }

    #[test]
    fn renders_wrapped_output_in_order() {
        let mut output = Output::default();
        output.set_streaming(true);
        output.push(&[1.0; QUEUE_FRAMES]);
        output.render(&mut [0.0; QUEUE_FRAMES - 1]);
        output.push(&[2.0, 3.0, 4.0]);

        let mut rendered = [0.0; 4];
        output.render(&mut rendered);
        assert_eq!(rendered, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn plays_continuous_audio_when_capture_is_one_callback_late() {
        let mut output = Output::default();
        output.set_streaming(true);
        let mut rendered = [0.0; 2];

        output.push(&[1.0, 2.0]);
        output.render(&mut rendered);
        assert_eq!(rendered, [0.0; 2]);
        output.push(&[3.0, 4.0]);
        output.render(&mut rendered);
        assert_eq!(rendered, [1.0, 2.0]);

        output.render(&mut rendered);
        assert_eq!(rendered, [3.0, 4.0]);
        output.push(&[5.0, 6.0, 7.0, 8.0]);
        output.render(&mut rendered);
        assert_eq!(rendered, [5.0, 6.0]);
    }

    #[test]
    fn keeps_partial_audio_when_rebuffering_after_an_underrun() {
        let mut output = Output::default();
        output.set_streaming(true);
        let mut rendered = [0.0; 2];
        output.push(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        output.render(&mut rendered);
        output.render(&mut rendered);

        output.render(&mut rendered);
        assert_eq!(rendered, [0.0; 2]);
        output.push(&[6.0, 7.0]);
        output.render(&mut rendered);
        assert_eq!(rendered, [0.0; 2]);
        output.push(&[8.0]);
        output.render(&mut rendered);
        assert_eq!(rendered, [5.0, 6.0]);
        output.render(&mut rendered);
        assert_eq!(rendered, [7.0, 8.0]);
    }

    #[test]
    fn can_render_requests_larger_than_the_queue_capacity() {
        let mut output = Output::default();
        output.set_streaming(true);
        output.push(&[1.0; QUEUE_FRAMES]);
        let mut rendered = [0.0; QUEUE_FRAMES + 1];
        output.render(&mut rendered);

        assert_eq!(rendered[..QUEUE_FRAMES], [1.0; QUEUE_FRAMES]);
        assert_eq!(rendered[QUEUE_FRAMES], 0.0);
    }
}
