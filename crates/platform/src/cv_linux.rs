//! Buffers de vídeo en memoria compartida de Rust para el backend Linux inicial.
//!
//! La API reproduce el contrato seguro de `CVPixelBuffer` que usa el engine:
//! los buffers publicados son inmutables desde CPU y sólo un `PixelBufferMut`
//! recién creado puede escribirse antes de publicarse. El backend Vulkan/DMA-BUF
//! podrá reutilizar esta API añadiendo un backing externo sin exponer `unsafe`
//! al crate principal.

use std::sync::Arc;

/// FourCC compatible con `kCVPixelFormatType_32BGRA`.
pub const PIXEL_FORMAT_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// FourCC compatible con `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` ('420v').
pub const PIXEL_FORMAT_NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");
/// FourCC compatible con `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` ('420f').
pub const PIXEL_FORMAT_NV12_FULL_RANGE: u32 = u32::from_be_bytes(*b"420f");
/// FourCC compatible con `kCVPixelFormatType_OneComponent8` ('L008').
pub const PIXEL_FORMAT_R8: u32 = u32::from_be_bytes(*b"L008");

#[derive(Debug)]
struct PlaneStorage {
    data: Vec<u8>,
    stride: usize,
    width: usize,
    height: usize,
}

#[derive(Debug)]
struct Storage {
    width: usize,
    height: usize,
    pixel_format: u32,
    matrix: ColorMatrix,
    p3: bool,
    planes: Vec<PlaneStorage>,
    /// Salida intermedia RGBA/BGRA residente en GPU. Cuando existe, el camino
    /// Vulkan Video puede consumirla sin readback; `planes` puede estar vacío.
    gpu_texture: Option<wgpu::Texture>,
}

fn upload_aligned_stride(row_bytes: usize) -> Option<usize> {
    // wgpu exige bytes_per_row múltiplo de 256 en write_texture. Reservar los
    // frames con ese paso evita reempaquetarlos en cada subida Vulkan.
    row_bytes.div_ceil(256).checked_mul(256)
}

impl Storage {
    fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        let (width, height) = (width as usize, height as usize);
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        let planes = match pixel_format {
            PIXEL_FORMAT_32BGRA => vec![PlaneStorage {
                data: vec![0; upload_aligned_stride(width.checked_mul(4)?)?.checked_mul(height)?],
                stride: upload_aligned_stride(width.checked_mul(4)?)?,
                width,
                height,
            }],
            PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE => {
                let chroma_w = width.div_ceil(2);
                let chroma_h = height.div_ceil(2);
                vec![
                    PlaneStorage {
                        data: vec![0; upload_aligned_stride(width)?.checked_mul(height)?],
                        stride: upload_aligned_stride(width)?,
                        width,
                        height,
                    },
                    PlaneStorage {
                        data: vec![
                            128;
                            upload_aligned_stride(chroma_w.checked_mul(2)?)?
                                .checked_mul(chroma_h)?
                        ],
                        stride: upload_aligned_stride(chroma_w.checked_mul(2)?)?,
                        width: chroma_w * 2,
                        height: chroma_h,
                    },
                ]
            }
            PIXEL_FORMAT_R8 => vec![PlaneStorage {
                data: vec![0; upload_aligned_stride(width)?.checked_mul(height)?],
                stride: upload_aligned_stride(width)?,
                width,
                height,
            }],
            _ => return None,
        };
        Some(Self {
            width,
            height,
            pixel_format,
            matrix,
            p3: false,
            planes,
            gpu_texture: None,
        })
    }
}

/// Buffer de vídeo compartido e inmutable una vez publicado.
#[derive(Clone, Debug)]
pub struct PixelBuffer(Arc<Storage>);

impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for PixelBuffer {}

impl PixelBuffer {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn pixel_format(&self) -> u32 {
        self.0.pixel_format
    }

    pub fn is_planar(&self) -> bool {
        matches!(
            self.0.pixel_format,
            PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE
        )
    }

    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    pub fn is_p3(&self) -> bool {
        self.0.p3
    }

    /// Crea un frame lógico NV12 cuyo color todavía está en una textura BGRA/RGBA
    /// del dispositivo Vulkan compartido. El codificador Vulkan Video realiza la
    /// conversión en GPU; consumidores CPU no deben usar este backing.
    pub fn from_gpu_texture(
        width: u32,
        height: u32,
        pixel_format: u32,
        matrix: ColorMatrix,
        texture: wgpu::Texture,
    ) -> Option<Self> {
        if texture.width() != width
            || texture.height() != height
            || !texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            || !matches!(
                pixel_format,
                PIXEL_FORMAT_NV12_VIDEO_RANGE | PIXEL_FORMAT_NV12_FULL_RANGE
            )
        {
            return None;
        }
        Some(Self(Arc::new(Storage {
            width: width as usize,
            height: height as usize,
            pixel_format,
            matrix,
            p3: false,
            planes: Vec::new(),
            gpu_texture: Some(texture),
        })))
    }

    /// Publica un plano BGRA ya materializado sin copiarlo. El stride puede
    /// llevar padding de alineación, pero debe cubrir todas las filas.
    pub fn from_bgra_plane(
        width: u32,
        height: u32,
        matrix: ColorMatrix,
        data: Vec<u8>,
        stride: usize,
    ) -> Option<Self> {
        let (width, height) = (width as usize, height as usize);
        let row_bytes = width.checked_mul(4)?;
        if width == 0
            || height == 0
            || stride < row_bytes
            || data.len()
                < stride
                    .checked_mul(height.checked_sub(1)?)?
                    .checked_add(row_bytes)?
        {
            return None;
        }
        Some(Self(Arc::new(Storage {
            width,
            height,
            pixel_format: PIXEL_FORMAT_32BGRA,
            matrix,
            p3: false,
            planes: vec![PlaneStorage {
                data,
                stride,
                width,
                height,
            }],
            gpu_texture: None,
        })))
    }

    /// Crea un frame BGRA/RGBA cuya imagen ya reside en una textura del
    /// dispositivo Vulkan compartido (por ejemplo un DMA-BUF importado). No hay
    /// planos CPU; el consumidor debe ser el compositor Vulkan.
    pub fn from_gpu_bgra_texture(
        width: u32,
        height: u32,
        matrix: ColorMatrix,
        texture: wgpu::Texture,
    ) -> Option<Self> {
        if texture.width() != width
            || texture.height() != height
            || !texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            || !matches!(
                texture.format(),
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
            )
        {
            return None;
        }
        Some(Self(Arc::new(Storage {
            width: width as usize,
            height: height as usize,
            pixel_format: PIXEL_FORMAT_32BGRA,
            matrix,
            p3: false,
            planes: Vec::new(),
            gpu_texture: Some(texture),
        })))
    }

    pub fn gpu_texture(&self) -> Option<&wgpu::Texture> {
        self.0.gpu_texture.as_ref()
    }

    /// Devuelve un guardián de lectura. En el backend CPU no hace falta bloquear
    /// páginas; conserva la misma forma de API que CoreVideo.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        Some(ReadLock { buf: self })
    }
}

/// Plano de un buffer bloqueado: `data` cubre `stride * height` bytes.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    /// Los primeros `len` bytes de la fila `y` (menos si no caben).
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start
            .saturating_add(len.min(self.stride))
            .min(self.data.len());
        &self.data[start..end]
    }
}

/// Plano de un buffer bloqueado para escribir.
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Memoria de un buffer disponible para lectura.
pub struct ReadLock<'a> {
    buf: &'a PixelBuffer,
}

impl<'a> ReadLock<'a> {
    /// El almacenamiento de un `PixelBuffer` publicado es inmutable, así que los
    /// planos pueden vivir tanto como la referencia al buffer y no sólo como el
    /// guardián temporal. Esto evita copias defensivas al pasarlos al compositor.
    pub fn plane(&self, index: usize) -> Option<Plane<'a>> {
        let plane = self.buf.0.planes.get(index)?;
        Some(Plane {
            data: &plane.data,
            stride: plane.stride,
            width: plane.width,
            height: plane.height,
        })
    }
}

/// Buffer recién creado del que no existe ninguna otra referencia publicada.
#[derive(Debug)]
pub struct PixelBufferMut(PixelBuffer);

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        self.0.width()
    }

    pub fn height(&self) -> usize {
        self.0.height()
    }

    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        Some(WriteLock { buf: self })
    }

    pub fn into_shared(self) -> PixelBuffer {
        self.0
    }
}

/// Memoria de un `PixelBufferMut` disponible para escritura.
pub struct WriteLock<'a> {
    buf: &'a mut PixelBufferMut,
}

impl WriteLock<'_> {
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let storage = Arc::get_mut(&mut self.buf.0.0)?;
        let plane = storage.planes.get_mut(index)?;
        Some(PlaneMut {
            data: &mut plane.data,
            stride: plane.stride,
            width: plane.width,
            height: plane.height,
        })
    }

    /// Devuelve los dos primeros planos simultáneamente. Está pensado para
    /// conversiones NV12 de una pasada; la división de `Vec` garantiza que los
    /// slices mutables no se solapan.
    pub fn two_planes_mut(&mut self) -> Option<(PlaneMut<'_>, PlaneMut<'_>)> {
        let storage = Arc::get_mut(&mut self.buf.0.0)?;
        let (first, rest) = storage.planes.split_at_mut(1);
        let first = first.first_mut()?;
        let second = rest.first_mut()?;
        Some((
            PlaneMut {
                data: &mut first.data,
                stride: first.stride,
                width: first.width,
                height: first.height,
            },
            PlaneMut {
                data: &mut second.data,
                stride: second.stride,
                width: second.width,
                height: second.height,
            },
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

/// Pool lógico de buffers. Esta primera implementación CPU asigna memoria nueva
/// en cada frame; el backend Vulkan los sustituirá por imágenes DMA-BUF reciclables.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    pixel_format: u32,
    matrix: ColorMatrix,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        Storage::new(width, height, pixel_format, matrix)?;
        Some(Self {
            width,
            height,
            pixel_format,
            matrix,
        })
    }

    pub fn release_unused(&self) {}

    pub fn next(&self) -> Option<PixelBuffer> {
        self.next_mut().map(PixelBufferMut::into_shared)
    }

    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        Some(PixelBufferMut(PixelBuffer(Arc::new(Storage::new(
            self.width,
            self.height,
            self.pixel_format,
            self.matrix,
        )?))))
    }
}
