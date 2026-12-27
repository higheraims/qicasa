pub mod library;
pub mod metadata;
pub mod places;
pub mod albums;
pub mod edits;
pub mod export;
pub mod faces;
pub mod immich;
pub mod serve;
pub mod videos;

/// Shared test fixture: a small solid-colour JPEG.
#[cfg(test)]
pub(crate) fn make_test_jpeg(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([120, 60, 30]));
    let dyn_img = image::DynamicImage::ImageRgb8(img);
    let mut buf = Vec::new();
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg)
        .unwrap();
    buf
}
