//! Dispositivo wgpu/Vulkan compartido por compositor y Vulkan Video.
//!
//! La codificación zero-copy exige que la textura producida por el compositor y
//! la sesión de vídeo pertenezcan al mismo dispositivo lógico. Este singleton
//! crea ese dispositivo una vez por proceso; los recursos de cada frame siguen
//! teniendo ciclo de vida normal.

use gpu_video::{VideoAdapterExt, VideoDeviceExt, parameters::VideoDeviceDescriptor};
use std::sync::{Arc, Mutex, OnceLock};

pub struct VulkanShared {
    // Los hijos se declaran antes que el dispositivo/instancia para que Rust los
    // destruya en ese orden. gpu-video tiene hilos de espera que deben terminar
    // antes de soltar el dispositivo NVIDIA.
    video_device: Mutex<Option<Result<gpu_video::VideoDevice, String>>>,
    video_requested: bool,
    pub queue: wgpu::Queue,
    pub device: wgpu::Device,
    _instance: wgpu::Instance,
    pub adapter_name: String,
    pub video_encode_h264: bool,
    pub video_encode_h265: bool,
}

impl VulkanShared {
    /// Crea la sesión Vulkan Video sólo cuando un codificador la necesita. Hacerlo
    /// en el arranque del compositor abriría un hilo de gpu-video aunque el proceso
    /// nunca codifique por Vulkan Video.
    pub fn video_device(&self) -> Result<gpu_video::VideoDevice, String> {
        if !self.video_requested {
            return Err("el adaptador Vulkan no anuncia codificación de vídeo".into());
        }
        let mut slot = self
            .video_device
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.is_none() {
            *slot = Some(self.device.video().map_err(|error| {
                format!("wgpu no quedó registrado como dispositivo Vulkan Video: {error}")
            }));
        }
        slot.as_ref()
            .expect("slot Vulkan Video recién inicializado")
            .clone()
    }

    pub fn video_capable(&self) -> bool {
        self.video_requested
    }
}

type SharedResult = Result<Arc<VulkanShared>, String>;

fn shared_slot() -> &'static Mutex<Option<SharedResult>> {
    static SHARED: OnceLock<Mutex<Option<SharedResult>>> = OnceLock::new();
    SHARED.get_or_init(|| Mutex::new(None))
}

pub fn shared() -> SharedResult {
    let mut slot = shared_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if slot.is_none() {
        *slot = Some(create());
    }
    slot.as_ref()
        .expect("shared slot recién inicializado")
        .clone()
}

/// Suelta la referencia global al terminar el engine. Si compositor/codificadores
/// ya se destruyeron, esto también destruye el dispositivo y une los hilos de
/// gpu-video antes de que el proceso empiece a descargar el driver NVIDIA.
pub fn shutdown() {
    if let Ok(mut slot) = shared_slot().lock() {
        slot.take();
    }
}

/// Indica si el dispositivo compartido puede importar DMA-BUF con modificador DRM.
pub fn dma_buf_supported() -> bool {
    shared()
        .map(|shared| {
            shared
                .device
                .features()
                .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
        })
        .unwrap_or(false)
}

fn create() -> Result<Arc<VulkanShared>, String> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(descriptor);
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    let video_adapter = adapters.into_iter().find(|adapter| {
        adapter.video_adapter_info().is_some_and(|info| {
            info.encode_capabilities.h264.is_some() || info.encode_capabilities.h265.is_some()
        })
    });
    let (adapter, video_encode_h264, video_encode_h265) = if let Some(adapter) = video_adapter {
        let video_info = adapter.video_adapter_info();
        (
            adapter,
            video_info
                .as_ref()
                .is_some_and(|info| info.encode_capabilities.h264.is_some()),
            video_info
                .as_ref()
                .is_some_and(|info| info.encode_capabilities.h265.is_some()),
        )
    } else {
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|error| format!("no hay adaptador Vulkan usable: {error}"))?;
        (adapter, false, false)
    };
    let info = adapter.get_info();
    if info.backend != wgpu::Backend::Vulkan {
        return Err(format!("wgpu eligió {:?}, no Vulkan", info.backend));
    }
    let required_limits = wgpu::Limits::downlevel_defaults()
        .using_resolution(adapter.limits())
        .using_alignment(adapter.limits());
    let video_requested = video_encode_h264 || video_encode_h265;
    let mut required_features = wgpu::Features::empty();
    if adapter
        .features()
        .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
    {
        required_features |= wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
    }
    let device_result = if video_requested {
        adapter
            .request_device_with_video_support(&VideoDeviceDescriptor {
                wgpu_features: required_features,
                wgpu_experimental_features: wgpu::ExperimentalFeatures::disabled(),
                wgpu_limits: required_limits.clone(),
            })
            .map_err(|error| format!("no se pudo crear el dispositivo Vulkan Video/wgpu: {error}"))
    } else {
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("midulive-vulkan-shared"),
            required_features,
            required_limits: required_limits.clone(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        }))
        .map_err(|error| format!("no se pudo crear el dispositivo wgpu/Vulkan: {error}"))
    };
    let (device, queue) = device_result?;
    Ok(Arc::new(VulkanShared {
        video_device: Mutex::new(None),
        video_requested,
        queue,
        device,
        _instance: instance,
        adapter_name: info.name,
        video_encode_h264,
        video_encode_h265,
    }))
}
