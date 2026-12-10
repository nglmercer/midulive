//! Codificador de vídeo en Linux.
//!
//! Selección de backend Vulkan Video/VA-API/NVENC/OpenH264. Los codificadores
//! comparten el reloj de keyframes, los PTS y la salida FLV del motor.

use super::flv::{self, MediaPacket};
use super::sys::PixelBuffer;
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    pub real_time: bool,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    Now,
    Recovery,
}

pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    pub index: u64,
    pub fps: u32,
    pub align: u64,
}

const RECOVERY_MAX_WAIT_SEC: u64 = 3;
const NO_GOP: u64 = u64::MAX;

pub struct KeyframeClock(Mutex<ClockState>);

struct ClockState {
    now: bool,
    recovery: bool,
    last_gop: u64,
    last_key_tick: u64,
    decided: Option<(u64, bool)>,
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockState {
            now: true,
            recovery: false,
            last_gop: NO_GOP,
            last_key_tick: NO_GOP,
            decided: None,
        })))
    }

    fn request(&self, need: KeyframeNeed) {
        let mut state = self.0.lock();
        match need {
            KeyframeNeed::Now => state.now = true,
            KeyframeNeed::Recovery => state.recovery = true,
        }
    }

    fn decide(&self, tick: FrameTick, keyframe_sec: u32) -> bool {
        let mut state = self.0.lock();
        if let Some((index, keyframe)) = state.decided
            && index == tick.index
        {
            return keyframe;
        }
        if !tick.index.is_multiple_of(tick.align.max(1)) {
            return false;
        }
        let fps = u64::from(tick.fps.max(1));
        let gop_ticks = (fps * u64::from(keyframe_sec.clamp(1, 10))).max(1);
        let gop = tick.index / gop_ticks;
        let scheduled = std::mem::replace(&mut state.last_gop, gop) != gop;
        let now = std::mem::take(&mut state.now);
        let recovery = state.recovery && {
            let max_wait = RECOVERY_MAX_WAIT_SEC * fps;
            let until_next = gop_ticks - tick.index % gop_ticks;
            let last = state.last_key_tick;
            until_next > max_wait && (last == NO_GOP || tick.index.saturating_sub(last) >= max_wait)
        };
        let keyframe = scheduled || now || recovery;
        if keyframe {
            state.recovery = false;
            state.last_key_tick = tick.index;
        }
        state.decided = Some((tick.index, keyframe));
        keyframe
    }
}

struct EncodedOutput {
    encoded: platform::h264::EncodedFrame,
    pts_ms: u64,
}

fn one_output(encoded: platform::h264::EncodedFrame, pts_ms: u64) -> Vec<EncodedOutput> {
    vec![EncodedOutput { encoded, pts_ms }]
}

fn vulkan_outputs(frames: Vec<platform::vulkan_video::VulkanEncodedFrame>) -> Vec<EncodedOutput> {
    frames
        .into_iter()
        .map(|frame| EncodedOutput {
            encoded: frame.frame,
            pts_ms: frame.pts_ms,
        })
        .collect()
}

fn vaapi_outputs(frames: Vec<(platform::h264::EncodedFrame, u64)>) -> Vec<EncodedOutput> {
    frames.into_iter().map(|(encoded, pts_ms)| EncodedOutput { encoded, pts_ms }).collect()
}

enum LinuxEncoderBackend {
    VulkanVideo(platform::vulkan_video::VulkanVideoEncoder),
    Vaapi(platform::vaapi::VaapiEncoder),
    Nvenc(platform::nvenc::NvencH264Encoder),
    OpenH264(platform::h264::H264Encoder),
}

impl LinuxEncoderBackend {
    fn encode_nv12(
        &mut self,
        frame: &PixelBuffer,
        keyframe: bool,
        pts_ms: u64,
    ) -> Result<Vec<EncodedOutput>, String> {
        match self {
            Self::VulkanVideo(encoder) => encoder
                .encode_nv12(frame, keyframe, pts_ms)
                .map(vulkan_outputs),
            Self::Vaapi(encoder) => encoder.encode_nv12(frame, keyframe, pts_ms).map(vaapi_outputs),
            Self::Nvenc(encoder) => encoder
                .encode_nv12(frame, keyframe)
                .map(|encoded| one_output(encoded, pts_ms)),
            Self::OpenH264(encoder) => encoder
                .encode_nv12(frame, keyframe)
                .map(|encoded| one_output(encoded, pts_ms)),
        }
    }

    fn hardware(cfg: &VideoEncoderConfig) -> Result<Self, String> {
        let hevc = cfg.kind.is_hevc();
        let abr = cfg.rate_control == RateControl::Abr;
        let codec = if hevc {
            platform::vulkan_video::VulkanVideoCodec::Hevc
        } else {
            platform::vulkan_video::VulkanVideoCodec::H264
        };
        let vulkan_error = match platform::vulkan_video::VulkanVideoEncoder::new(
            codec, cfg.width, cfg.height, cfg.fps, cfg.bitrate_kbps, cfg.keyframe_sec, abr, cfg.real_time,
        ) {
            Ok(encoder) => {
                log::info!("{codec:?}: codificación Vulkan Video activa");
                return Ok(Self::VulkanVideo(encoder));
            }
            Err(error) => error,
        };
        let va_profile = match cfg.profile {
            H264Profile::Baseline => platform::vaapi::Profile::Baseline,
            H264Profile::Main => platform::vaapi::Profile::Main,
            H264Profile::High => platform::vaapi::Profile::High,
        };
        let va_error = match platform::vaapi::VaapiEncoder::new(
            cfg.width, cfg.height, cfg.fps, cfg.bitrate_kbps, cfg.keyframe_sec, hevc, va_profile, abr,
        ) {
            Ok(encoder) => {
                log::info!("{codec:?}: codificación VA-API activa en {}", encoder.device().display());
                return Ok(Self::Vaapi(encoder));
            }
            Err(error) => error,
        };
        let nvenc_profile = match cfg.profile {
            H264Profile::Baseline => platform::nvenc::NvencH264Profile::Baseline,
            H264Profile::Main => platform::nvenc::NvencH264Profile::Main,
            H264Profile::High => platform::nvenc::NvencH264Profile::High,
        };
        let nvenc = if hevc {
            platform::nvenc::NvencEncoder::new_hevc(
                cfg.width, cfg.height, cfg.fps, cfg.bitrate_kbps, cfg.keyframe_sec, abr, cfg.real_time,
            )
        } else {
            platform::nvenc::NvencH264Encoder::new(
                cfg.width, cfg.height, cfg.fps, cfg.bitrate_kbps, cfg.keyframe_sec, nvenc_profile, abr, cfg.real_time,
            )
        };
        match nvenc {
            Ok(encoder) => {
                log::info!("{codec:?}: codificación NVENC activa");
                Ok(Self::Nvenc(encoder))
            }
            Err(error) => Err(format!("Vulkan Video: {vulkan_error}; VA-API: {va_error}; NVENC: {error}")),
        }
    }
}

pub struct VideoEncoder {
    cfg: VideoEncoderConfig,
    track: u8,
    input_size: (u32, u32),
    encoder: Mutex<LinuxEncoderBackend>,
    /// Serializa un envío completo, incluidos sus paquetes, con el cierre final.
    submission: Mutex<()>,
    finished: AtomicBool,
    hardware: bool,
    bitrate_kbps: AtomicU32,
    encoded: AtomicU64,
    failed: AtomicU64,
    keyframes: Arc<KeyframeClock>,
    sink: Arc<PacketSink>,
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(
        cfg: &VideoEncoderConfig,
        track: u8,
        input_size: (u32, u32),
        sink: PacketSink,
    ) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        input_size: (u32, u32),
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let backend = if cfg.kind == EncoderKind::H264Software {
            None
        } else {
            match LinuxEncoderBackend::hardware(cfg) {
                Ok(backend) => Some(backend),
                Err(error) if cfg.kind.is_hevc() => bail!("HEVC Linux no disponible ({error})"),
                Err(error) => {
                    log::warn!("H.264 Linux usa OpenH264 ({error})");
                    None
                }
            }
        };
        let hardware = matches!(backend, Some(LinuxEncoderBackend::Nvenc(_) | LinuxEncoderBackend::VulkanVideo(_)));
        let encoder = match backend {
            Some(backend) => backend,
            None => LinuxEncoderBackend::OpenH264(
                platform::h264::H264Encoder::new(
                    cfg.width, cfg.height, cfg.fps, cfg.bitrate_kbps, cfg.keyframe_sec, cfg.profile == H264Profile::High,
                ).map_err(anyhow::Error::msg)?,
            ),
        };
        Ok(Self {
            cfg: cfg.clone(),
            track,
            input_size,
            encoder: Mutex::new(encoder),
            submission: Mutex::new(()),
            finished: AtomicBool::new(false),
            hardware,
            bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps),
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            keyframes,
            sink: Arc::new(sink),
        })
    }

    pub fn hardware(&self) -> Option<bool> {
        // VA-API describe la interfaz, no si el driver se apoya en CPU o GPU.
        if matches!(&*self.encoder.lock(), LinuxEncoderBackend::Vaapi(_)) {
            return None;
        }
        Some(self.hardware)
    }

    pub fn backend_name(&self) -> &'static str {
        match &*self.encoder.lock() {
            LinuxEncoderBackend::VulkanVideo(_) => "Vulkan Video",
            LinuxEncoderBackend::Vaapi(_) => "VA-API",
            LinuxEncoderBackend::Nvenc(_) => "NVENC",
            LinuxEncoderBackend::OpenH264(_) => "OpenH264",
        }
    }

    pub fn accepts_gpu_frames(&self) -> bool {
        matches!(
            &*self.encoder.lock(),
            LinuxEncoderBackend::VulkanVideo(_)
        )
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.clamp(100, 500_000);
        // Mantener el mutex evita que un frame entre entre el flush y la
        // recreación del encoder. Sus paquetes conservan el PTS original.
        let (changed, outputs) = {
            let mut backend = self.encoder.lock();
            if self.finished.load(Ordering::Relaxed) {
                return false;
            }
            match &mut *backend {
                LinuxEncoderBackend::VulkanVideo(encoder) => {
                    let drained = match encoder.flush() {
                        Ok(frames) => vulkan_outputs(frames),
                        Err(error) => {
                            log::warn!("vídeo Linux: no se pudo vaciar Vulkan Video antes del bitrate: {error}");
                            Vec::new()
                        }
                    };
                    let changed = encoder.set_bitrate(kbps);
                    if changed {
                        self.bitrate_kbps.store(kbps, Ordering::Relaxed);
                    }
                    (changed, drained)
                }
                LinuxEncoderBackend::Vaapi(encoder) => match encoder.set_bitrate(kbps) {
                    Ok(()) => {
                        self.bitrate_kbps.store(kbps, Ordering::Relaxed);
                        self.request(KeyframeNeed::Now);
                        (true, Vec::new())
                    }
                    Err(error) => {
                        log::warn!("VA-API: no se pudo cambiar el bitrate: {error}");
                        (false, Vec::new())
                    }
                },
                LinuxEncoderBackend::Nvenc(encoder) => {
                    let changed = encoder.set_bitrate(kbps);
                    if changed {
                        self.bitrate_kbps.store(kbps, Ordering::Relaxed);
                    }
                    (changed, Vec::new())
                }
                LinuxEncoderBackend::OpenH264(encoder) => {
                    let changed = encoder.set_bitrate(kbps);
                    if changed {
                        self.bitrate_kbps.store(kbps, Ordering::Relaxed);
                    }
                    (changed, Vec::new())
                }
            }
        };
        for output in outputs {
            self.emit_encoded(output.encoded, output.pts_ms);
        }
        changed
    }

    pub fn request(&self, need: KeyframeNeed) {
        self.keyframes.request(need);
    }

    fn keyframe_at(&self, tick: FrameTick) -> bool {
        self.keyframes.decide(tick, self.cfg.keyframe_sec)
    }

    #[cfg(test)]
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let fps = self.cfg.fps.max(1);
        let tick = FrameTick {
            index: pts_ms * u64::from(fps) / 1000,
            fps,
            align: 1,
        };
        self.encode_at(frame, pts_ms, duration_ms, tick)
    }

    pub fn encode_at(
        &self,
        frame: &PixelBuffer,
        pts_ms: u64,
        _duration_ms: u64,
        tick: FrameTick,
    ) -> bool {
        let _submission = self.submission.lock();
        if self.finished.load(Ordering::Relaxed) {
            // El compositor puede conservar un snapshot anterior de la sesión.
            return true;
        }
        let keyframe = self.keyframe_at(tick);
        if frame.width() as u32 != self.input_size.0 || frame.height() as u32 != self.input_size.1 {
            self.failed.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let outputs = self.encoder.lock().encode_nv12(frame, keyframe, pts_ms);
        let outputs = match outputs {
            Ok(outputs) => outputs,
            Err(error) => {
                log::warn!("vídeo Linux: {error}");
                self.failed.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        };
        let mut ok = true;
        for output in outputs {
            ok &= self.emit_encoded(output.encoded, output.pts_ms);
        }
        ok
    }

    fn emit_encoded(&self, encoded: platform::h264::EncodedFrame, pts_ms: u64) -> bool {
        if encoded.avcc.is_empty() {
            // Frame omitido por control de bitrate: no es un fallo del pipeline.
            return true;
        }
        let hevc = self.cfg.kind.is_hevc();
        if let Some(config) = encoded.config {
            (self.sink)(flv::video_sequence_header_track(&config, hevc, self.track));
        }
        let len = encoded.avcc.len();
        let Some(packet) = flv::video_frame_track(
            len,
            encoded.keyframe,
            pts_ms as u32,
            0,
            hevc,
            self.track,
            |dst| {
                dst.extend_from_slice(&encoded.avcc);
                true
            },
        ) else {
            self.failed.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        (self.sink)(packet);
        self.encoded.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Drena los encoders asíncronos antes de soltar la sesión. Sin este flush
    /// los últimos frames quedarían dentro del codificador al cerrar grabación.
    pub fn flush(&self) {
        let _submission = self.submission.lock();
        let outputs = {
            let mut backend = self.encoder.lock();
            if self.finished.swap(true, Ordering::Relaxed) {
                return;
            }
            match &mut *backend {
                LinuxEncoderBackend::VulkanVideo(encoder) => match encoder.flush() {
                    Ok(frames) => vulkan_outputs(frames),
                    Err(error) => {
                        log::warn!("vídeo Linux: no se pudo vaciar Vulkan Video: {error}");
                        Vec::new()
                    }
                },
                LinuxEncoderBackend::Vaapi(encoder) => match encoder.flush() {
                    Ok(frames) => vaapi_outputs(frames),
                    Err(error) => {
                        log::warn!("VA-API: no se pudo vaciar la cola: {error}");
                        Vec::new()
                    }
                },
                _ => Vec::new(),
            }
        };
        for output in outputs {
            self.emit_encoded(output.encoded, output.pts_ms);
        }
    }

    pub fn frames_encoded(&self) -> u64 {
        self.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
#[test]
fn late_video_frames_are_discarded_after_final_drain() {
    use platform::cv::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE};

    let cfg = VideoEncoderConfig {
        width: 64, height: 64, fps: 30, bitrate_kbps: 400, keyframe_sec: 2,
        kind: EncoderKind::H264Software, profile: H264Profile::High,
        rate_control: RateControl::Cbr, real_time: true,
    };
    let encoder = VideoEncoder::new(&cfg, Box::new(|_| {})).unwrap();
    let pool = BufferPool::new(64, 64, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
    let frame = pool.next().unwrap();

    assert!(encoder.encode(&frame, 0, 33));
    encoder.flush();
    let count = encoder.frames_encoded();
    assert_eq!(count, 1);
    assert!(encoder.encode(&frame, 33, 33));
    assert!(!encoder.set_bitrate(300));
    encoder.flush();
    assert_eq!(encoder.frames_encoded(), count);
    assert_eq!(encoder.frames_failed(), 0);
}
