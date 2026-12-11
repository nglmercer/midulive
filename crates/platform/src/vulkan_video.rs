//! Codificación H.264/HEVC mediante Vulkan Video usando texturas wgpu.
//!
//! Esta es la ruta multi-vendor de Linux. En esta primera integración acepta
//! frames NV12 de CPU y los sube a la textura de entrada del codificador; el
//! backing GPU de `PixelBuffer` usa la misma textura sin pasar por CPU.

use crate::annexb::{convert_h264_annexb, convert_hevc_annexb};
use crate::cv::{PIXEL_FORMAT_NV12_FULL_RANGE, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use crate::h264::EncodedFrame;
use gpu_video::{
    EncodeTexture, InputFrame, VideoTexturePlane, WgpuRgbaToNv12Converter, WgpuTexturesEncoderH264,
    WgpuTexturesEncoderH265,
    parameters::{
        ColorRange, ColorSpace, EncoderParametersH264, EncoderParametersH265, EncoderUsage,
        RateControl, VideoParameters, WgpuConverterParameters,
    },
};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::mpsc::{Receiver, Sender, channel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VulkanVideoCodec {
    H264,
    Hevc,
}

enum InnerEncoder {
    H264(WgpuTexturesEncoderH264),
    Hevc(WgpuTexturesEncoderH265),
}

impl InnerEncoder {
    fn input_texture(&mut self) -> Result<EncodeTexture, String> {
        match self {
            Self::H264(encoder) => encoder.input_texture().map_err(|error| error.to_string()),
            Self::Hevc(encoder) => encoder.input_texture().map_err(|error| error.to_string()),
        }
    }

    fn encode(
        &mut self,
        texture: EncodeTexture,
        pts: u64,
        force_keyframe: bool,
    ) -> Result<(), String> {
        let frame = InputFrame {
            data: texture,
            pts: Some(pts),
        };
        match self {
            Self::H264(encoder) => encoder
                .encode(frame, force_keyframe)
                .map_err(|error| error.to_string()),
            Self::Hevc(encoder) => encoder
                .encode(frame, force_keyframe)
                .map_err(|error| error.to_string()),
        }
    }

    fn flush(&mut self) -> Result<(), String> {
        match self {
            Self::H264(encoder) => encoder.flush().map_err(|error| error.to_string()),
            Self::Hevc(encoder) => encoder.flush().map_err(|error| error.to_string()),
        }
    }
}

/// Paquete codificado asociado al PTS de entrada que lo produjo. Vulkan Video
/// trabaja en paralelo; el núcleo no debe atribuir un chunk retrasado al frame
/// que casualmente estaba codificando cuando llegó.
pub struct VulkanEncodedFrame {
    pub pts_ms: u64,
    pub frame: EncodedFrame,
}

pub struct VulkanVideoEncoder {
    encoder: InnerEncoder,
    rgba_converter: WgpuRgbaToNv12Converter,
    shared: std::sync::Arc<crate::vulkan_shared::VulkanShared>,
    codec: VulkanVideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    keyframe_sec: u32,
    abr: bool,
    real_time: bool,
    frame_index: u64,
    next_output_index: u64,
    input_pts: BTreeMap<u64, u64>,
    pending: BTreeMap<u64, EncodedFrame>,
    config_sent: bool,
    zero_copy_logged: bool,
    chunks_tx: Sender<gpu_video::EncodedOutputChunk<Vec<u8>>>,
    chunks_rx: Receiver<gpu_video::EncodedOutputChunk<Vec<u8>>>,
}

impl VulkanVideoEncoder {
    pub fn new(
        codec: VulkanVideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_sec: u32,
        abr: bool,
        real_time: bool,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!(
                "resolución Vulkan Video no admitida: {width}x{height}"
            ));
        }
        let shared = crate::vulkan_shared::shared()?;
        let supported = match codec {
            VulkanVideoCodec::H264 => shared.video_encode_h264,
            VulkanVideoCodec::Hevc => shared.video_encode_h265,
        };
        if !supported {
            return Err(format!(
                "Vulkan Video no admite {codec:?} en {}",
                shared.adapter_name
            ));
        }
        let (chunks_tx, chunks_rx) = channel();
        let encoder = create_encoder(
            &shared,
            codec,
            width,
            height,
            fps,
            bitrate_kbps,
            keyframe_sec,
            abr,
            real_time,
            chunks_tx.clone(),
        )?;
        let rgba_converter = WgpuRgbaToNv12Converter::new(
            &shared.device,
            WgpuConverterParameters {
                color_space: ColorSpace::BT709,
                color_range: ColorRange::Limited,
            },
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            encoder,
            rgba_converter,
            shared,
            codec,
            width,
            height,
            fps,
            bitrate_kbps,
            keyframe_sec,
            abr,
            real_time,
            frame_index: 0,
            next_output_index: 0,
            input_pts: BTreeMap::new(),
            pending: BTreeMap::new(),
            config_sent: false,
            zero_copy_logged: false,
            chunks_tx,
            chunks_rx,
        })
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        if self.flush().is_err() {
            return false;
        }
        let Ok(encoder) = create_encoder(
            &self.shared,
            self.codec,
            self.width,
            self.height,
            self.fps,
            kbps,
            self.keyframe_sec,
            self.abr,
            self.real_time,
            self.chunks_tx.clone(),
        ) else {
            return false;
        };
        self.encoder = encoder;
        self.bitrate_kbps = kbps;
        self.frame_index = 0;
        self.next_output_index = 0;
        self.input_pts.clear();
        self.pending.clear();
        self.config_sent = false;
        true
    }

    /// Codifica un frame NV12 almacenado en CPU. La ruta GPU usa
    /// `encode_gpu_texture` directamente y no ejecuta esta subida.
    pub fn encode_nv12(
        &mut self,
        frame: &PixelBuffer,
        force_keyframe: bool,
        pts_ms: u64,
    ) -> Result<Vec<VulkanEncodedFrame>, String> {
        if frame.width() != self.width as usize
            || frame.height() != self.height as usize
            || !frame.is_planar()
        {
            return Err("el frame no es NV12 del tamaño configurado".into());
        }
        if !matches!(
            frame.pixel_format(),
            PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE
        ) {
            return Err("formato de frame no admitido".into());
        }
        if let Some(gpu_texture) = frame.gpu_texture() {
            return self.encode_gpu_rgba(gpu_texture, force_keyframe, pts_ms);
        }
        let texture = self.encoder.input_texture()?;
        {
            let lock = frame.lock_read().ok_or("frame bloqueado")?;
            let y = lock.plane(0).ok_or("sin plano Y")?;
            let uv = lock.plane(1).ok_or("sin plano UV")?;
            write_plane(
                &self.shared.queue,
                texture.texture().y_plane(),
                y.data,
                y.stride,
                self.width as usize,
                self.height as usize,
            )?;
            write_plane(
                &self.shared.queue,
                texture.texture().uv_plane(),
                uv.data,
                uv.stride,
                self.width.div_ceil(2) as usize * 2,
                self.height.div_ceil(2) as usize,
            )?;
        }
        self.encode_texture(texture, force_keyframe, pts_ms)
    }

    /// Convierte una textura RGBA/BGRA del dispositivo compartido a la entrada
    /// NV12 del codificador y la codifica sin pasar por memoria CPU.
    pub fn encode_gpu_rgba(
        &mut self,
        texture: &wgpu::Texture,
        force_keyframe: bool,
        pts_ms: u64,
    ) -> Result<Vec<VulkanEncodedFrame>, String> {
        if texture.width() != self.width || texture.height() != self.height {
            return Err("la textura GPU no tiene el tamaño configurado".into());
        }
        if !self.zero_copy_logged {
            self.zero_copy_logged = true;
            log::info!("Vulkan Video: compositor→codificador sin copias CPU activo");
        }
        if !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        {
            return Err("la textura GPU no puede muestrearse".into());
        }
        let input = self.encoder.input_texture()?;
        let input_bind_group = self.rgba_converter.create_input_bind_group(texture);
        let mut commands =
            self.shared
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("midulive-rgba-to-nv12-encoder-input"),
                });
        self.rgba_converter
            .convert(&mut commands, &input_bind_group, input.texture());
        self.shared.queue.submit(std::iter::once(commands.finish()));
        let result = self.encode_texture(input, force_keyframe, pts_ms);
        // wgpu retiene los recursos referenciados por la submission hasta que la
        // conversión termina en GPU, aunque el bind group se suelte al volver.
        drop(input_bind_group);
        result
    }

    /// Codifica una textura NV12 obtenida de este mismo codificador. El caller
    /// debe haber escrito/renderizado en ella antes de llamar; no hay copia CPU.
    pub fn encode_texture(
        &mut self,
        texture: EncodeTexture,
        force_keyframe: bool,
        pts_ms: u64,
    ) -> Result<Vec<VulkanEncodedFrame>, String> {
        let index = self.frame_index;
        self.frame_index += 1;
        self.input_pts.insert(index, pts_ms);
        if let Err(error) = self.encoder.encode(texture, index, force_keyframe) {
            self.input_pts.remove(&index);
            return Err(error);
        }
        self.drain_outputs()
    }

    /// Devuelve los chunks terminados en orden de presentación. El hardware puede
    /// solapar varias codificaciones; por eso el PTS de salida nunca es el frame
    /// actual por coincidencia temporal, sino el índice con el que entró.
    fn drain_outputs(&mut self) -> Result<Vec<VulkanEncodedFrame>, String> {
        while let Ok(chunk) = self.chunks_rx.try_recv() {
            let index = chunk
                .pts
                .ok_or_else(|| "Vulkan Video devolvió un chunk sin PTS".to_string())?;
            let converted = match self.codec {
                VulkanVideoCodec::H264 => {
                    convert_h264_annexb(&chunk.data, chunk.is_keyframe, &mut self.config_sent)?
                }
                VulkanVideoCodec::Hevc => {
                    convert_hevc_annexb(&chunk.data, chunk.is_keyframe, &mut self.config_sent)?
                }
            };
            self.pending.insert(index, converted);
        }
        let mut output = Vec::new();
        while let Some(frame) = self.pending.remove(&self.next_output_index) {
            let pts_ms = self
                .input_pts
                .remove(&self.next_output_index)
                .ok_or_else(|| "Vulkan Video devolvió un PTS desconocido".to_string())?;
            output.push(VulkanEncodedFrame { pts_ms, frame });
            self.next_output_index += 1;
        }
        Ok(output)
    }

    /// Espera a las codificaciones en vuelo y devuelve sus paquetes ordenados.
    pub fn flush(&mut self) -> Result<Vec<VulkanEncodedFrame>, String> {
        self.encoder.flush()?;
        self.drain_outputs()
    }

    pub fn input_texture(&mut self) -> Result<EncodeTexture, String> {
        self.encoder.input_texture()
    }
}

impl Drop for VulkanVideoEncoder {
    fn drop(&mut self) {
        let _ = self.encoder.flush();
    }
}

fn create_encoder(
    shared: &crate::vulkan_shared::VulkanShared,
    codec: VulkanVideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    keyframe_sec: u32,
    abr: bool,
    real_time: bool,
    chunks_tx: Sender<gpu_video::EncodedOutputChunk<Vec<u8>>>,
) -> Result<InnerEncoder, String> {
    let video = shared.video_device()?;
    let input = VideoParameters {
        width: NonZeroU32::new(width).ok_or("width cero")?,
        height: NonZeroU32::new(height).ok_or("height cero")?,
        target_framerate: fps.max(1).into(),
    };
    let bits = u64::from(bitrate_kbps.clamp(100, 500_000)).saturating_mul(1000);
    let rate_control = if abr {
        RateControl::VariableBitrate {
            average_bitrate: bits,
            max_bitrate: bits.saturating_mul(2),
            virtual_buffer_size: std::time::Duration::from_secs(2),
        }
    } else {
        RateControl::ConstantBitrate {
            bitrate: bits,
            virtual_buffer_size: std::time::Duration::from_secs(1),
        }
    };
    fn common<P>(
        mut output: gpu_video::parameters::EncoderOutputParameters<P>,
        fps: u32,
        keyframe_sec: u32,
        real_time: bool,
    ) -> gpu_video::parameters::EncoderOutputParameters<P> {
        output.idr_period = NonZeroU32::new(fps.saturating_mul(keyframe_sec.clamp(1, 10)).max(1));
        output.usage_flags = Some(if real_time {
            EncoderUsage::Streaming
        } else {
            EncoderUsage::Recording
        });
        output.inline_stream_params = Some(true);
        output.color_space = Some(ColorSpace::BT709);
        output.color_range = Some(ColorRange::Limited);
        output
    }
    match codec {
        VulkanVideoCodec::H264 => {
            let output = if real_time {
                video.encoder_output_parameters_h264_low_latency(rate_control)
            } else {
                video.encoder_output_parameters_h264_high_quality(rate_control)
            }
            .map_err(|error| error.to_string())?;
            video
                .create_wgpu_textures_encoder_h264(
                    &shared.queue,
                    EncoderParametersH264 {
                        input_parameters: input,
                        output_parameters: common(output, fps, keyframe_sec, real_time),
                        max_in_flight_submissions: Some(3),
                    },
                    move |chunk| {
                        let _ = chunks_tx.send(chunk);
                    },
                )
                .map(InnerEncoder::H264)
                .map_err(|error| error.to_string())
        }
        VulkanVideoCodec::Hevc => {
            let output = if real_time {
                video.encoder_output_parameters_h265_low_latency(rate_control)
            } else {
                video.encoder_output_parameters_h265_high_quality(rate_control)
            }
            .map_err(|error| error.to_string())?;
            video
                .create_wgpu_textures_encoder_h265(
                    &shared.queue,
                    EncoderParametersH265 {
                        input_parameters: input,
                        output_parameters: common(output, fps, keyframe_sec, real_time),
                        max_in_flight_submissions: Some(3),
                    },
                    move |chunk| {
                        let _ = chunks_tx.send(chunk);
                    },
                )
                .map(InnerEncoder::Hevc)
                .map_err(|error| error.to_string())
        }
    }
}

fn write_plane(
    queue: &wgpu::Queue,
    plane: VideoTexturePlane<'_>,
    data: &[u8],
    stride: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), String> {
    if stride < row_bytes
        || data.len()
            < stride
                .saturating_mul(rows.saturating_sub(1))
                .saturating_add(row_bytes)
    {
        return Err("plano NV12 demasiado corto para Vulkan Video".into());
    }
    let upload_stride = row_bytes.div_ceil(256) * 256;
    let padded;
    let upload_data = if stride == upload_stride && data.len() >= stride * rows {
        data
    } else {
        let mut repacked = vec![0u8; upload_stride * rows];
        for y in 0..rows {
            let src = y * stride;
            repacked[y * upload_stride..y * upload_stride + row_bytes]
                .copy_from_slice(&data[src..src + row_bytes]);
        }
        padded = repacked;
        &padded
    };
    queue.write_texture(
        plane.as_image_copy(),
        upload_data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(upload_stride as u32),
            rows_per_image: Some(rows as u32),
        },
        plane.size(),
    );
    Ok(())
}
