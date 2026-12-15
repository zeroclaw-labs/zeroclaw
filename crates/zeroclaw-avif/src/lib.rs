//! AVIF decode for `read_image`.
//!
//! This crate exists so the dav1d decoder is a separate package. `zeroclaw-tools`
//! depends on it only for non-Windows targets, which keeps Windows
//! `--all-features` builds from requiring pkg-config dav1d.

/// Decode AVIF bytes and return a PNG the vision path can send.
pub fn transcode_avif_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Avif);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|error| error.to_string())?;
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(png)
}
