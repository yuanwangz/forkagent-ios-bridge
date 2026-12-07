use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, RgbImage};

#[derive(Debug, Clone)]
pub struct EncodedShot {
    pub base64: String,
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
    pub raw_width: u32,
    pub raw_height: u32,
}

/// Decodes an 8-bit or 16-bit iOS screenshot PNG, optionally downscales it so
/// `max(width, height) <= max_px`, and encodes as JPEG or PNG.
pub fn encode_screenshot(
    png_bytes: &[u8],
    max_px: u32,
    format: &str,
    quality: u8,
) -> Result<EncodedShot, String> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    // CoreDevice screencaptureservice often emits 16-bit Display P3 PNGs; strip
    // to 8-bit during streaming decode for speed and compatibility.
    decoder.set_transformations(png::Transformations::STRIP_16 | png::Transformations::EXPAND);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("png header decode: {e}"))?;
    let buf_len = reader
        .output_buffer_size()
        .ok_or_else(|| "png output buffer size overflow".to_string())?;
    let mut buf = vec![0u8; buf_len];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png frame decode: {e}"))?;
    let pixels = &buf[..info.buffer_size()];
    let raw_w = info.width;
    let raw_h = info.height;

    let mut rgb = to_rgb8(pixels, raw_w, raw_h, info.color_type)?;

    let (out_w, out_h) = if max_px > 0 && raw_w.max(raw_h) > max_px {
        let scale = max_px as f64 / raw_w.max(raw_h) as f64;
        let nw = ((raw_w as f64 * scale).round() as u32).max(1);
        let nh = ((raw_h as f64 * scale).round() as u32).max(1);
        rgb = image::imageops::resize(&rgb, nw, nh, FilterType::Triangle);
        (nw, nh)
    } else {
        (raw_w, raw_h)
    };

    let want_png = format.eq_ignore_ascii_case("png");
    let mut out = Vec::new();
    let fmt: &'static str = if want_png {
        PngEncoder::new(&mut out)
            .write_image(rgb.as_raw(), out_w, out_h, ColorType::Rgb8.into())
            .map_err(|e| format!("png encode: {e}"))?;
        "png"
    } else {
        let q = quality.clamp(30, 95);
        JpegEncoder::new_with_quality(&mut out, q)
            .encode(rgb.as_raw(), out_w, out_h, ColorType::Rgb8.into())
            .map_err(|e| format!("jpeg encode: {e}"))?;
        "jpeg"
    };

    Ok(EncodedShot {
        base64: B64.encode(&out),
        format: fmt,
        width: out_w,
        height: out_h,
        raw_width: raw_w,
        raw_height: raw_h,
    })
}

fn to_rgb8(
    pixels: &[u8],
    width: u32,
    height: u32,
    color_type: png::ColorType,
) -> Result<RgbImage, String> {
    let n = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "image dimension overflow".to_string())?;
    let mut rgb = Vec::with_capacity(n * 3);
    match color_type {
        png::ColorType::Rgb => {
            if pixels.len() < n * 3 {
                return Err("truncated RGB PNG frame".into());
            }
            rgb.extend_from_slice(&pixels[..n * 3]);
        }
        png::ColorType::Rgba => {
            if pixels.len() < n * 4 {
                return Err("truncated RGBA PNG frame".into());
            }
            for px in pixels[..n * 4].chunks_exact(4) {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
            }
        }
        png::ColorType::Grayscale => {
            if pixels.len() < n {
                return Err("truncated Grayscale PNG frame".into());
            }
            for &g in &pixels[..n] {
                rgb.extend_from_slice(&[g, g, g]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            if pixels.len() < n * 2 {
                return Err("truncated GrayscaleAlpha PNG frame".into());
            }
            for px in pixels[..n * 2].chunks_exact(2) {
                rgb.extend_from_slice(&[px[0], px[0], px[0]]);
            }
        }
        other => return Err(format!("unsupported PNG color type: {other:?}")),
    }
    RgbImage::from_raw(width, height, rgb)
        .ok_or_else(|| "failed to build RgbImage from decoded bytes".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png(width: u32, height: u32, sixteen_bit: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(if sixteen_bit {
            png::BitDepth::Sixteen
        } else {
            png::BitDepth::Eight
        });
        let mut writer = enc.write_header().unwrap();
        if sixteen_bit {
            let mut data = Vec::with_capacity((width * height * 8) as usize);
            for _ in 0..(width * height) {
                data.extend_from_slice(&[0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xff, 0xff]);
            }
            writer.write_image_data(&data).unwrap();
        } else {
            let data = vec![0x80u8; (width * height * 4) as usize];
            writer.write_image_data(&data).unwrap();
        }
        drop(writer);
        out
    }

    #[test]
    fn decodes_16bit_png_and_resizes_to_jpeg() {
        let raw = make_png(1200, 2400, true);
        let shot = encode_screenshot(&raw, 960, "jpeg", 82).expect("16-bit png");
        assert_eq!(shot.format, "jpeg");
        assert_eq!(shot.raw_width, 1200);
        assert_eq!(shot.raw_height, 2400);
        assert_eq!(shot.width, 480);
        assert_eq!(shot.height, 960);
        let decoded = B64.decode(&shot.base64).unwrap();
        assert_eq!(&decoded[..2], &[0xff, 0xd8]); // JPEG SOI
    }

    #[test]
    fn decodes_8bit_png_passthrough_size() {
        let raw = make_png(320, 640, false);
        let shot = encode_screenshot(&raw, 960, "png", 82).expect("8-bit png");
        assert_eq!(shot.format, "png");
        assert_eq!(shot.width, 320);
        assert_eq!(shot.height, 640);
    }
}
