//! Immagini del profilo: preparazione (ritaglio, compressione) e cache sul thread dell'interfaccia.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::HashMap;

/// Lato delle immagini tenute in memoria per l'interfaccia (bastano per avatar fino a 72 px su schermi HiDPI).
const THUMB: u32 = 144;
/// Il server accetta al massimo 128 KB.
const MAX_UPLOAD: usize = 128 * 1024;

thread_local! {
    static CACHE: RefCell<HashMap<i64, Image>> = RefCell::new(HashMap::new());
}

/// Immagine in cache per un utente (solo sul thread dell'interfaccia).
pub fn get(id: i64) -> Option<Image> {
    CACHE.with(|c| c.borrow().get(&id).cloned())
}

pub fn put(id: i64, buf: SharedPixelBuffer<Rgba8Pixel>) {
    CACHE.with(|c| c.borrow_mut().insert(id, Image::from_rgba8(buf)));
}

pub fn remove(id: i64) {
    CACHE.with(|c| c.borrow_mut().remove(&id));
}

fn square(img: image::DynamicImage) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    let side = w.min(h);
    img.crop_imm((w - side) / 2, (h - side) / 2, side, side)
}

/// Dai byte scaricati a una miniatura pronta per l'interfaccia.
pub fn decode_thumb(bytes: &[u8]) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = image::load_from_memory(bytes).ok()?;
    let small = square(img).thumbnail_exact(THUMB, THUMB).into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(small.as_raw(), THUMB, THUMB))
}

/// Da un file scelto dall'utente a un JPEG quadrato 256×256 sotto i 128 KB (come il client web).
pub fn prepare_upload(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let img = image::open(path).map_err(|_| "il file non è un'immagine che so leggere".to_string())?;
    let rgb = square(img).resize_exact(256, 256, image::imageops::FilterType::Triangle).into_rgb8();
    for quality in [90u8, 80, 70, 55, 40] {
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
        enc.encode_image(&rgb).map_err(|e| e.to_string())?;
        if out.len() <= MAX_UPLOAD {
            return Ok(out);
        }
    }
    Err("immagine troppo pesante anche dopo la compressione".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_is_square_jpeg_under_limit() {
        // foto grande e rumorosa (comprime male): deve comunque stare sotto i 128 KB
        let dir = std::env::temp_dir().join("hstle-avatar-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.png");
        let img = image::RgbImage::from_fn(1600, 900, |x, y| {
            let v = (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) as u8;
            image::Rgb([v, v.wrapping_add(80), x as u8])
        });
        img.save(&path).unwrap();
        let jpeg = prepare_upload(&path).unwrap();
        assert!(jpeg.len() <= MAX_UPLOAD, "{} byte", jpeg.len());
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        let back = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((back.width(), back.height()), (256, 256));
        // e la miniatura per l'interfaccia
        let thumb = decode_thumb(&jpeg).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (THUMB, THUMB));
    }

    /// Con un server di prova: HSTLE_TEST_SERVER=http://127.0.0.1:3000 HSTLE_TEST_TOKEN=...
    #[test]
    fn upload_to_test_server() {
        let (Ok(server), Ok(token)) = (std::env::var("HSTLE_TEST_SERVER"), std::env::var("HSTLE_TEST_TOKEN")) else {
            return;
        };
        let dir = std::env::temp_dir().join("hstle-avatar-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("small.png");
        image::RgbImage::from_pixel(300, 200, image::Rgb([200, 80, 90])).save(&path).unwrap();
        let jpeg = prepare_upload(&path).unwrap();
        crate::api::set_avatar(&server, &token, jpeg).unwrap();
        let back = crate::api::get_avatar(&server, &token, 1, 1).unwrap();
        assert!(decode_thumb(&back).is_some());
    }
}
