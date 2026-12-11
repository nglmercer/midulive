//! Reducción de ruido del micrófono mono a 48 kHz con RNNoise.

use nnnoiseless::{DenoiseState, FRAME_SIZE};

pub(super) struct MicNoiseFilter {
    state: Box<DenoiseState<'static>>,
    generation: u64,
    input: [f32; FRAME_SIZE],
    output: [f32; FRAME_SIZE],
    position: usize,
    priming: usize,
}

impl MicNoiseFilter {
    pub(super) fn new() -> Self {
        let state = DenoiseState::new();
        let priming = state.latency_frames();
        Self {
            state,
            generation: 0,
            input: [0.0; FRAME_SIZE],
            output: [0.0; FRAME_SIZE],
            position: 0,
            priming,
        }
    }

    fn reset(&mut self) {
        self.state.reset();
        self.input.fill(0.0);
        self.output.fill(0.0);
        self.position = 0;
        self.priming = self.state.latency_frames();
    }

    pub(super) fn process(&mut self, stereo: &mut [f32], generation: u64, discontinuity: bool) {
        if self.generation != generation || discontinuity {
            self.generation = generation;
            self.reset();
        }
        for frame in stereo.chunks_exact_mut(2) {
            let mono = frame[0] * 0.5 + frame[1] * 0.5;
            self.input[self.position] = (mono * 32768.0).clamp(-32768.0, 32767.0);
            frame.fill(self.output[self.position] / 32768.0);
            self.position += 1;
            if self.position == FRAME_SIZE {
                self.state.process_frame(&mut self.output, &self.input);
                if self.priming > 0 {
                    self.priming -= 1;
                    self.output.fill(0.0);
                }
                self.position = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audio::BLOCK_FRAMES;

    #[test]
    fn rnnoise_streams_across_mixer_blocks_and_forgets_previous_mic_audio() {
        let mut filter = MicNoiseFilter::new();
        let mut seed = 1u32;
        let dry: Vec<f32> = (0..10 * BLOCK_FRAMES)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as i32 as f32 / i32::MAX as f32) * 0.1
            })
            .collect();
        let mut stereo: Vec<_> = dry.iter().flat_map(|&sample| [sample; 2]).collect();
        for mixer_block in stereo.chunks_exact_mut(BLOCK_FRAMES * 2) {
            filter.process(mixer_block, 0, false);
        }
        let wet: Vec<_> = stereo
            .chunks_exact(2)
            .map(|frame| {
                assert_eq!(frame[0], frame[1]);
                frame[0]
            })
            .collect();
        let pcm: Vec<_> = dry.iter().map(|sample| sample * 32768.0).collect();
        let reference = nnnoiseless::denoise_offline(nnnoiseless::DenoiseParams::default(), &pcm);
        let delay = (filter.state.latency_frames() + 1) * FRAME_SIZE;
        assert_eq!(&wet[..delay], vec![0.0; delay]);
        assert!(
            wet[delay..]
                .iter()
                .zip(&reference)
                .all(|(wet, expected)| *wet == expected / 32768.0)
        );
        assert_ne!(wet[delay..], dry[..dry.len() - delay]);
        for _ in 0..4 {
            let mut silence = [0.0; BLOCK_FRAMES * 2];
            filter.process(&mut silence, 1, false);
            assert_eq!(silence, [0.0; BLOCK_FRAMES * 2]);
        }
    }
}
