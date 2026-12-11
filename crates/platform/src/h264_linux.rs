//! H.264 por software en Linux mediante OpenH264.
//!
//! Es el fallback CPU de los backends hardware NVENC/Vulkan Video. La conversión NV12→I420
//! es temporal: el camino Vulkan/DMA-BUF alimentará al codificador hardware sin
//! copias. Todo el uso de OpenH264 queda encapsulado aquí.

use crate::cv::{PIXEL_FORMAT_NV12_FULL_RANGE, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile, RateControlMode, UsageType, VuiConfig};
use openh264::formats::YUVSlices;

pub struct H264Encoder {
    encoder: Encoder,
    width: usize,
    height: usize,
    fps: u32,
    keyframe_interval: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    config_sent: bool,
    high_profile: bool,
}

pub struct EncodedFrame {
    /// NALUs en formato AVCC (longitud big-endian de 4 bytes + NAL), sin SPS/PPS.
    pub avcc: Vec<u8>,
    pub keyframe: bool,
    /// AVCDecoderConfigurationRecord cuando se conoce por primera vez.
    pub config: Option<Vec<u8>>,
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32, keyframe_sec: u32, high_profile: bool) -> Result<Self, String> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 || width > 3840 || height > 2160 {
            return Err(format!("resolución H.264 no admitida: {width}x{height}"));
        }
        let (width, height) = (width as usize, height as usize);
        let mut config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1000)))
            .max_frame_rate(FrameRate::from_hz(fps.max(1) as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps.saturating_mul(keyframe_sec.clamp(1, 10))))
            .num_threads(0)
            .vui(VuiConfig::bt709());
        if high_profile {
            config = config.profile(Profile::High);
        }
        let encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config).map_err(|e| e.to_string())?;
        let pixels = width * height;
        Ok(Self {
            encoder,
            width,
            height,
            fps: fps.max(1),
            keyframe_interval: fps.saturating_mul(keyframe_sec.clamp(1, 10)).max(1),
            y: vec![0; pixels],
            u: vec![0; pixels / 4],
            v: vec![0; pixels / 4],
            config_sent: false,
            high_profile,
        })
    }

    pub fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    /// Cambia el bitrate recreando internamente el estado sólo si OpenH264 no lo admite en caliente.
    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        let width = self.width as u32;
        let height = self.height as u32;
        let fps = self.fps;
        let interval = self.keyframe_interval / fps.max(1);
        if let Ok(mut next) = Self::new(width, height, fps, kbps, interval, self.high_profile) {
            next.force_keyframe();
            *self = next;
            true
        } else {
            false
        }
    }

    pub fn encode_nv12(&mut self, frame: &PixelBuffer, force_keyframe: bool) -> Result<EncodedFrame, String> {
        if frame.width() != self.width || frame.height() != self.height || !frame.is_planar() {
            return Err("el frame no es NV12 del tamaño configurado".into());
        }
        if !matches!(frame.pixel_format(), PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE) {
            return Err("formato de frame no admitido".into());
        }
        let lock = frame.lock_read().ok_or("frame bloqueado")?;
        let y_plane = lock.plane(0).ok_or("sin plano Y")?;
        let uv_plane = lock.plane(1).ok_or("sin plano UV")?;
        for row in 0..self.height {
            let src = y_plane.row(row, self.width);
            self.y[row * self.width..(row + 1) * self.width].copy_from_slice(&src[..self.width]);
        }
        let chroma_w = self.width / 2;
        let chroma_h = self.height / 2;
        for row in 0..chroma_h {
            let src = uv_plane.row(row, self.width);
            for x in 0..chroma_w {
                self.u[row * chroma_w + x] = src[x * 2];
                self.v[row * chroma_w + x] = src[x * 2 + 1];
            }
        }
        drop(lock);
        if force_keyframe {
            self.encoder.force_intra_frame();
        }
        let slices = YUVSlices::new((&self.y, &self.u, &self.v), (self.width, self.height), (self.width, chroma_w, chroma_w));
        let stream = self.encoder.encode(&slices).map_err(|e| e.to_string())?;
        if matches!(stream.frame_type(), FrameType::Invalid) {
            return Err("OpenH264 devolvió un frame inválido".into());
        }
        if matches!(stream.frame_type(), FrameType::Skip) {
            return Ok(EncodedFrame { avcc: Vec::new(), keyframe: false, config: None });
        }
        let mut nals = Vec::new();
        let mut sps = None;
        let mut pps = None;
        let mut keyframe = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        for layer_index in 0..stream.num_layers() {
            let Some(layer) = stream.layer(layer_index) else { continue };
            // OpenH264 separa SPS/PPS en una capa que no marca `is_video`; hay
            // que leerla también o el MP4/FLV queda sin AVCDecoderConfigurationRecord.
            for index in 0..layer.nal_count() {
                let Some(raw) = layer.nal_unit(index) else { continue };
                let Some(nal) = strip_start_code(raw) else { continue };
                if nal.len() < 2 {
                    continue;
                }
                match nal[0] & 0x1F {
                    7 => sps = Some(nal.to_vec()),
                    8 => pps = Some(nal.to_vec()),
                    5 => {
                        keyframe = true;
                        nals.push(nal.to_vec());
                    }
                    _ => nals.push(nal.to_vec()),
                }
            }
        }
        let mut avcc = Vec::with_capacity(nals.iter().map(Vec::len).sum::<usize>() + nals.len() * 4);
        for nal in nals {
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(&nal);
        }
        let config = match (sps, pps, self.config_sent) {
            (Some(sps), Some(pps), false) => {
                self.config_sent = true;
                Some(avc_config(&sps, &pps))
            }
            _ => None,
        };
        Ok(EncodedFrame { avcc, keyframe, config })
    }
}

fn strip_start_code(nal: &[u8]) -> Option<&[u8]> {
    if nal.starts_with(&[0, 0, 0, 1]) {
        Some(&nal[4..])
    } else if nal.starts_with(&[0, 0, 1]) {
        Some(&nal[3..])
    } else {
        Some(nal)
    }
}

pub(crate) fn avc_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sps.len() + pps.len() + 11);
    out.push(1);
    out.extend_from_slice(&sps[1..4.min(sps.len())]);
    while out.len() < 4 {
        out.push(0);
    }
    out.push(0xFF); // lengthSizeMinusOne = 3 (prefijos de 4 bytes)
    out.push(0xE1);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}
