# gpu-video vendored

Fuente: crate `gpu-video` 0.5.0 (MIT), de Software Mansion/smelter.

Cambio local: `src/backends/vulkan/vulkan_device/caps.rs` evita
`vkGetPhysicalDeviceVideoEncodeQualityLevelPropertiesKHR` porque el driver NVIDIA 580
segfaulta dentro de esa consulta. El workaround sólo se aplica cuando el vendor PCI es NVIDIA;
usa valores neutros y los fallbacks del propio codificador. Retirarlo cuando el driver/upstream
lo corrija.
