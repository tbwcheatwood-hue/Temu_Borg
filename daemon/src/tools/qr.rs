use image::Luma;
use qrcode::QrCode;
use qrcode::EcLevel;

pub fn generate_png(text: &str, size: u32, ec: EcLevel) -> Result<Vec<u8>, String> {
    let code = QrCode::with_error_correction_level(text, ec).map_err(|e| e.to_string())?;
    let img = code.render::<Luma<u8>>().build();
    let scaled = image::imageops::resize(&img, size, size, image::imageops::FilterType::Nearest);
    let mut buf = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut buf);
    scaled.write_to(&mut cursor, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    verify_png(&buf)?;
    Ok(buf)
}

/// A PNG that the image crate can decode. This checks the bytes the tool wrote.
/// It does not ask the model whether the image exists.
pub fn verify_png(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("artifact is not a PNG".into());
    }
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    if image.width() < 21 || image.height() < 21 {
        return Err("png is too small to be a QR code".into());
    }
    Ok((image.width(), image.height()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_png_decodes_as_an_image() {
        let png = generate_png("hello-from-swarm", 64, EcLevel::M).unwrap();
        let (width, height) = verify_png(&png).unwrap();
        assert_eq!((width, height), (64, 64));
        assert!(verify_png(b"not a png").is_err());
    }
}
