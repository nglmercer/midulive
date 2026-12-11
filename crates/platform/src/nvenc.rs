//! H.264/HEVC por hardware NVIDIA (NVENC) en Linux.
//!
//! Es el primer backend hardware disponible mientras se completa el camino
//! multi-vendor de Vulkan Video. `rusty_nvenc` carga `libnvidia-encode` en
//! tiempo de ejecución: en máquinas sin NVIDIA la creación falla de forma
//! explícita y H.264 usa el fallback OpenH264.

use crate::cv::{PixelBuffer, PIXEL_FORMAT_NV12_FULL_RANGE, PIXEL_FORMAT_NV12_VIDEO_RANGE};
use crate::h264::EncodedFrame;
use rusty_nvenc::{Bitrate, Config, Encoder, Frame, Preset, Profile, RateControl, Tuning};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvencH264Profile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    H264,
    Hevc,
}

/// Codificador NVENC. La API pública histórica de este módulo usa el alias
/// `NvencH264Encoder`; `new_hevc` crea la variante HEVC del mismo backend.
pub struct NvencEncoder {
    encoder: Encoder,
    codec: Codec,
    width: usize,
    height: usize,
    fps: u32,
    abr: bool,
    frame_index: u64,
    config_sent: bool,
}

pub type NvencH264Encoder = NvencEncoder;

impl NvencEncoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_sec: u32,
        profile: NvencH264Profile,
        abr: bool,
        real_time: bool,
    ) -> Result<Self, String> {
        Self::new_codec(
            Codec::H264,
            width,
            height,
            fps,
            bitrate_kbps,
            keyframe_sec,
            Some(profile),
            abr,
            real_time,
        )
    }

    pub fn new_hevc(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_sec: u32,
        abr: bool,
        real_time: bool,
    ) -> Result<Self, String> {
        Self::new_codec(
            Codec::Hevc,
            width,
            height,
            fps,
            bitrate_kbps,
            keyframe_sec,
            None,
            abr,
            real_time,
        )
    }

    fn new_codec(
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_sec: u32,
        profile: Option<NvencH264Profile>,
        abr: bool,
        real_time: bool,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!("resolución NVENC no admitida: {width}x{height}"));
        }
        let fps = fps.max(1);
        let mut config = match codec {
            Codec::H264 => Config::h264(width, height),
            Codec::Hevc => Config::hevc(width, height),
        };
        config.frame_rate = (fps, 1);
        config.preset = if real_time { Preset::P1 } else { Preset::P4 };
        config.tuning = if real_time {
            Tuning::UltraLowLatency
        } else {
            Tuning::LowLatency
        };
        if let Some(profile) = profile {
            config.profile = match profile {
                NvencH264Profile::Baseline => Profile::H264Baseline,
                NvencH264Profile::Main => Profile::H264Main,
                NvencH264Profile::High => Profile::H264High,
            };
        }
        config.rate_control = rate_control(bitrate_kbps, fps, abr);
        // El reloj de keyframes del engine decide cada IDR. Un GOP infinito evita
        // IDR extra del driver entre destinos con distinta suerte de congestión.
        config.gop_length = Some(Config::INFINITE_GOP);
        let _ = keyframe_sec;
        config.b_frames = Some(0);
        config.zero_reorder_delay = Some(true);
        config.output_delay = Some(0);
        let encoder = Encoder::new(&config).map_err(|error| error.to_string())?;
        Ok(Self {
            encoder,
            codec,
            width: width as usize,
            height: height as usize,
            fps,
            abr,
            frame_index: 0,
            config_sent: false,
        })
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        self.encoder
            .reconfigure(rate_control(kbps, self.fps, self.abr))
            .is_ok()
    }

    pub fn encode_nv12(
        &mut self,
        frame: &PixelBuffer,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, String> {
        if frame.width() != self.width || frame.height() != self.height || !frame.is_planar() {
            return Err("el frame no es NV12 del tamaño configurado".into());
        }
        if !matches!(
            frame.pixel_format(),
            PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE
        ) {
            return Err("formato de frame no admitido".into());
        }
        let lock = frame.lock_read().ok_or("frame bloqueado")?;
        let y_plane = lock.plane(0).ok_or("sin plano Y")?;
        let uv_plane = lock.plane(1).ok_or("sin plano UV")?;
        if y_plane.stride < self.width || uv_plane.stride < self.width {
            return Err("strides NV12 demasiado cortos".into());
        }
        let index = self.frame_index;
        self.frame_index += 1;
        let input = Frame {
            y: y_plane.data,
            y_stride: y_plane.stride,
            uv: uv_plane.data,
            uv_stride: uv_plane.stride,
            pts: index,
            duration: 0,
            force_keyframe,
        };
        let packet = self
            .encoder
            .encode(&input)
            .map_err(|error| error.to_string())?;
        drop(lock);
        let Some(packet) = packet else {
            return Ok(EncodedFrame {
                avcc: Vec::new(),
                keyframe: false,
                config: None,
            });
        };
        match self.codec {
            Codec::H264 => crate::annexb::convert_h264_annexb(
                &packet.data,
                packet.keyframe,
                &mut self.config_sent,
            ),
            Codec::Hevc => crate::annexb::convert_hevc_annexb(
                &packet.data,
                packet.keyframe,
                &mut self.config_sent,
            ),
        }
    }
}

/// ¿La GPU NVIDIA activa tiene codificador HEVC? Se consulta una vez por proceso.
pub fn hevc_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        use rusty_nvenc::{Codec, CudaContext, Driver, Session};
        use std::sync::Arc;
        let available = (|| {
            let driver = Arc::new(Driver::load().ok()?);
            let cuda = Arc::new(CudaContext::create(0).ok()?);
            let session = Session::open(driver, cuda).ok()?;
            Some(session.codecs().ok()?.contains(&Codec::Hevc))
        })();
        available.unwrap_or(false)
    })
}

fn rate_control(kbps: u32, fps: u32, abr: bool) -> RateControl {
    let bits = kbps.clamp(100, 500_000).saturating_mul(1000);
    if abr {
        // ABR de la app: media objetivo con margen de pico. NVENC lo implementa
        // como VBR; CBR sigue siendo el modo recomendado para directo.
        RateControl::vbr(bits, bits.saturating_mul(2))
    } else {
        let mut bitrate = Bitrate::new(bits);
        bitrate.vbv_buffer_size = bitrate.one_frame_vbv((fps.max(1), 1));
        RateControl::Cbr(bitrate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{BufferPool, ColorMatrix, PIXEL_FORMAT_NV12_VIDEO_RANGE};

    fn test_frame(pool: &BufferPool, index: usize) -> PixelBuffer {
        let mut frame = pool.next_mut().unwrap();
        {
            let mut lock = frame.lock().unwrap();
            let y = lock.plane_mut(0).unwrap();
            for row in 0..240 {
                for x in 0..320 {
                    y.data[row * y.stride + x] = ((x + index * 20) / 2) as u8;
                }
            }
        }
        frame.into_shared()
    }

    #[test]
    fn nvenc_encodes_h264_when_nvidia_is_available() {
        let mut encoder = match NvencH264Encoder::new(
            320,
            240,
            30,
            1_000,
            2,
            NvencH264Profile::High,
            false,
            true,
        ) {
            Ok(encoder) => encoder,
            Err(error) => {
                eprintln!("NVENC no disponible; se omite la prueba hardware: {error}");
                return;
            }
        };
        let pool =
            BufferPool::new(320, 240, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        let mut first = None;
        for index in 0..4 {
            let frame = test_frame(&pool, index);
            let encoded = encoder.encode_nv12(&frame, index == 0).unwrap();
            if index == 0 {
                first = Some(encoded);
            }
        }
        let first = first.unwrap();
        assert!(first.keyframe);
        assert!(!first.avcc.is_empty());
        assert!(first.config.is_some());
    }

    #[test]
    fn nvenc_encodes_hevc_when_nvidia_is_available() {
        if !hevc_available() {
            eprintln!("NVENC HEVC no disponible; se omite la prueba hardware");
            return;
        }
        let mut encoder = NvencEncoder::new_hevc(320, 240, 30, 1_000, 2, false, true).unwrap();
        let pool =
            BufferPool::new(320, 240, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        let frame = test_frame(&pool, 0);
        let encoded = encoder.encode_nv12(&frame, true).unwrap();
        assert!(encoded.keyframe);
        assert!(!encoded.avcc.is_empty());
        let config = encoded.config.expect("hvcC en el primer IDR");
        assert_eq!(config[0], 1);
        assert!(config.len() > 40);
    }
}
