// Streaming graph and signal-processing reference: Moonbox's Apache-2.0
// export of Inworld Voice Isolator (revision 8035e2f264016717b8d10538780fd1e966749d90).

use anyhow::{Context, Result, ensure};
use ort::ep::CPU;
use ort::session::{Session, SessionInputValue, builder::GraphOptimizationLevel};
use ort::value::{DynValue, Tensor};
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FFT: usize = 2048;
const BINS: usize = FFT / 2 + 1;
const HOP: usize = 480;
const LOOKAHEAD: usize = 2;
const WINDOW: usize = 600;
const CROSSFADE: usize = 200;
const MAX_FRAMES: usize = 16;
const CACHE_SHAPE: [usize; 4] = [46, 8, WINDOW + CROSSFADE, 64];
const CONV_SHAPE: [usize; 3] = [46, 1024, 3];
const SSM_SHAPE: [usize; 3] = [46, 1024, 16];

struct State {
    input: String,
    output: String,
    value: Arc<DynValue>,
}

struct Lane {
    frames: usize,
    states: Vec<State>,
}

impl Lane {
    fn new(zeros: &[Arc<DynValue>; 3], previous: Option<&Self>) -> Self {
        let mut states = Vec::with_capacity(14);
        for i in 0..4 {
            for name in ["key", "value"] {
                states.push(State {
                    input: format!("past_{name}.{i}"),
                    output: format!("present_{name}.{i}"),
                    value: zeros[0].clone(),
                });
            }
        }
        for i in 0..3 {
            for (slot, name) in ["conv", "ssm"].into_iter().enumerate() {
                let index = states.len();
                states.push(State {
                    input: format!("{name}_state.{i}"),
                    output: format!("{name}_state_out.{i}"),
                    value: previous.map_or_else(
                        || zeros[slot + 1].clone(),
                        |lane| lane.states[index].value.clone(),
                    ),
                });
            }
        }
        Self { frames: 0, states }
    }

    fn step(&mut self, session: &mut Session, spectra: &[[Complex32; BINS]]) -> Result<Vec<f32>> {
        let count = spectra.len();
        let mut spec = Vec::with_capacity(BINS * count * 2);
        for bin in 0..BINS {
            for frame in spectra {
                spec.extend([frame[bin].re, frame[bin].im]);
            }
        }
        let past_len = Tensor::from_array(([1], vec![self.frames as i64]))?;
        let lookahead_index = Tensor::from_array(([1], vec![1_i64]))?;
        let spec = Tensor::from_array(([1, BINS, count, 2], spec))?;
        let mut inputs = vec![
            ("spec", SessionInputValue::from(&spec)),
            ("past_len", SessionInputValue::from(&past_len)),
            ("lookahead_index", SessionInputValue::from(&lookahead_index)),
        ];
        inputs.extend(self.states.iter().map(|state| {
            (
                state.input.as_str(),
                SessionInputValue::from(state.value.as_ref()),
            )
        }));
        let mut outputs = session.run(inputs)?;
        let (shape, raw) = outputs
            .get("raw")
            .context("Voice Isolator output is missing")?
            .try_extract_tensor::<f32>()?;
        ensure!(
            &shape[..] == [1, BINS as i64, count as i64, 4],
            "Unexpected Voice Isolator output shape {shape}"
        );
        let raw = raw.to_vec();
        for state in &mut self.states {
            state.value = Arc::new(
                outputs
                    .remove(&state.output)
                    .context("Voice Isolator state is missing")?,
            );
        }
        self.frames += count;
        Ok(raw)
    }
}

pub(super) struct Isolator {
    session: Session,
    zeros: [Arc<DynValue>; 3],
    primary: Lane,
    secondary: Option<Lane>,
    position: usize,
    analysis: VecDeque<f32>,
    dry: VecDeque<f32>,
    spectra: VecDeque<[Complex32; BINS]>,
    ola: [f32; FFT],
    envelope: [f32; FFT],
    pre_roll: usize,
    hann: [f32; FFT],
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    fft_buffer: [Complex32; FFT],
    scratch: Vec<Complex32>,
}

impl Isolator {
    pub fn new(model: &Path) -> Result<Self> {
        let library_name = if cfg!(target_os = "macos") {
            "libonnxruntime.dylib"
        } else {
            "libonnxruntime.so"
        };
        let library = std::env::var_os("ORT_DYLIB_PATH")
            .map(PathBuf::from)
            .or_else(|| {
                super::model_assets_dir()
                    .map(|path| path.join(library_name))
                    .filter(|path| path.is_file())
            })
            .unwrap_or_else(|| PathBuf::from(library_name));
        let env = ort::init_from(library)?.build()?;
        let session = Session::builder(&env)?
            .with_execution_providers([CPU::default().with_arena_allocator(false).build()])
            .map_err(ort::Error::<()>::from)?
            .with_intra_threads(2)
            .map_err(ort::Error::<()>::from)?
            .with_memory_pattern(false)
            .map_err(ort::Error::<()>::from)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(ort::Error::<()>::from)?
            .commit_from_file(model)?;
        let zeros = [
            Arc::new(
                Tensor::from_array((CACHE_SHAPE, vec![0.0f32; CACHE_SHAPE.iter().product()]))?
                    .into_dyn(),
            ),
            Arc::new(
                Tensor::from_array((CONV_SHAPE, vec![0.0f32; CONV_SHAPE.iter().product()]))?
                    .into_dyn(),
            ),
            Arc::new(
                Tensor::from_array((SSM_SHAPE, vec![0.0f32; SSM_SHAPE.iter().product()]))?
                    .into_dyn(),
            ),
        ];
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(FFT);
        let inverse = planner.plan_fft_inverse(FFT);
        let scratch = vec![
            Complex32::default();
            forward
                .get_inplace_scratch_len()
                .max(inverse.get_inplace_scratch_len())
        ];
        Ok(Self {
            session,
            primary: Lane::new(&zeros, None),
            zeros,
            secondary: None,
            position: 0,
            analysis: VecDeque::from(vec![0.0; FFT / 2]),
            dry: VecDeque::from(vec![0.0; FFT / 2]),
            spectra: VecDeque::new(),
            ola: [0.0; FFT],
            envelope: [0.0; FFT],
            pre_roll: FFT / 2,
            hann: std::array::from_fn(|i| {
                0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / FFT as f32).cos()
            }),
            forward,
            inverse,
            fft_buffer: [Complex32::default(); FFT],
            scratch,
        })
    }

    pub fn reset(&mut self) {
        self.primary = Lane::new(&self.zeros, None);
        self.secondary = None;
        self.position = 0;
        self.analysis.clear();
        self.analysis.resize(FFT / 2, 0.0);
        self.dry.clear();
        self.dry.resize(FFT / 2, 0.0);
        self.spectra.clear();
        self.ola.fill(0.0);
        self.envelope.fill(0.0);
        self.pre_roll = FFT / 2;
    }

    pub fn push(&mut self, input: &[f32]) -> Result<Vec<f32>> {
        self.analysis.extend(input);
        self.dry.extend(input);
        let mut output = Vec::with_capacity(input.len() + HOP);
        while self.analysis.len() >= FFT {
            let available = 1 + (self.analysis.len() - FFT) / HOP;
            let cut = if self.position < WINDOW - CROSSFADE {
                WINDOW - CROSSFADE
            } else {
                WINDOW
            };
            let count = available.min(MAX_FRAMES).min(cut - self.position);
            let spectra: Vec<_> = (0..count).map(|_| self.analyze()).collect();
            if self.position == WINDOW - CROSSFADE {
                self.secondary = Some(Lane::new(&self.zeros, Some(&self.primary)));
            }
            let raw = self.primary.step(&mut self.session, &spectra)?;
            let secondary = self
                .secondary
                .as_mut()
                .map(|lane| lane.step(&mut self.session, &spectra))
                .transpose()?;
            for (frame, spectrum) in spectra.into_iter().enumerate() {
                self.spectra.push_back(spectrum);
                if self.spectra.len() > LOOKAHEAD {
                    let spectrum = self.spectra.pop_front().unwrap();
                    let weight = (self.position + frame + CROSSFADE + 1).saturating_sub(WINDOW)
                        as f32
                        / CROSSFADE as f32;
                    self.synthesize(
                        &spectrum,
                        &raw,
                        secondary.as_deref(),
                        weight,
                        frame,
                        count,
                        &mut output,
                    );
                }
            }
            self.position += count;
            if self.position == WINDOW {
                self.primary = self.secondary.take().unwrap();
                self.position = 0;
            }
        }
        Ok(output)
    }

    fn analyze(&mut self) -> [Complex32; BINS] {
        for ((sample, window), bin) in self
            .analysis
            .iter()
            .zip(self.hann)
            .zip(&mut self.fft_buffer)
        {
            *bin = Complex32::new(sample * window, 0.0);
        }
        self.analysis.drain(..HOP);
        self.forward
            .process_with_scratch(&mut self.fft_buffer, &mut self.scratch);
        std::array::from_fn(|i| self.fft_buffer[i])
    }

    #[allow(clippy::too_many_arguments)]
    fn synthesize(
        &mut self,
        spectrum: &[Complex32; BINS],
        raw: &[f32],
        secondary: Option<&[f32]>,
        weight: f32,
        frame: usize,
        count: usize,
        output: &mut Vec<f32>,
    ) {
        for (bin, &original) in spectrum.iter().enumerate() {
            let offset = (bin * count + frame) * 4;
            let value = |i: usize| {
                let primary = raw[offset + i];
                secondary.map_or(primary, |values| {
                    primary + weight * (values[offset + i] - primary)
                })
            };
            let mask = 2.0 * Complex32::new(value(0).tanh(), value(1).tanh());
            let residual = Complex32::new(value(2).tanh(), value(3).tanh());
            let delta =
                original * mask + residual * (0.5 * original.norm() / residual.norm().max(1.0));
            self.fft_buffer[bin] = delta;
            if bin > 0 && bin < FFT / 2 {
                self.fft_buffer[FFT - bin] = delta.conj();
            }
        }
        self.inverse
            .process_with_scratch(&mut self.fft_buffer, &mut self.scratch);
        for i in 0..FFT {
            self.ola[i] += self.fft_buffer[i].re * self.hann[i] / FFT as f32;
            self.envelope[i] += self.hann[i] * self.hann[i];
        }
        for i in 0..HOP {
            let dry = self.dry.pop_front().unwrap();
            if self.pre_roll > 0 {
                self.pre_roll -= 1;
            } else {
                output.push(dry + self.ola[i] / self.envelope[i].max(1e-11));
            }
        }
        self.ola.copy_within(HOP.., 0);
        self.ola[FFT - HOP..].fill(0.0);
        self.envelope.copy_within(HOP.., 0);
        self.envelope[FFT - HOP..].fill(0.0);
    }
}
