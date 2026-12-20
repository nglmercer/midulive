//! Codificación VA-API para dispositivos DRM. Usa NV12 y mantiene los PTS del motor.

use crate::annexb::{convert_h264_annexb, convert_hevc_annexb};
use crate::cv::{PIXEL_FORMAT_NV12_FULL_RANGE, PIXEL_FORMAT_NV12_VIDEO_RANGE, PixelBuffer};
use crate::h264::EncodedFrame;
use std::path::{Path, PathBuf};

#[repr(i32)]
#[derive(Clone, Copy)]
pub enum Profile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Params {
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    gop: u32,
    hevc: i32,
    profile: Profile,
    abr: i32,
}

pub struct VaapiEncoder {
    native: native::Encoder,
    device: PathBuf,
    params: Params,
    last_config: Option<Vec<u8>>,
    pending: Vec<(EncodedFrame, u64)>,
}

impl VaapiEncoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        keyframe_sec: u32,
        hevc: bool,
        profile: Profile,
        abr: bool,
    ) -> Result<Self, String> {
        if !(2..=16384).contains(&width)
            || !(2..=16384).contains(&height)
            || width % 2 != 0
            || height % 2 != 0
        {
            return Err(format!(
                "resolución NV12 no admitida por VA-API: {width}x{height}"
            ));
        }
        let fps = fps.clamp(1, 240);
        let params = Params {
            width,
            height,
            fps,
            kbps: kbps.clamp(100, 500_000),
            gop: fps * keyframe_sec.clamp(1, 10),
            hevc: i32::from(hevc),
            profile,
            abr: i32::from(abr),
        };
        let mut devices = match std::env::var_os("MIDULIVE_VAAPI_DEVICE") {
            Some(path) => vec![PathBuf::from(path)],
            None => std::fs::read_dir("/dev/dri")
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
                .map(|entry| entry.path())
                .collect(),
        };
        devices.sort_unstable();
        let mut failures = Vec::new();
        for device in devices {
            match native::Encoder::new(&device, &params) {
                Ok(native) => {
                    return Ok(Self {
                        native,
                        device,
                        params,
                        last_config: None,
                        pending: Vec::new(),
                    });
                }
                Err(error) => failures.push(format!("{}: {error}", device.display())),
            }
        }
        if failures.is_empty() {
            return Err("no hay un render node DRM para VA-API".into());
        }
        Err(failures.join(", "))
    }

    pub fn device(&self) -> &Path {
        &self.device
    }

    pub fn encode_nv12(
        &mut self,
        frame: &PixelBuffer,
        keyframe: bool,
        pts: u64,
    ) -> Result<Vec<(EncodedFrame, u64)>, String> {
        let width = self.params.width as usize;
        let height = self.params.height as usize;
        if frame.width() != width
            || frame.height() != height
            || !matches!(
                frame.pixel_format(),
                PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE
            )
        {
            return Err("VA-API requiere un frame NV12 del tamaño configurado".into());
        }
        let lock = frame.lock_read().ok_or("frame bloqueado")?;
        let y = lock.plane(0).ok_or("sin plano Y")?;
        let uv = lock.plane(1).ok_or("sin plano UV")?;
        if y.stride < width
            || uv.stride < width
            || y.data.len() < (height - 1) * y.stride + width
            || uv.data.len() < (height / 2 - 1) * uv.stride + width
        {
            return Err("planos NV12 demasiado cortos para VA-API".into());
        }
        self.native
            .send(y.data, y.stride, uv.data, uv.stride, pts as i64, keyframe)?;
        self.receive_pending()
    }

    pub fn flush(&mut self) -> Result<Vec<(EncodedFrame, u64)>, String> {
        self.native.flush()?;
        self.receive_pending()
    }

    /// Prepara el nuevo encoder antes de cerrar el anterior. Si el driver
    /// rechaza el bitrate, la emisión sigue con la sesión actual.
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), String> {
        let kbps = kbps.clamp(100, 500_000);
        if self.params.kbps == kbps {
            return Ok(());
        }
        let params = Params {
            kbps,
            ..self.params
        };
        let replacement = native::Encoder::new(&self.device, &params)?;
        let packets = self
            .native
            .flush()
            .and_then(|_| self.receive())
            .unwrap_or_else(|error| {
                log::warn!("VA-API: no se pudo drenar el encoder anterior: {error}");
                Vec::new()
            });
        self.native = replacement;
        self.params = params;
        self.last_config = None;
        self.pending.extend(packets);
        Ok(())
    }

    fn receive_pending(&mut self) -> Result<Vec<(EncodedFrame, u64)>, String> {
        let mut packets = self.receive()?;
        if self.pending.is_empty() {
            return Ok(packets);
        }
        self.pending.append(&mut packets);
        Ok(std::mem::take(&mut self.pending))
    }

    fn receive(&mut self) -> Result<Vec<(EncodedFrame, u64)>, String> {
        let mut outputs = Vec::new();
        while let Some((bytes, pts, keyframe)) = self.native.receive()? {
            let pts = u64::try_from(pts).map_err(|_| "paquete VA-API sin PTS")?;
            let frame = packet_frame(
                bytes,
                keyframe,
                self.params.hevc != 0,
                &mut self.last_config,
            )?;
            outputs.push((frame, pts));
        }
        Ok(outputs)
    }
}

// El driver puede pasar de compute a x264 en el mismo contexto. Reenvía
// los parámetros del códec si cambian, incluso sin recrear la sesión.
fn packet_frame(
    bytes: &[u8],
    keyframe: bool,
    hevc: bool,
    last_config: &mut Option<Vec<u8>>,
) -> Result<EncodedFrame, String> {
    let mut config_sent = false;
    let mut frame = if hevc {
        convert_hevc_annexb(bytes, keyframe, &mut config_sent)?
    } else {
        convert_h264_annexb(bytes, keyframe, &mut config_sent)?
    };
    if let Some(config) = frame.config.as_ref() {
        if last_config.as_ref() == Some(config) {
            frame.config = None;
        } else {
            *last_config = Some(config.clone());
        }
    }
    Ok(frame)
}

#[cfg(test)]
#[test]
fn emits_changed_parameter_sets_without_repeating_the_same_configuration() {
    let mut config = None;
    let a = [
        0, 0, 1, 0x67, 100, 0, 31, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1,
    ];
    let mut b = a;
    b[6] = 32;
    let first = packet_frame(&a, true, false, &mut config)
        .unwrap()
        .config
        .unwrap();
    assert!(
        packet_frame(&a, true, false, &mut config)
            .unwrap()
            .config
            .is_none()
    );
    let second = packet_frame(&b, true, false, &mut config)
        .unwrap()
        .config
        .unwrap();
    assert_ne!(first, second);
}

#[cfg(midulive_vaapi)]
#[path = "vaapi_native.rs"]
mod native;

#[cfg(not(midulive_vaapi))]
mod native {
    use super::{Params, Path};

    pub enum Encoder {}

    impl Encoder {
        pub fn new(_: &Path, _: &Params) -> Result<Self, String> {
            Err("Midulive se compiló sin libavcodec/libavutil para VA-API".into())
        }

        pub fn send(
            &mut self,
            _: &[u8],
            _: usize,
            _: &[u8],
            _: usize,
            _: i64,
            _: bool,
        ) -> Result<(), String> {
            match *self {}
        }

        pub fn flush(&mut self) -> Result<(), String> {
            match *self {}
        }

        pub fn receive(&mut self) -> Result<Option<(&[u8], i64, bool)>, String> {
            match *self {}
        }
    }
}

#[cfg(all(test, midulive_vaapi))]
#[test]
#[ignore = "requiere un driver VA-API con H.264 y HEVC"]
fn vaapi_encodes_both_codecs_and_preserves_pts_across_bitrate_changes() {
    use crate::cv::{BufferPool, ColorMatrix};

    let frame = BufferPool::new(640, 480, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt709)
        .unwrap()
        .next()
        .unwrap();
    for hevc in [false, true] {
        let mut encoder =
            VaapiEncoder::new(640, 480, 30, 1500, 2, hevc, Profile::High, false).unwrap();
        let mut packets = encoder.encode_nv12(&frame, true, 1000).unwrap();
        packets.extend(encoder.encode_nv12(&frame, false, 1033).unwrap());
        encoder.set_bitrate(1000).unwrap();
        packets.extend(encoder.encode_nv12(&frame, false, 1066).unwrap());
        packets.extend(encoder.flush().unwrap());

        assert_eq!(
            packets.iter().map(|(_, pts)| *pts).collect::<Vec<_>>(),
            [1000, 1033, 1066]
        );
        for i in [0, 2] {
            assert!(packets[i].0.keyframe);
            assert!(!packets[i].0.avcc.is_empty());
            assert!(packets[i].0.config.is_some());
        }
    }
}

#[cfg(all(test, midulive_vaapi))]
#[test]
#[ignore = "requiere VA-API con HEVC y ffprobe"]
fn vaapi_hevc_preserves_visible_dimensions() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // Al rotar el lienzo, el relleno pasa del borde inferior al derecho.
    // El caso alineado evita aplicar un recorte fijo de ocho píxeles.
    for (width, height) in [(1920, 1080), (1080, 1920), (1920, 1088), (1280, 720)] {
        let mut encoder =
            VaapiEncoder::new(width, height, 30, 4000, 2, true, Profile::High, false).unwrap();
        let stride = width as usize;
        let pixels = stride * height as usize;
        encoder
            .native
            .send(&vec![16; pixels], stride, &vec![128; pixels / 2], stride, 123, true)
            .unwrap();
        let (packet, pts, keyframe) = match encoder.native.receive().unwrap() {
            Some(packet) => packet,
            None => {
                encoder.native.flush().unwrap();
                encoder.native.receive().unwrap().expect("sin paquete HEVC")
            }
        };
        assert!(keyframe);
        assert_eq!(pts, 123);

        let mut probe = Command::new("ffprobe")
            .args([
                "-v", "error", "-f", "hevc", "-show_entries", "stream=width,height",
                "-of", "csv=p=0", "pipe:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        probe.stdin.take().unwrap().write_all(packet).unwrap();
        let output = probe.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("{width},{height}")
        );
    }
}
