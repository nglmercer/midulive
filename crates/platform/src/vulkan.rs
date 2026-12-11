//! Inicialización Vulkan offscreen y detección de capacidades.
//!
//! Este módulo no compone todavía: es la base segura sobre la que se montarán
//! importación DMA-BUF, imágenes NV12 y pipelines de composición/codificación.
//! Todo el acceso a `ash`/Vulkan queda confinado aquí y en otros módulos de
//! `crates/platform`; el crate principal sólo verá operaciones seguras.

use ash::{vk, Entry, Instance};
use std::ffi::{CStr, CString};

/// Tipo resumido de dispositivo físico, sin exponer enums de Vulkan al engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VulkanDeviceType {
    Discrete,
    Integrated,
    VirtualGpu,
    Cpu,
    Other,
}

/// Capacidades relevantes para el camino Linux DMA-BUF/Vulkan Video.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VulkanCaps {
    pub external_memory_fd: bool,
    pub dma_buf_import: bool,
    pub drm_format_modifier: bool,
    pub video_encode_queue: bool,
    pub video_encode_h264: bool,
    pub video_encode_hevc: bool,
    pub nv12_sampled_linear: bool,
    pub nv12_sampled_optimal: bool,
    pub nv12_color_attachment_optimal: bool,
    pub nv12_storage_optimal: bool,
}

/// Información segura del dispositivo elegido.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanInfo {
    pub device_name: String,
    pub device_type: VulkanDeviceType,
    pub api_version: (u32, u32, u32),
    pub queue_family_index: u32,
    pub caps: VulkanCaps,
}

/// Contexto Vulkan sin surface: composición y codificación offscreen.
pub struct VulkanContext {
    entry: Entry,
    instance: Instance,
    device: ash::Device,
    #[cfg(test)]
    queue: vk::Queue,
    #[cfg(test)]
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    info: VulkanInfo,
}

impl VulkanContext {
    /// Crea instancia y dispositivo lógico eligiendo el physical device más
    /// útil disponible. No exige las extensiones DMA-BUF/Vídeo: `caps()` dice
    /// si el camino zero-copy/hardware podrá activarse en esta máquina.
    pub fn new() -> Result<Self, String> {
        // SAFETY: carga la librería Vulkan del sistema usando las rutas de
        // plataforma conocidas por ash/libloading. No ejecuta código Vulkan.
        let entry = unsafe { Entry::load() }
            .map_err(|error| format!("no se pudo cargar libvulkan: {error}"))?;
        let app_name = CString::new("Midulive").map_err(|_| "nombre interno inválido")?;
        let engine_name =
            CString::new("midulive-platform").map_err(|_| "nombre interno inválido")?;
        let app = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .application_version(0)
            .engine_name(&engine_name)
            .engine_version(0)
            .api_version(vk::API_VERSION_1_1);
        let create = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: `create` apunta a cadenas vivas durante la llamada y no usa
        // capas/extensiones de instancia. El resultado se destruye en Drop.
        let instance = unsafe { entry.create_instance(&create, None) }
            .map_err(|error| format!("no se pudo crear la instancia Vulkan: {error}"))?;
        let selected = match choose_physical_device(&instance) {
            Ok(selected) => selected,
            Err(error) => {
                // SAFETY: la instancia no ha compartido handles todavía.
                unsafe { instance.destroy_instance(None) };
                return Err(error);
            }
        };
        let priorities = [1.0f32];
        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(selected.queue_family_index)
            .queue_priorities(&priorities)];
        let device_info = vk::DeviceCreateInfo::default().queue_create_infos(&queue_info);
        // SAFETY: physical device y queue family proceden de la enumeración;
        // no activamos extensiones ni features todavía. El dispositivo se
        // destruye antes que la instancia en Drop.
        let device = match unsafe { instance.create_device(selected.physical_device, &device_info, None) } {
            Ok(device) => device,
            Err(error) => {
                // SAFETY: ningún dispositivo lógico llegó a crearse.
                unsafe { instance.destroy_instance(None) };
                return Err(format!("no se pudo crear el dispositivo Vulkan: {error}"));
            }
        };
        // SAFETY: el dispositivo y la familia existen; queue 0 fue creada arriba.
        #[cfg(test)]
        let queue = unsafe { device.get_device_queue(selected.queue_family_index, 0) };
        // SAFETY: consulta de memoria de un physical device válido.
        #[cfg(test)]
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(selected.physical_device) };
        Ok(Self {
            entry,
            instance,
            device,
            #[cfg(test)]
            queue,
            #[cfg(test)]
            memory_properties,
            info: selected.info,
        })
    }

    pub fn info(&self) -> &VulkanInfo {
        &self.info
    }

    pub fn caps(&self) -> &VulkanCaps {
        &self.info.caps
    }

    /// Índice de tipo de memoria para asignaciones internas de este crate.
    #[cfg(test)]
    fn memory_type_index(
        &self,
        type_bits: u32,
        required: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        (0..self.memory_properties.memory_type_count).find(|&index| {
            type_bits & (1 << index) != 0
                && self.memory_properties.memory_types[index as usize]
                    .property_flags
                    .contains(required)
        })
    }
}

/// Buffer GPU interno con memoria visible desde CPU. Sirve para staging y para
/// validar que la cola gráfica ejecuta comandos antes de construir pipelines.
#[cfg(test)]
struct VulkanBuffer {
    device: ash::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
}

#[cfg(test)]
impl VulkanBuffer {
    pub(crate) fn new(
        context: &VulkanContext,
        size: u64,
        usage: vk::BufferUsageFlags,
        memory_flags: vk::MemoryPropertyFlags,
    ) -> Result<Self, String> {
        let device = context.device.clone();
        let create = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: device válido; el buffer se destruye en Drop o durante la
        // limpieza de error de esta función.
        let buffer = unsafe { device.create_buffer(&create, None) }
            .map_err(|error| format!("no se pudo crear un buffer Vulkan: {error}"))?;
        // SAFETY: consulta de requisitos de un buffer válido.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        let Some(memory_type_index) =
            context.memory_type_index(requirements.memory_type_bits, memory_flags)
        else {
            // SAFETY: buffer creado arriba y aún sin memoria enlazada.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err("no hay memoria Vulkan visible compatible".to_string());
        };
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type_index);
        // SAFETY: índice obtenido de memory_type_bits del buffer.
        let memory = match unsafe { device.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: buffer creado arriba y sin memoria enlazada.
                unsafe { device.destroy_buffer(buffer, None) };
                return Err(format!("no se pudo reservar memoria Vulkan: {error}"));
            }
        };
        // SAFETY: buffer/memoria recién creados, tamaño compatible y ningún
        // otro binding previo.
        if let Err(error) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
            // SAFETY: ambos recursos existen y no se usan fuera de aquí.
            unsafe {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
            }
            return Err(format!("no se pudo enlazar memoria Vulkan: {error}"));
        }
        Ok(Self {
            device,
            buffer,
            memory,
            size,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.size as usize
    }

    pub(crate) fn write(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > self.len() {
            return Err("escritura mayor que el buffer Vulkan".to_string());
        }
        // SAFETY: memoria host-visible/coherente reservada para este buffer;
        // se copian como máximo `data.len()` bytes dentro de `size` y se
        // desmapea antes de volver.
        unsafe {
            let ptr = self
                .device
                .map_memory(self.memory, 0, self.size, vk::MemoryMapFlags::empty())
                .map_err(|error| format!("no se pudo mapear memoria Vulkan: {error}"))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
            self.device.unmap_memory(self.memory);
        }
        Ok(())
    }

    pub(crate) fn read(&self, len: usize) -> Result<Vec<u8>, String> {
        if len > self.len() {
            return Err("lectura mayor que el buffer Vulkan".to_string());
        }
        let mut out = vec![0u8; len];
        // SAFETY: memoria host-visible/coherente reservada para este buffer;
        // se leen exactamente `len <= size` bytes y se desmapea antes de volver.
        unsafe {
            let ptr = self
                .device
                .map_memory(self.memory, 0, self.size, vk::MemoryMapFlags::empty())
                .map_err(|error| format!("no se pudo mapear memoria Vulkan: {error}"))?;
            std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), len);
            self.device.unmap_memory(self.memory);
        }
        Ok(out)
    }

    pub(crate) fn raw(&self) -> vk::Buffer {
        self.buffer
    }
}

#[cfg(test)]
impl Drop for VulkanBuffer {
    fn drop(&mut self) {
        // SAFETY: ambos recursos pertenecen a este objeto; `VulkanContext` vive
        // más porque el compositor/contexto propietario se suelta después.
        unsafe {
            self.device.destroy_buffer(self.buffer, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// Ejecuta comandos una vez y espera a la cola. Es lento pero suficiente para
/// staging/inicialización; el compositor usará comandos reutilizados y fences.
#[cfg(test)]
fn run_commands(
    context: &VulkanContext,
    record: impl FnOnce(&ash::Device, vk::CommandBuffer),
) -> Result<(), String> {
    let device = &context.device;
    let pool_info = vk::CommandPoolCreateInfo::default()
        .flags(
            vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER
                | vk::CommandPoolCreateFlags::TRANSIENT,
        )
        .queue_family_index(context.info.queue_family_index);
    // SAFETY: device y queue family válidos durante el contexto.
    let pool = unsafe { device.create_command_pool(&pool_info, None) }
        .map_err(|error| format!("no se pudo crear un command pool Vulkan: {error}"))?;
    let result = (|| {
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: pool válido; se libera antes de destruirlo.
        let command = unsafe { device.allocate_command_buffers(&allocate) }
            .map_err(|error| format!("no se pudo reservar un command buffer Vulkan: {error}"))?[0];
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: command buffer recién asignado y sin grabación previa.
        unsafe { device.begin_command_buffer(command, &begin) }
            .map_err(|error| format!("no se pudo iniciar comandos Vulkan: {error}"))?;
        record(device, command);
        // SAFETY: la grabación estaba iniciada y el closure ya no añade comandos.
        unsafe { device.end_command_buffer(command) }
            .map_err(|error| format!("no se pudieron cerrar comandos Vulkan: {error}"))?;
        let commands = [command];
        let submit = [vk::SubmitInfo::default().command_buffers(&commands)];
        // SAFETY: command buffer grabado; queue pertenece a la misma familia.
        // Se espera a que termine antes de liberar memoria/recursos.
        unsafe {
            device
                .queue_submit(context.queue, &submit, vk::Fence::null())
                .map_err(|error| format!("no se pudieron enviar comandos Vulkan: {error}"))?;
            device
                .queue_wait_idle(context.queue)
                .map_err(|error| format!("falló la cola Vulkan: {error}"))?;
            device.free_command_buffers(pool, &commands);
        }
        Ok(())
    })();
    // SAFETY: los command buffers ya se liberaron en el camino correcto; si
    // hubo error antes, destruir el pool libera los recursos asignados de él.
    unsafe { device.destroy_command_pool(pool, None) };
    result
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        // SAFETY: los recursos creados a partir del dispositivo deben haberse
        // destruido antes de soltar el contexto. Esta base aún no crea otros.
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
        let _ = &self.entry;
    }
}

struct SelectedDevice {
    physical_device: vk::PhysicalDevice,
    queue_family_index: u32,
    info: VulkanInfo,
}

fn choose_physical_device(instance: &Instance) -> Result<SelectedDevice, String> {
    // SAFETY: llamada de enumeración sobre una instancia válida.
    let physical_devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|error| format!("no se pudieron enumerar dispositivos Vulkan: {error}"))?;
    let mut best: Option<(i32, SelectedDevice)> = None;
    for physical_device in physical_devices {
        // SAFETY: physical device obtenido de esta instancia.
        let properties = unsafe { instance.get_physical_device_properties(physical_device) };
        // SAFETY: physical device válido durante la enumeración.
        let queues =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        let Some((queue_family_index, graphics)) = queues
            .iter()
            .enumerate()
            .find(|(_, queue)| queue.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .map(|(index, queue)| {
                (
                    index as u32,
                    queue.queue_flags.contains(vk::QueueFlags::COMPUTE),
                )
            })
        else {
            continue;
        };
        let extensions = device_extensions(instance, physical_device);
        let nv12_linear = format_features(
            instance,
            physical_device,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
            vk::ImageTiling::LINEAR,
        );
        let nv12_optimal = format_features(
            instance,
            physical_device,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
            vk::ImageTiling::OPTIMAL,
        );
        let caps = VulkanCaps {
            external_memory_fd: has_extension(&extensions, "VK_KHR_external_memory_fd"),
            dma_buf_import: has_extension(&extensions, "VK_EXT_external_memory_dma_buf"),
            drm_format_modifier: has_extension(&extensions, "VK_EXT_image_drm_format_modifier"),
            video_encode_queue: has_extension(&extensions, "VK_KHR_video_encode_queue"),
            video_encode_h264: has_extension(&extensions, "VK_KHR_video_encode_h264"),
            video_encode_hevc: has_extension(&extensions, "VK_KHR_video_encode_h265"),
            nv12_sampled_linear: nv12_linear.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE),
            nv12_sampled_optimal: nv12_optimal.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE),
            nv12_color_attachment_optimal: nv12_optimal
                .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT),
            nv12_storage_optimal: nv12_optimal.contains(vk::FormatFeatureFlags::STORAGE_IMAGE),
        };
        let device_type = match properties.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => VulkanDeviceType::Discrete,
            vk::PhysicalDeviceType::INTEGRATED_GPU => VulkanDeviceType::Integrated,
            vk::PhysicalDeviceType::VIRTUAL_GPU => VulkanDeviceType::VirtualGpu,
            vk::PhysicalDeviceType::CPU => VulkanDeviceType::Cpu,
            _ => VulkanDeviceType::Other,
        };
        let base_score = match device_type {
            VulkanDeviceType::Discrete => 400,
            VulkanDeviceType::Integrated => 300,
            VulkanDeviceType::VirtualGpu => 200,
            VulkanDeviceType::Other => 100,
            VulkanDeviceType::Cpu => 50,
        };
        let score = base_score
            + i32::from(graphics)
            + 8 * i32::from(caps.external_memory_fd && caps.dma_buf_import)
            + 4 * i32::from(caps.drm_format_modifier)
            + 4 * i32::from(caps.nv12_sampled_optimal)
            + 2 * i32::from(caps.video_encode_queue);
        let device_name = device_name(&properties);
        let info = VulkanInfo {
            device_name,
            device_type,
            api_version: (
                vk::api_version_major(properties.api_version),
                vk::api_version_minor(properties.api_version),
                vk::api_version_patch(properties.api_version),
            ),
            queue_family_index,
            caps,
        };
        let candidate = SelectedDevice {
            physical_device,
            queue_family_index,
            info,
        };
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, selected)| selected)
        .ok_or_else(|| "no hay dispositivos Vulkan con cola gráfica".to_string())
}

fn device_extensions(instance: &Instance, physical_device: vk::PhysicalDevice) -> Vec<String> {
    // SAFETY: physical device válido; la memoria devuelta pertenece al driver
    // sólo durante la llamada y se copia a cadenas propias.
    unsafe { instance.enumerate_device_extension_properties(physical_device) }
        .unwrap_or_default()
        .iter()
        .map(|extension| {
            // SAFETY: extension_name es un array C NUL-terminated proporcionado
            // por el driver mientras viva `extension`.
            unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

fn format_features(
    instance: &Instance,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
    tiling: vk::ImageTiling,
) -> vk::FormatFeatureFlags {
    // SAFETY: consulta de capacidades de un physical device válido.
    let properties =
        unsafe { instance.get_physical_device_format_properties(physical_device, format) };
    match tiling {
        vk::ImageTiling::LINEAR => properties.linear_tiling_features,
        vk::ImageTiling::OPTIMAL => properties.optimal_tiling_features,
        _ => vk::FormatFeatureFlags::empty(),
    }
}

fn has_extension(extensions: &[String], wanted: &str) -> bool {
    extensions.iter().any(|extension| extension == wanted)
}

fn device_name(properties: &vk::PhysicalDeviceProperties) -> String {
    // SAFETY: device_name es un array C NUL-terminated mientras viva la copia
    // de propiedades devuelta por Vulkan.
    unsafe { CStr::from_ptr(properties.device_name.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_can_initialize_when_a_vulkan_icd_is_available() {
        let Ok(context) = VulkanContext::new() else {
            // Los runners sin ICD Vulkan no deben fallar; la funcionalidad se
            // valida en máquinas con Mesa/Lavapipe o driver hardware.
            eprintln!("Vulkan ICD no disponible; se omite la comprobación de inicialización");
            return;
        };
        let info = context.info();
        assert!(!info.device_name.is_empty());
        assert!(info.queue_family_index < 64);
        eprintln!(
            "Vulkan: {:?} {} api={:?} caps={:?}",
            info.device_type, info.device_name, info.api_version, info.caps
        );
    }

    #[test]
    fn gpu_copy_roundtrip_when_a_vulkan_icd_is_available() {
        let Ok(context) = VulkanContext::new() else {
            eprintln!("Vulkan ICD no disponible; se omite la comprobación de copia");
            return;
        };
        let flags = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        let source = VulkanBuffer::new(&context, 256, usage, flags).unwrap();
        let destination = VulkanBuffer::new(&context, 256, usage, flags).unwrap();
        let input: Vec<u8> = (0..256).map(|i| (i * 37 % 251) as u8).collect();
        source.write(&input).unwrap();
        run_commands(&context, |device, command| {
            let region = [vk::BufferCopy::default().size(256)];
            // SAFETY: ambos buffers viven durante la sumisión sincrónica,
            // tienen usage TRANSFER_SRC/DST y la copia cubre 256 bytes válidos.
            unsafe { device.cmd_copy_buffer(command, source.raw(), destination.raw(), &region) };
        })
        .unwrap();
        assert_eq!(destination.read(input.len()).unwrap(), input);
    }
}
