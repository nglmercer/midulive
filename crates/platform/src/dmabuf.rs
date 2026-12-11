//! Importación condicional de DMA-BUF como texturas wgpu/Vulkan.
//!
//! Toda la transición a HAL/`unsafe` queda contenida aquí. El importador sólo se
//! activa cuando el adaptador anuncia `VULKAN_EXTERNAL_MEMORY_DMA_BUF`; si no,
//! las capturas continúan por su camino CPU habitual.

use std::os::fd::OwnedFd;

/// Formato packed de un plano DMA-BUF que podemos muestrear directamente.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaBufPackedFormat {
    Bgra,
    Rgba,
}

impl DmaBufPackedFormat {
    fn wgpu(self) -> wgpu::TextureFormat {
        match self {
            Self::Bgra => wgpu::TextureFormat::Bgra8Unorm,
            Self::Rgba => wgpu::TextureFormat::Rgba8Unorm,
        }
    }
}

/// Importa un DMA-BUF de un solo plano como textura muestreable.
///
/// `fd` es una copia propiedad del caller; Vulkan la consume al importarla.
/// `modifier`, `stride` y `offset` deben ser exactamente los negociados por el
/// productor.
pub fn import_packed_texture(
    device: &wgpu::Device,
    fd: OwnedFd,
    width: u32,
    height: u32,
    format: DmaBufPackedFormat,
    modifier: u64,
    stride: u64,
    offset: u64,
) -> Result<wgpu::Texture, String> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(format!("tamaño DMA-BUF no admitido {width}x{height}"));
    }
    if !device
        .features()
        .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
    {
        return Err("el dispositivo wgpu no tiene VULKAN_EXTERNAL_MEMORY_DMA_BUF".into());
    }
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu_hal::TextureDescriptor {
        label: Some("midulive-dmabuf-input"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: format.wgpu(),
        usage: wgpu::TextureUses::RESOURCE | wgpu::TextureUses::COPY_SRC,
        memory_flags: wgpu_hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    };
    // SAFETY: el fd se duplicó y representa el plano descrito por modifier,
    // stride y offset. Vulkan toma posesión de esa copia al importarla. El
    // dispositivo HAL procede del mismo `wgpu::Device` usado para envolver la
    // textura, y el estado inicial RESOURCE corresponde a una textura ya
    // escrita por el productor que sólo se muestreará/copiará.
    let hal_texture = unsafe {
        let guard = device
            .as_hal::<wgpu_hal::vulkan::Api>()
            .ok_or("el dispositivo wgpu compartido no es Vulkan")?;
        guard.texture_from_dmabuf_fd(fd, &hal_desc, modifier, stride, offset)
    }
    .map_err(|error| format!("Vulkan no pudo importar el DMA-BUF: {error:?}"))?;

    let desc = wgpu::TextureDescriptor {
        label: Some("midulive-dmabuf-input"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: format.wgpu(),
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    };
    // SAFETY: `hal_texture` se creó en este mismo dispositivo con el descriptor
    // equivalente anterior y ya contiene la imagen del productor. El estado
    // RESOURCE es la transición inicial correcta para muestrearla en wgpu.
    Ok(unsafe {
        device.create_texture_from_hal::<wgpu_hal::vulkan::Api>(
            hal_texture,
            &desc,
            wgpu::TextureUses::RESOURCE,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_format_maps_to_wgpu_byte_order() {
        assert_eq!(
            DmaBufPackedFormat::Bgra.wgpu(),
            wgpu::TextureFormat::Bgra8Unorm
        );
        assert_eq!(
            DmaBufPackedFormat::Rgba.wgpu(),
            wgpu::TextureFormat::Rgba8Unorm
        );
    }
}
