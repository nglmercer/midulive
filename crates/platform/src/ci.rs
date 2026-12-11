//! CoreImage: imágenes de archivo, texto, rasterizado y PNG.

use crate::cf::nsdict;
use crate::cv::{PixelBuffer, PixelBufferMut};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_core_foundation::{CGAffineTransform, CGRect};
use objc2_core_graphics::CGColorSpace;
use objc2_core_image::{
    CIColor, CIContext, CIFilter, CIImage, CIVector, kCIContextCacheIntermediates, kCIFormatRGBA8,
};
use objc2_foundation::{NSAttributedString, NSDictionary, NSNumber, NSObjectNSKeyValueCoding, NSString, NSURL, ns_string};
use objc2_metal::MTLDevice;
use std::sync::Mutex;

/// Operaciones seguras de `CIImage`.
pub trait ImageExt {
    /// Caja de la imagen.
    fn bounds(&self) -> CGRect;
    /// La imagen desplazada.
    fn translated(&self, tx: f64, ty: f64) -> Retained<CIImage>;
    /// La imagen compuesta sobre `dest`.
    fn over(&self, dest: &CIImage) -> Retained<CIImage>;
    /// La imagen recortada a `rect`.
    fn cropped(&self, rect: CGRect) -> Retained<CIImage>;
}

impl ImageExt for CIImage {
    fn bounds(&self) -> CGRect {
        // SAFETY: imagen válida; sólo lee.
        unsafe { self.extent() }
    }

    fn translated(&self, tx: f64, ty: f64) -> Retained<CIImage> {
        let transform = CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx, ty };
        // SAFETY: imagen válida; crea una imagen nueva.
        unsafe { self.imageByApplyingTransform(transform) }
    }

    fn over(&self, dest: &CIImage) -> Retained<CIImage> {
        // SAFETY: imágenes válidas; crea una imagen nueva.
        unsafe { self.imageByCompositingOverImage(dest) }
    }

    fn cropped(&self, rect: CGRect) -> Retained<CIImage> {
        // SAFETY: imagen válida; crea una imagen nueva.
        unsafe { self.imageByCroppingToRect(rect) }
    }
}

/// Imagen de un archivo (PNG, JPEG, HEIC…).
pub fn load(path: &str) -> Option<Retained<CIImage>> {
    if path.is_empty() {
        return None;
    }
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path), false);
        // SAFETY: URL no nula de archivo.
        unsafe { CIImage::imageWithContentsOfURL(&url) }
    })
}

/// Texto con atributos como imagen (`CIAttributedTextImageGenerator`, escala 1).
pub fn text_image(text: &NSAttributedString) -> Option<Retained<CIImage>> {
    autoreleasepool(|_| {
        // SAFETY: filtro integrado; los valores tienen los tipos que documenta
        // (NSAttributedString y NSNumber).
        unsafe {
            let filter = CIFilter::filterWithName(ns_string!("CIAttributedTextImageGenerator"))?;
            filter.setValue_forKey(Some(text), ns_string!("inputText"));
            filter.setValue_forKey(Some(&NSNumber::new_f64(1.0)), ns_string!("inputScaleFactor"));
            filter.outputImage()
        }
    })
}

/// Rectángulo redondeado de color sRGB (`CIRoundedRectangleGenerator`).
pub fn rounded_rect(rect: CGRect, radius: f64, [r, g, b, a]: [f64; 4]) -> Option<Retained<CIImage>> {
    autoreleasepool(|_| {
        // SAFETY: filtro integrado; los valores tienen los tipos que documenta
        // (CIVector, NSNumber y CIColor).
        unsafe {
            let fill = CIColor::colorWithRed_green_blue_alpha(r, g, b, a);
            let filter = CIFilter::filterWithName(ns_string!("CIRoundedRectangleGenerator"))?;
            filter.setValue_forKey(Some(&CIVector::vectorWithCGRect(rect)), ns_string!("inputExtent"));
            filter.setValue_forKey(Some(&NSNumber::new_f64(radius)), ns_string!("inputRadius"));
            filter.setValue_forKey(Some(&fill), ns_string!("inputColor"));
            filter.outputImage()
        }
    })
}

struct SharedContext(u64, Retained<CIContext>);

// SAFETY: Apple documenta `CIContext` como inmutable y thread-safe entre hilos.
unsafe impl Send for SharedContext {}

/// Un único `CIContext` por dispositivo Metal compartido entre todos los hilos
/// de carga de imágenes (crearlo cuesta ~20 ms y ~25 MB por instancia).
static CONTEXT: Mutex<Option<SharedContext>> = Mutex::new(None);

/// Dibuja `bounds` de `image` en `target` sobre `device`. Se desactiva la caché
/// de intermedios y se drena el pool antes de `clearCaches` para no retener VRAM.
pub fn render(
    device: &ProtocolObject<dyn MTLDevice>,
    image: &CIImage,
    target: &mut PixelBufferMut,
    bounds: CGRect,
    color_space: &CGColorSpace,
) {
    let key = device.registryID();
    let ctx = {
        let mut guard = CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            Some(SharedContext(device_key, ctx)) if *device_key == key => ctx.clone(),
            _ => {
                let ctx = autoreleasepool(|_| {
                    // SAFETY: `kCIContextCacheIntermediates` es una clave NSString constante
                    // con valor booleano; el dispositivo Metal es válido.
                    unsafe {
                        let no_cache = NSNumber::new_bool(false);
                        let opts = nsdict(&[(kCIContextCacheIntermediates, &no_cache as &AnyObject)]);
                        CIContext::contextWithMTLDevice_options(device, Some(&opts))
                    }
                });
                *guard = Some(SharedContext(key, ctx.clone()));
                ctx
            }
        }
    };
    autoreleasepool(|_| {
        // SAFETY: contexto, imagen y buffer válidos; el buffer es único
        // (`PixelBufferMut`) y CoreImage termina de escribirlo antes de volver.
        unsafe {
            ctx.render_toCVPixelBuffer_bounds_colorSpace(image, target.raw(), bounds, Some(color_space));
        }
    });
    // SAFETY: contexto válido; tras drenar el pool interior se sueltan las cachés.
    autoreleasepool(|_| unsafe { ctx.clearCaches() });
}

/// Codifica un frame NV12 o BGRA como PNG en memoria.
pub fn png_bytes(frame: &PixelBuffer) -> Result<Vec<u8>, String> {
    autoreleasepool(|_| {
        let space = CGColorSpace::new_device_rgb().ok_or("sin espacio de color")?;
        // SAFETY: imagen, contexto y espacio de color válidos, con opciones vacías.
        let data = unsafe {
            let image = CIImage::imageWithCVPixelBuffer(&frame.0);
            CIContext::new().PNGRepresentationOfImage_format_colorSpace_options(
                &image, kCIFormatRGBA8, &space, &NSDictionary::new(),
            )
        };
        data.map(|data| data.to_vec()).ok_or_else(|| "CoreImage no pudo codificar el PNG".into())
    })
}

/// Guarda un frame (NV12 o BGRA) como PNG.
pub fn write_png(frame: &PixelBuffer, path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("ruta vacía".into());
    }
    autoreleasepool(|_| {
        let space = CGColorSpace::new_device_rgb().ok_or("sin espacio de color")?;
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path), false);
        // SAFETY: imagen, contexto, URL y espacio de color válidos; formato constante
        // del framework y opciones vacías.
        unsafe {
            let image = CIImage::imageWithCVPixelBuffer(&frame.0);
            let ctx = CIContext::new();
            ctx.writePNGRepresentationOfImage_toURL_format_colorSpace_options_error(
                &image,
                &url,
                kCIFormatRGBA8,
                &space,
                &NSDictionary::new(),
            )
            .map_err(|e| e.localizedDescription().to_string())
        }
    })
}
