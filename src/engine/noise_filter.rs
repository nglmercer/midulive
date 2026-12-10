//! Micrófono mono a 48 kHz. RNNoise mantiene el audio en directo mientras
//! ONNX carga o si el modelo no llega a tiempo para un bloque del mezclador.

mod onnx;

use super::audio::{BLOCK_FRAMES, SAMPLE_RATE};
use anyhow::{Context, Result, ensure};
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, select};
use nnnoiseless::{DenoiseState, FRAME_SIZE};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const BATCH_BLOCKS: usize = 4;
const BATCH_FRAMES: usize = BATCH_BLOCKS * BLOCK_FRAMES;
const DELAY_BLOCKS: usize = 12;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
type MicBlock = [f32; BLOCK_FRAMES];

fn model_assets_dir() -> Option<PathBuf> {
    let app = if cfg!(target_os = "macos") {
        "Midulive"
    } else {
        "midulive"
    };
    dirs::data_local_dir().map(|path| path.join(app).join("models/voice-isolator"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Off,
    Rnnoise,
    Starting,
    Inworld,
    TooSlow,
    Unavailable,
}

#[derive(Default)]
pub(super) struct MicNoiseFilter {
    enabled: Option<Enabled>,
    // Espera fuera del mezclador si se reactiva antes de recoger el proceso anterior.
    process_lock: Arc<Mutex<()>>,
}

struct Enabled {
    fallback: Rnnoise,
    onnx: Option<Worker>,
    status: Status,
    generation: u64,
}

impl MicNoiseFilter {
    pub fn enable(&mut self, enable: bool) {
        if enable == self.enabled.is_some() {
            return;
        }
        self.enabled = enable.then(|| {
            let model = std::env::var_os("MIDULIVE_VOICE_ISOLATOR_MODEL")
                .map(PathBuf::from)
                .or_else(|| {
                    model_assets_dir()
                        .map(|path| path.join("model.onnx"))
                        .filter(|path| path.is_file())
                });
            let (onnx, status) = match model {
                Some(model) => match Worker::start(model, self.process_lock.clone()) {
                    Ok(worker) => (Some(worker), Status::Starting),
                    Err(error) => {
                        log::warn!("Voice Isolator: {error:#}");
                        (None, Status::Unavailable)
                    }
                },
                None => (None, Status::Rnnoise),
            };
            Enabled {
                fallback: Rnnoise::new(),
                onnx,
                status,
                generation: 0,
            }
        });
    }

    pub fn status(&self) -> Status {
        self.enabled
            .as_ref()
            .map_or(Status::Off, |state| state.status)
    }

    pub fn process(&mut self, stereo: &mut [f32], generation: u64, discontinuity: bool) {
        let Some(state) = &mut self.enabled else {
            return;
        };
        if state.generation != generation || discontinuity {
            state.generation = generation;
            state.fallback.reset();
            if let Some(worker) = &mut state.onnx {
                worker.reset();
                state.status = Status::Starting;
            }
        }
        let mut mono = [0.0; BLOCK_FRAMES];
        for (sample, frame) in mono.iter_mut().zip(stereo.chunks_exact(2)) {
            *sample = (frame[0] * 0.5 + frame[1] * 0.5).clamp(-1.0, 1.0);
        }

        let filtered = state
            .onnx
            .as_mut()
            .and_then(|worker| match worker.process(&mono) {
                Ok(Some(block)) => {
                    state.status = Status::Inworld;
                    Some(block)
                }
                Ok(None) => None,
                Err(reason) => {
                    state.status = reason;
                    None
                }
            });
        if matches!(state.status, Status::TooSlow | Status::Unavailable) {
            state.onnx = None;
        }
        state.fallback.process(&mut mono);
        for (source, target) in filtered
            .unwrap_or(mono)
            .into_iter()
            .zip(stereo.chunks_exact_mut(2))
        {
            target.fill(source);
        }
    }
}

struct Rnnoise {
    state: Box<DenoiseState<'static>>,
    input: [f32; FRAME_SIZE],
    output: [f32; FRAME_SIZE],
    position: usize,
    priming: usize,
}

impl Rnnoise {
    fn new() -> Self {
        let state = DenoiseState::new();
        let priming = state.latency_frames();
        Self {
            state,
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

    fn process(&mut self, mono: &mut MicBlock) {
        for sample in mono {
            self.input[self.position] = (*sample * 32768.0).clamp(-32768.0, 32767.0);
            *sample = self.output[self.position] / 32768.0;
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

struct Request {
    epoch: u64,
    pcm: [f32; BATCH_FRAMES],
}

struct Response {
    epoch: u64,
    pcm: MicBlock,
}

struct Worker {
    startup: Receiver<Status>,
    requests: Sender<Request>,
    responses: Receiver<Response>,
    _cancel: Sender<()>,
    epoch: u64,
    next: usize,
    batch: [f32; BATCH_FRAMES],
    buffered: VecDeque<MicBlock>,
    ready: bool,
}

impl Worker {
    fn start(model: PathBuf, process_lock: Arc<Mutex<()>>) -> Result<Self> {
        let (startup_tx, startup) = bounded(1);
        let (requests, request_rx) = bounded(2);
        let (response_tx, responses) = bounded(DELAY_BLOCKS);
        let (cancel_tx, cancel) = bounded(0);
        thread::Builder::new()
            .name("midulive-voice-isolator".into())
            .spawn(move || {
                let _single_process = process_lock.lock();
                if !matches!(cancel.try_recv(), Err(TryRecvError::Empty)) {
                    return;
                }
                if let Err(error) = supervise(&model, &cancel, &startup_tx, request_rx, response_tx)
                {
                    log::warn!("Voice Isolator: {error:#}");
                }
            })?;
        Ok(Self {
            startup,
            requests,
            responses,
            _cancel: cancel_tx,
            epoch: 0,
            next: 0,
            batch: [0.0; BATCH_FRAMES],
            buffered: VecDeque::new(),
            ready: false,
        })
    }

    fn reset(&mut self) {
        self.epoch += 1;
        self.next = 0;
        self.buffered.clear();
    }

    fn process(&mut self, block: &MicBlock) -> std::result::Result<Option<MicBlock>, Status> {
        if !self.ready {
            match self.startup.try_recv() {
                Ok(Status::Inworld) => self.ready = true,
                Ok(status) => return Err(status),
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err(Status::Unavailable),
            }
        }
        let offset = self.next % BATCH_BLOCKS * BLOCK_FRAMES;
        self.batch[offset..offset + BLOCK_FRAMES].copy_from_slice(block);
        if offset + BLOCK_FRAMES == BATCH_FRAMES {
            self.requests
                .try_send(Request {
                    epoch: self.epoch,
                    pcm: self.batch,
                })
                .map_err(|err| {
                    if err.is_full() {
                        Status::TooSlow
                    } else {
                        Status::Unavailable
                    }
                })?;
        }
        loop {
            match self.responses.try_recv() {
                Ok(response) if response.epoch == self.epoch => {
                    self.buffered.push_back(response.pcm)
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(Status::Unavailable),
            }
        }
        self.next += 1;
        if self.next <= DELAY_BLOCKS {
            Ok(None)
        } else {
            self.buffered.pop_front().map(Some).ok_or(Status::TooSlow)
        }
    }
}

fn supervise(
    model: &Path,
    cancel: &Receiver<()>,
    startup: &Sender<Status>,
    requests: Receiver<Request>,
    responses: Sender<Response>,
) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--voice-isolator-worker")
        .arg(model)
        .arg(std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    let (ready_tx, ready) = bounded(1);
    let (done_tx, done) = bounded::<()>(0);
    let pump = thread::Builder::new()
        .name("midulive-voice-isolator-pcm".into())
        .spawn(move || {
            let _done = done_tx;
            let mut result = [0];
            if output.read_exact(&mut result).is_ok() {
                let status = match result[0] {
                    b'R' => Status::Inworld,
                    b'S' => Status::TooSlow,
                    _ => Status::Unavailable,
                };
                if ready_tx.send(status).is_ok() && status == Status::Inworld {
                    if let Err(error) = pump_pcm(&mut input, &mut output, requests, responses) {
                        log::debug!("Voice Isolator PCM: {error}");
                    }
                }
            }
        });
    if let Ok(pump) = pump {
        select! {
            recv(cancel) -> _ => {},
            recv(ready) -> result => {
                if let Ok(status) = result
                    && startup.send(status).is_ok()
                    && status == Status::Inworld
                {
                    select! {
                        recv(cancel) -> _ => {},
                        recv(done) -> _ => {},
                    }
                }
            },
            default(STARTUP_TIMEOUT) => log::warn!("Voice Isolator: tiempo de inicio agotado"),
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = pump.join();
    } else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("No se pudo iniciar el transporte PCM");
    }
    Ok(())
}

// Pipe privado: un byte de reinicio y BATCH_FRAMES float32 LE por petición.
// La respuesta contiene un u32 LE con el número de bloques completos y sus muestras.
fn pump_pcm(
    input: &mut impl Write,
    output: &mut impl Read,
    requests: Receiver<Request>,
    responses: Sender<Response>,
) -> io::Result<()> {
    let mut epoch = None;
    let mut data = [0; BATCH_FRAMES * 4 + 1];
    let mut pcm = [0; BLOCK_FRAMES * 4];
    for request in requests {
        data[0] = u8::from(epoch != Some(request.epoch));
        epoch = Some(request.epoch);
        encode_pcm(&request.pcm, &mut data[1..]);
        input.write_all(&data)?;
        let mut count = [0; 4];
        output.read_exact(&mut count)?;
        let count = u32::from_le_bytes(count) as usize;
        if count > BATCH_BLOCKS + 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Voice Isolator returned too many samples",
            ));
        }
        for _ in 0..count {
            output.read_exact(&mut pcm)?;
            let response = Response {
                epoch: request.epoch,
                pcm: decode_pcm(&pcm),
            };
            if responses.send(response).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn encode_pcm(input: &[f32], bytes: &mut [u8]) {
    for (sample, bytes) in input.iter().zip(bytes.chunks_exact_mut(4)) {
        bytes.copy_from_slice(&sample.to_le_bytes());
    }
}

fn decode_pcm<const N: usize>(bytes: &[u8]) -> [f32; N] {
    let (words, _) = bytes.as_chunks::<4>();
    std::array::from_fn(|i| {
        let sample = f32::from_le_bytes(words[i]);
        if sample.is_finite() { sample } else { 0.0 }
    })
}

pub fn run_worker() -> i32 {
    match worker_main() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Voice Isolator: {error:#}");
            1
        }
    }
}

fn worker_main() -> Result<()> {
    let model = std::env::args_os().nth(2).context("Falta el modelo ONNX")?;
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{
            Resource, Rlimit, Signal, getppid, getrlimit, set_parent_process_death_signal,
            setrlimit,
        };
        let parent = std::env::args_os()
            .nth(3)
            .and_then(|id| id.to_str()?.parse::<u32>().ok());
        set_parent_process_death_signal(Some(Signal::KILL))?;
        ensure!(
            parent.is_some() && getppid().map(|pid| pid.as_raw_pid() as u32) == parent,
            "Midulive se cerró"
        );
        let meminfo = std::fs::read_to_string("/proc/meminfo")?;
        let available_kib = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok());
        ensure!(
            available_kib.is_some_and(|kib| kib >= 4 * 1024 * 1024),
            "Memoria insuficiente para Voice Isolator"
        );
        let max_as = 4 * 1024 * 1024 * 1024;
        let current = getrlimit(Resource::As);
        let soft = current.current.map_or(max_as, |limit| limit.min(max_as));
        setrlimit(
            Resource::As,
            Rlimit {
                current: Some(soft),
                maximum: current.maximum,
            },
        )?;
    }
    let mut model = onnx::Isolator::new(Path::new(&model))?;
    let silence = [0.0; BATCH_FRAMES];
    let mut output = BufWriter::new(io::stdout().lock());
    let budget = Duration::from_secs_f64(BATCH_FRAMES as f64 / f64::from(SAMPLE_RATE));
    // First step includes allocator warmup. Judge the following step on steady throughput.
    model.push(&silence)?;
    let start = Instant::now();
    model.push(&silence)?;
    let elapsed = start.elapsed();
    if elapsed >= budget {
        eprintln!(
            "Voice Isolator ONNX: {:.1}× real time on CPU",
            elapsed.as_secs_f64() / budget.as_secs_f64()
        );
        output.write_all(b"S")?;
        output.flush()?;
        return Ok(());
    }
    output.write_all(b"R")?;
    output.flush()?;

    let mut input = io::stdin().lock();
    let mut reset = [0];
    let mut data = [0; BATCH_FRAMES * 4];
    let mut pending = VecDeque::with_capacity(BATCH_FRAMES + BLOCK_FRAMES);
    while input.read(&mut reset)? == 1 {
        input.read_exact(&mut data)?;
        if reset[0] != 0 {
            pending.clear();
            model.reset();
        }
        pending.extend(model.push(&decode_pcm::<BATCH_FRAMES>(&data))?);
        let blocks = pending.len() / BLOCK_FRAMES;
        output.write_all(&(blocks as u32).to_le_bytes())?;
        let mut data = [0; BLOCK_FRAMES * 4];
        for _ in 0..blocks {
            let block: MicBlock = std::array::from_fn(|_| pending.pop_front().unwrap());
            encode_pcm(&block, &mut data);
            output.write_all(&data)?;
        }
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rnnoise_streams_across_mixer_blocks_and_forgets_previous_mic_audio() {
        let mut filter = Rnnoise::new();
        let mut seed = 1u32;
        let dry: Vec<f32> = (0..10 * BLOCK_FRAMES)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as i32 as f32 / i32::MAX as f32) * 0.1
            })
            .collect();
        let mut wet = dry.clone();
        for mixer_block in wet.as_chunks_mut::<BLOCK_FRAMES>().0 {
            filter.process(mixer_block);
        }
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
        filter.reset();
        for _ in 0..4 {
            let mut silence = [0.0; BLOCK_FRAMES];
            filter.process(&mut silence);
            assert_eq!(silence, [0.0; BLOCK_FRAMES]);
        }
    }

    #[test]
    fn worker_uses_only_current_epoch_and_abandons_late_output() {
        let (startup_tx, startup) = bounded(1);
        let (requests, request_rx) = bounded(2);
        let (response_tx, responses) = bounded(DELAY_BLOCKS);
        let (cancel, _) = bounded(0);
        let mut worker = Worker {
            startup,
            requests,
            responses,
            _cancel: cancel,
            epoch: 0,
            next: 0,
            batch: [0.0; BATCH_FRAMES],
            buffered: VecDeque::new(),
            ready: false,
        };
        startup_tx.send(Status::Inworld).unwrap();
        worker.reset();
        response_tx
            .send(Response {
                epoch: 0,
                pcm: [1.0; BLOCK_FRAMES],
            })
            .unwrap();
        response_tx
            .send(Response {
                epoch: 1,
                pcm: [0.25; BLOCK_FRAMES],
            })
            .unwrap();
        for _ in 0..DELAY_BLOCKS {
            assert!(worker.process(&[0.0; BLOCK_FRAMES]).unwrap().is_none());
            if let Ok(request) = request_rx.try_recv() {
                assert_eq!(request.epoch, 1);
            }
        }
        assert_eq!(
            worker.process(&[0.0; BLOCK_FRAMES]).unwrap(),
            Some([0.25; BLOCK_FRAMES])
        );
        assert_eq!(worker.process(&[0.0; BLOCK_FRAMES]), Err(Status::TooSlow));
    }
}
