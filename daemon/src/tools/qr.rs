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
    Ok(buf)
}
