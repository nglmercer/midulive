//! Fuente de vídeo Linux usando FFmpeg como proceso externo.
//!
//! La aplicación sigue sin enlazar `libavcodec`: `ffmpeg`/`ffprobe` se ejecutan
//! como programas del sistema y entregan NV12 + PCM f32 por pipes. Esto mantiene
//! el FFI fuera del crate principal y evita añadir una dependencia binaria al
//! paquete; si FFmpeg no está instalado la fuente lo registra y reintenta.

use super::audio::AudioInput;
use super::capture::FrameSlot;
use super::sys::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use serde::Deserialize;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const AUDIO_RATE: u32 = 48_000;
const AUDIO_CHUNK_FRAMES: usize = 480;
const AUDIO_BYTES: usize = AUDIO_CHUNK_FRAMES * 2 * 4;
const RETRY_OPEN: Duration = Duration::from_secs(5);

/// Ajustes que cambian sin reiniciar la reproducción.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproduce mientras existe; al soltarlo se detiene.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
    player: Option<JoinHandle<()>>,
}

impl VideoPlayer {
    pub fn start(path: &str, slot: Arc<FrameSlot>, control: Arc<VideoControl>, active: Arc<AtomicBool>, _fps: u32) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let player = std::thread::Builder::new()
            .name("midulive-video-linux".into())
            .spawn(move || play(&path, &slot, &ctl, &stop, active))
            .map_err(|error| log::warn!("No se pudo arrancar el hilo de vídeo Linux: {error}"))
            .ok();
        Self { cancelled, control, player }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
        if let Some(player) = self.player.take() {
            let _ = player.join();
        }
    }
}

#[derive(Debug)]
struct Probe {
    width: u32,
    height: u32,
    fps: u32,
    duration: Duration,
    has_audio: bool,
}

#[derive(Deserialize)]
struct FfprobeOutput {
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    r_frame_rate: Option<String>,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

fn probe(path: &str) -> Result<Probe, String> {
    let output = Command::new("ffprobe")
        .args([
            "-v", "error",
            "-show_entries", "stream=codec_type,width,height,r_frame_rate:format=duration",
            "-of", "json",
            path,
        ])
        .output()
        .map_err(|error| format!("no se pudo ejecutar ffprobe: {error}"))?;
    if !output.status.success() {
        return Err(format!("ffprobe rechazó {path}: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("salida ffprobe no válida: {error}"))?;
    let video = parsed
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| "el archivo no tiene pista de vídeo".to_string())?;
    let width = video.width.unwrap_or(0);
    let height = video.height.unwrap_or(0);
    if width < 2 || height < 2 {
        return Err(format!("dimensiones de vídeo no válidas: {width}x{height}"));
    }
    let fps = video
        .r_frame_rate
        .as_deref()
        .and_then(parse_rate)
        .unwrap_or(30)
        .clamp(1, 120);
    let duration = parsed
        .format
        .and_then(|format| format.duration)
        .and_then(|duration| duration.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or_default();
    let has_audio = parsed.streams.iter().any(|stream| stream.codec_type.as_deref() == Some("audio"));
    // NV12 necesita dimensiones pares; el escalador de FFmpeg las recorta al par inferior.
    Ok(Probe { width: width / 2 * 2, height: height / 2 * 2, fps, duration, has_audio })
}

fn parse_rate(rate: &str) -> Option<u32> {
    let (num, den) = rate.split_once('/')?;
    let (num, den) = (num.parse::<f64>().ok()?, den.parse::<f64>().ok()?);
    (num > 0.0 && den > 0.0).then(|| (num / den).round() as u32)
}

struct Pass {
    video_rx: Option<Receiver<Vec<u8>>>,
    audio_rx: Option<Receiver<Vec<f32>>>,
    children: Vec<Child>,
    readers: Vec<JoinHandle<()>>,
}

impl Drop for Pass {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            // Un SIGKILL no se entrega mientras el proceso está SIGSTOP; reanudarlo
            // antes de wait evita colgar el cierre de una fuente oculta.
            platform::process::set_process_suspended(child.id(), false);
        }
        for child in &mut self.children {
            let _ = child.wait();
        }
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}

impl Pass {
    fn open(path: &str, probe: &Probe) -> Result<Self, String> {
        let video = Command::new("ffmpeg")
            .args([
                "-nostdin", "-hide_banner", "-loglevel", "error",
                "-i", path,
                "-map", "0:v:0", "-an", "-sn", "-dn",
                "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                "-r", &probe.fps.to_string(),
                "-f", "rawvideo", "-pix_fmt", "nv12", "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("no se pudo ejecutar ffmpeg: {error}"))?;
        let mut children = Vec::new();
        let mut readers = Vec::new();
        let frame_len = (probe.width * probe.height * 3 / 2) as usize;
        let (video_tx, video_rx) = sync_channel::<Vec<u8>>(2);
        readers.push(spawn_pipe_reader(video, frame_len, video_tx, &mut children)?);

        let audio_rx = if probe.has_audio {
            let audio = Command::new("ffmpeg")
                .args([
                    "-nostdin", "-hide_banner", "-loglevel", "error",
                    "-i", path,
                    "-map", "0:a:0", "-vn", "-sn", "-dn",
                    "-f", "f32le", "-ac", "2", "-ar", &AUDIO_RATE.to_string(), "pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("no se pudo ejecutar ffmpeg para audio: {error}"))?;
            let (audio_tx, audio_rx) = sync_channel::<Vec<f32>>(12);
            readers.push(spawn_audio_reader(audio, audio_tx, &mut children)?);
            Some(audio_rx)
        } else {
            None
        };
        Ok(Self { video_rx: Some(video_rx), audio_rx, children, readers })
    }
}

fn spawn_pipe_reader(
    mut child: Child,
    len: usize,
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    children: &mut Vec<Child>,
) -> Result<JoinHandle<()>, String> {
    let mut stdout = child.stdout.take().ok_or_else(|| "ffmpeg no abrió stdout".to_string())?;
    children.push(child);
    std::thread::Builder::new()
        .name("midulive-video-read".into())
        .spawn(move || {
            loop {
                let mut frame = vec![0; len];
                if stdout.read_exact(&mut frame).is_err() || tx.send(frame).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("no se pudo crear el lector de vídeo ffmpeg: {error}"))
}

fn spawn_audio_reader(
    mut child: Child,
    tx: std::sync::mpsc::SyncSender<Vec<f32>>,
    children: &mut Vec<Child>,
) -> Result<JoinHandle<()>, String> {
    let mut stdout = child.stdout.take().ok_or_else(|| "ffmpeg no abrió stdout de audio".to_string())?;
    children.push(child);
    std::thread::Builder::new()
        .name("midulive-video-audio".into())
        .spawn(move || {
            loop {
                let mut bytes = vec![0; AUDIO_BYTES];
                if stdout.read_exact(&mut bytes).is_err() {
                    break;
                }
                let samples = bytes
                    .chunks_exact(4)
                    .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap_or([0; 4])))
                    .collect::<Vec<_>>();
                if tx.send(samples).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("no se pudo crear el lector de audio ffmpeg: {error}"))
}

fn play(path: &str, slot: &FrameSlot, control: &VideoControl, cancelled: &AtomicBool, active: Arc<AtomicBool>) {
    if path.is_empty() {
        return;
    }
    let mut retry_at = Instant::now();
    while !cancelled.load(Ordering::Relaxed) {
        if !std::path::Path::new(path).is_file() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        if Instant::now() < retry_at {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let probe = match probe(path) {
            Ok(probe) => probe,
            Err(error) => {
                log::warn!("No se pudo analizar el vídeo {path}: {error}");
                retry_at = Instant::now() + RETRY_OPEN;
                continue;
            }
        };
        let mut pass = match Pass::open(path, &probe) {
            Ok(pass) => pass,
            Err(error) => {
                log::warn!("No se pudo reproducir el vídeo {path}: {error}");
                retry_at = Instant::now() + RETRY_OPEN;
                continue;
            }
        };
        log::info!(
            "Vídeo Linux por FFmpeg externo: {}x{} a {} fps{}",
            probe.width,
            probe.height,
            probe.fps,
            if probe.has_audio { " con audio" } else { "" }
        );
        let started = Instant::now() + Duration::from_millis(100);
        let audio_done = start_audio_pacer(pass.audio_rx.take(), started, control, active.clone());
        if let Some(video_rx) = pass.video_rx.take() {
            let pids = pass.children.iter().map(|child| child.id()).collect::<Vec<_>>();
            run_video(video_rx, &probe, started, slot, &active, cancelled, &pids);
        }
        control.audio.clear();
        drop(pass);
        if let Some(audio_done) = audio_done {
            let _ = audio_done.join();
        }
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        if !control.looping.load(Ordering::Relaxed) {
            while !control.looping.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn start_audio_pacer(
    rx: Option<Receiver<Vec<f32>>>,
    started: Instant,
    control: &VideoControl,
    active: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    let rx = rx?;
    let audio = control.audio.clone();
    std::thread::Builder::new()
        .name("midulive-video-audio-clock".into())
        .spawn(move || {
            let step = Duration::from_secs_f64(AUDIO_CHUNK_FRAMES as f64 / AUDIO_RATE as f64);
            let mut index = 0u64;
            let mut started = started;
            let mut suspended_at = None;
            loop {
                if !active.load(Ordering::Relaxed) {
                    if suspended_at.is_none() {
                        suspended_at = Some(Instant::now());
                    }
                    // Vaciar la cola mientras el proceso se detiene permite detectar
                    // también el fin del archivo o su cierre durante la pausa.
                    match rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(_) => index += 1,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    continue;
                }
                if let Some(at) = suspended_at.take() {
                    // El proceso ffmpeg queda SIGSTOP mientras la fuente está oculta;
                    // desplazar el reloj evita una ráfaga de audio/video atrasado al volver.
                    started += at.elapsed();
                }
                let samples = match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(samples) => samples,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let at = started + step.mul_f64(index as f64);
                if let Some(wait) = at.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait.min(step));
                }
                audio.push_interleaved(&samples, 2, Some(at));
                index += 1;
            }
        })
        .ok()
}


fn run_video(
    video_rx: Receiver<Vec<u8>>,
    probe: &Probe,
    started: Instant,
    slot: &FrameSlot,
    active: &AtomicBool,
    cancelled: &AtomicBool,
    pids: &[u32],
) {
    let Some(pool) = BufferPool::new(
        probe.width,
        probe.height,
        PIXEL_FORMAT_NV12_VIDEO_RANGE,
        ColorMatrix::Bt709,
    ) else {
        return;
    };
    let step = Duration::from_secs_f64(1.0 / probe.fps as f64);
    let mut index = 0u64;
    let mut suspended = false;
    let mut suspended_at = None;
    let mut started = started;
    while !cancelled.load(Ordering::Relaxed) {
        let is_active = active.load(Ordering::Relaxed);
        if is_active == suspended {
            suspended = !is_active;
            if suspended {
                suspended_at = Some(Instant::now());
            } else if let Some(at) = suspended_at.take() {
                started += at.elapsed();
            }
            for pid in pids {
                platform::process::set_process_suspended(*pid, suspended);
            }
        }
        if suspended {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let frame = match video_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(frame) => frame,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let at = started + step.mul_f64(index as f64);
        if let Some(wait) = at.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait.min(Duration::from_millis(100)));
        }
        if let Some(frame) = write_nv12(&pool, &frame, probe.width as usize, probe.height as usize)
        {
            slot.publish(frame);
        }
        index += 1;
    }
    if suspended {
        for pid in pids {
            platform::process::set_process_suspended(*pid, false);
        }
    }
    // Si el vídeo termina antes que la duración declarada (audio más largo),
    // conserva el último fotograma hasta completar la pasada.
    if !probe.duration.is_zero() {
        let end = started + probe.duration;
        while !cancelled.load(Ordering::Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn write_nv12(pool: &BufferPool, data: &[u8], width: usize, height: usize) -> Option<PixelBuffer> {
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    if data.len() < width * height + width * chroma_h {
        return None;
    }
    let mut buffer = pool.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        {
            let plane = lock.plane_mut(0)?;
            for y in 0..height {
                let src = &data[y * width..(y + 1) * width];
                let start = y * plane.stride;
                plane.data[start..start + width].copy_from_slice(src);
            }
        }
        {
            let plane = lock.plane_mut(1)?;
            let base = width * height;
            for y in 0..chroma_h {
                let row = chroma_w * 2;
                let src = &data[base + y * row..base + (y + 1) * row];
                let start = y * plane.stride;
                plane.data[start..start + row].copy_from_slice(src);
            }
        }
    }
    Some(buffer.into_shared())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_media_publishes_video_and_audio() {
        let path = std::env::temp_dir().join(format!("midulive-media-test-{}.mp4", std::process::id()));
        let created = Command::new("ffmpeg")
            .args([
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=20",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                "-t", "1", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-c:a", "aac",
            ])
            .arg(&path)
            .status()
            .ok()
            .is_some_and(|status| status.success());
        if !created {
            eprintln!("ffmpeg no está disponible: se omite la prueba de medios");
            return;
        }
        let slot = Arc::new(FrameSlot::default());
        let control = Arc::new(VideoControl::default());
        control.looping.store(false, Ordering::Relaxed);
        let active = Arc::new(AtomicBool::new(true));
        let player = VideoPlayer::start(path.to_str().unwrap_or_default(), slot.clone(), control.clone(), active, 30);
        let Some((frame, _)) = slot.wait_newer(0, Duration::from_secs(5)) else {
            panic!("la fuente de vídeo no publicó ningún frame");
        };
        assert_eq!((frame.width(), frame.height()), (160, 90));
        assert_eq!(frame.pixel_format(), PIXEL_FORMAT_NV12_VIDEO_RANGE);
        for _ in 0..30 {
            if control.audio.is_live() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(control.audio.is_live(), "el audio del vídeo no llegó a la entrada");
        drop(player);
    }
}
