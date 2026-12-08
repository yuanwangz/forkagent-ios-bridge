use std::io::Cursor;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, RgbImage};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct EncodedShot {
    pub base64: String,
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
    pub raw_width: u32,
    pub raw_height: u32,
    pub frame_hash: String,
}

/// Computes a noise-resistant perceptual hash over the bottom 94% of the screen
/// (cropping the top 6% status bar so ticking clock/battery changes never look
/// like UI progress). Downsampling to 16x16 with triangle averaging cancels
/// HEVC/JPEG quantization jitter while remaining sensitive to real UI changes.
pub fn perceptual_frame_hash(rgb: &RgbImage) -> String {
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return String::new();
    }
    let top = ((h as f64) * 0.06).round() as u32;
    let top = top.min(h.saturating_sub(1));
    let crop_h = (h - top).max(1);
    let cropped = image::imageops::crop_imm(rgb, 0, top, w, crop_h).to_image();
    let thumb = image::imageops::resize(&cropped, 16, 16, FilterType::Triangle);

    let mut hash: u64 = 0xcbf29ce484222325;
    for px in thumb.pixels() {
        let luma = ((77u32 * px[0] as u32 + 150u32 * px[1] as u32 + 29u32 * px[2] as u32) >> 8) as u8;
        let bucket = luma >> 4;
        hash ^= bucket as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("p16:{hash:016x}")
}

fn perceptual_hash_from_encoded(bytes: &[u8], is_png: bool) -> String {
    let fmt = if is_png {
        image::ImageFormat::Png
    } else {
        image::ImageFormat::Jpeg
    };
    image::load_from_memory_with_format(bytes, fmt)
        .map(|img| perceptual_frame_hash(&img.to_rgb8()))
        .unwrap_or_default()
}

/// Decodes one or more Annex-B HEVC frames (a standalone IDR keyframe or an IDR
/// plus contiguous P-frames) using one-shot `ffmpeg`, trims iOS 16-px encoder
/// padding to the logical screen aspect ratio, downscales to `max_px`, and
/// encodes the latest frame as JPEG or PNG.
pub async fn decode_hevc_to_shot(
    ffmpeg: &Path,
    frames: &[Arc<Vec<u8>>],
    logical_points: Option<(f64, f64)>,
    max_px: u32,
    format: &str,
    quality: u8,
) -> Result<EncodedShot, String> {
    if frames.is_empty() {
        return Err("no HEVC frames to decode".into());
    }
    let want_png = format.eq_ignore_ascii_case("png");
    let single_frame = frames.len() == 1;
    let vf = build_hevc_vf(logical_points, max_px);

    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostats".into(),
        "-flags".into(),
        "low_delay".into(),
        "-threads".into(),
        "1".into(),
        "-f".into(),
        "hevc".into(),
        "-i".into(),
        "pipe:0".into(),
    ];
    if !vf.is_empty() {
        args.push("-vf".into());
        args.push(vf);
    }
    if single_frame {
        args.push("-frames:v".into());
        args.push("1".into());
    }
    if want_png {
        args.extend([
            "-f".into(),
            "image2pipe".into(),
            "-vcodec".into(),
            "png".into(),
            "pipe:1".into(),
        ]);
    } else {
        let qv = jpeg_quality_to_qscale(quality);
        args.extend([
            "-f".into(),
            if single_frame {
                "image2pipe".into()
            } else {
                "mjpeg".into()
            },
            "-vcodec".into(),
            "mjpeg".into(),
            "-q:v".into(),
            qv.to_string(),
            "pipe:1".into(),
        ]);
    }

    let mut child = Command::new(ffmpeg)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("spawn ffmpeg ({}): {e}", ffmpeg.display()))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg stdin unavailable".to_string())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout unavailable".to_string())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffmpeg stderr unavailable".to_string())?;

    let frames_owned: Vec<Arc<Vec<u8>>> = frames.to_vec();
    let io_fut = async move {
        let write_task = tokio::spawn(async move {
            for f in &frames_owned {
                if stdin.write_all(f).await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
            drop(stdin);
        });
        let read_out = async {
            let mut out = Vec::with_capacity(128 * 1024);
            let _ = stdout.read_to_end(&mut out).await;
            out
        };
        let read_err = async {
            let mut err = Vec::new();
            let _ = stderr.read_to_end(&mut err).await;
            err
        };
        let (out, err) = tokio::join!(read_out, read_err);
        let _ = write_task.await;
        let status = child
            .wait()
            .await
            .map_err(|e| format!("wait ffmpeg: {e}"))?;
        Ok::<_, String>((status, out, err))
    };

    let (status, stdout_bytes, stderr_bytes) =
        tokio::time::timeout(Duration::from_secs(6), io_fut)
            .await
            .map_err(|_| "ffmpeg HEVC decode timed out after 6s".to_string())??;

    let err_msg = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    if !status.success() && stdout_bytes.is_empty() {
        return Err(if err_msg.is_empty() {
            format!("ffmpeg exited with {status}")
        } else {
            format!("ffmpeg failed ({status}): {err_msg}")
        });
    }

    let img_bytes = if want_png {
        extract_last_png(&stdout_bytes)
            .ok_or_else(|| format!("ffmpeg produced no valid PNG ({err_msg})"))?
    } else {
        extract_last_jpeg(&stdout_bytes)
            .ok_or_else(|| format!("ffmpeg produced no valid JPEG ({err_msg})"))?
    };

    let (out_w, out_h) = if want_png {
        png_dimensions(img_bytes).ok_or_else(|| "could not parse decoded PNG dimensions".to_string())?
    } else {
        jpeg_dimensions(img_bytes)
            .ok_or_else(|| "could not parse decoded JPEG dimensions".to_string())?
    };

    let frame_hash = perceptual_hash_from_encoded(img_bytes, want_png);

    Ok(EncodedShot {
        base64: B64.encode(img_bytes),
        format: if want_png { "png" } else { "jpeg" },
        width: out_w,
        height: out_h,
        raw_width: out_w,
        raw_height: out_h,
        frame_hash,
    })
}

pub fn jpeg_quality_to_qscale(quality: u8) -> u32 {
    let q = quality.clamp(30, 95) as f64;
    // Map 95 -> 2, 82 -> 5, 60 -> 10, 30 -> 15.
    (((100.0 - q) * 0.25).round() as u32).clamp(2, 15)
}

pub fn build_hevc_vf(logical_points: Option<(f64, f64)>, max_px: u32) -> String {
    let mut parts = Vec::new();
    if let Some((w, h)) = logical_points.filter(|(w, h)| *w > 1.0 && *h > 1.0 && w.is_finite() && h.is_finite()) {
        let p_min = w.min(h).round() as u32;
        let p_max = w.max(h).round() as u32;
        // Dynamically orient the crop window to match portrait vs landscape frames
        // while trimming iOS HEVC 16-pixel macroblock padding cleanly.
        parts.push(format!(
            "crop=w=2*floor(min(iw\\,if(gt(iw\\,ih)\\,{p_max}\\,{p_min})*max(1\\,round(iw/if(gt(iw\\,ih)\\,{p_max}\\,{p_min}))))/2):\
h=2*floor(min(ih\\,if(gt(iw\\,ih)\\,{p_min}\\,{p_max})*max(1\\,round(iw/if(gt(iw\\,ih)\\,{p_max}\\,{p_min}))))/2):x=0:y=0"
        ));
    }
    if max_px > 0 {
        parts.push(format!(
            "scale=w=if(gt(max(iw\\,ih)\\,{max_px})\\,max(2\\,2*round(iw*{max_px}/max(iw\\,ih)/2))\\,iw):\
h=if(gt(max(iw\\,ih)\\,{max_px})\\,max(2\\,2*round(ih*{max_px}/max(iw\\,ih)/2))\\,ih)"
        ));
    }
    parts.join(",")
}

/// Extracts the last complete JPEG image (`FF D8 ... FF D9`) from a concatenated MJPEG buffer.
pub fn extract_last_jpeg(buf: &[u8]) -> Option<&[u8]> {
    let mut last: Option<&[u8]> = None;
    let mut i = 0;
    while i + 3 < buf.len() {
        if buf[i] == 0xff && buf[i + 1] == 0xd8 {
            if let Some(end) = find_jpeg_eoi(buf, i + 2) {
                last = Some(&buf[i..end]);
                i = end;
                continue;
            }
            break;
        }
        i += 1;
    }
    last
}

fn find_jpeg_eoi(buf: &[u8], mut pos: usize) -> Option<usize> {
    // Walk JPEG markers accurately so embedded 0xFF 0xD9 inside EXIF/entropy chunks isn't misread.
    while pos + 1 < buf.len() {
        if buf[pos] != 0xff {
            pos += 1;
            continue;
        }
        while pos < buf.len() && buf[pos] == 0xff {
            pos += 1;
        }
        if pos >= buf.len() {
            return None;
        }
        let marker = buf[pos];
        pos += 1;
        if marker == 0xd9 {
            return Some(pos);
        }
        if marker == 0x00 || (0xd0..=0xd8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if marker == 0xda {
            // SOS segment: scan entropy-coded data until next non-stuffed marker.
            if pos + 2 > buf.len() {
                return None;
            }
            let len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
            if len < 2 || pos + len > buf.len() {
                return None;
            }
            pos += len;
            while pos + 1 < buf.len() {
                if buf[pos] == 0xff {
                    let next = buf[pos + 1];
                    if next == 0x00 || (0xd0..=0xd7).contains(&next) {
                        pos += 2;
                        continue;
                    }
                    if next == 0xff {
                        pos += 1;
                        continue;
                    }
                    break;
                }
                pos += 1;
            }
            continue;
        }
        if pos + 2 > buf.len() {
            return None;
        }
        let len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        if len < 2 || pos + len > buf.len() {
            return None;
        }
        pos += len;
    }
    None
}

/// Parses `(width, height)` from a JPEG SOF header without decoding pixels.
pub fn jpeg_dimensions(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < 4 || buf[0] != 0xff || buf[1] != 0xd8 {
        return None;
    }
    let mut pos = 2;
    while pos + 1 < buf.len() {
        if buf[pos] != 0xff {
            pos += 1;
            continue;
        }
        while pos < buf.len() && buf[pos] == 0xff {
            pos += 1;
        }
        if pos >= buf.len() {
            return None;
        }
        let marker = buf[pos];
        pos += 1;
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if marker == 0x00 || (0xd0..=0xd8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > buf.len() {
            return None;
        }
        let len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        if len < 2 || pos + len > buf.len() {
            return None;
        }
        // SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15
        if matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        ) {
            if len < 7 {
                return None;
            }
            let h = u16::from_be_bytes([buf[pos + 3], buf[pos + 4]]) as u32;
            let w = u16::from_be_bytes([buf[pos + 5], buf[pos + 6]]) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
            return None;
        }
        pos += len;
    }
    None
}

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Extracts the last complete PNG image from a concatenated PNG pipe buffer.
pub fn extract_last_png(buf: &[u8]) -> Option<&[u8]> {
    let mut last: Option<&[u8]> = None;
    let mut i = 0;
    while i + 8 <= buf.len() {
        if buf[i..i + 8] == PNG_SIG {
            let mut pos = i + 8;
            while pos + 12 <= buf.len() {
                let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
                    as usize;
                let chunk_type = &buf[pos + 4..pos + 8];
                let Some(next) = pos.checked_add(12).and_then(|p| p.checked_add(len)) else {
                    break;
                };
                if next > buf.len() {
                    break;
                }
                pos = next;
                if chunk_type == b"IEND" {
                    last = Some(&buf[i..pos]);
                    break;
                }
            }
            i = pos.max(i + 8);
            continue;
        }
        i += 1;
    }
    last
}

/// Parses `(width, height)` from a PNG IHDR chunk without decoding pixels.
pub fn png_dimensions(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < 24 || buf[..8] != PNG_SIG || &buf[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let h = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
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

    let frame_hash = perceptual_frame_hash(&rgb);

    Ok(EncodedShot {
        base64: B64.encode(&out),
        format: fmt,
        width: out_w,
        height: out_h,
        raw_width: raw_w,
        raw_height: raw_h,
        frame_hash,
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

    fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
        let rgb = vec![0x66u8; (width * height * 3) as usize];
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 80)
            .encode(&rgb, width, height, ColorType::Rgb8.into())
            .unwrap();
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
        assert_eq!(jpeg_dimensions(&decoded), Some((480, 960)));
    }

    #[test]
    fn decodes_8bit_png_passthrough_size() {
        let raw = make_png(320, 640, false);
        let shot = encode_screenshot(&raw, 960, "png", 82).expect("8-bit png");
        assert_eq!(shot.format, "png");
        assert_eq!(shot.width, 320);
        assert_eq!(shot.height, 640);
        let decoded = B64.decode(&shot.base64).unwrap();
        assert_eq!(png_dimensions(&decoded), Some((320, 640)));
    }

    #[test]
    fn extracts_last_jpeg_and_png_from_concatenated_streams() {
        let j1 = make_jpeg(64, 128);
        let j2 = make_jpeg(96, 192);
        let mut combined_j = Vec::new();
        combined_j.extend_from_slice(&j1);
        combined_j.extend_from_slice(&j2);
        let last_j = extract_last_jpeg(&combined_j).expect("last jpeg");
        assert_eq!(jpeg_dimensions(last_j), Some((96, 192)));

        let p1 = make_png(40, 80, false);
        let p2 = make_png(72, 144, false);
        let mut combined_p = Vec::new();
        combined_p.extend_from_slice(&p1);
        combined_p.extend_from_slice(&p2);
        let last_p = extract_last_png(&combined_p).expect("last png");
        assert_eq!(png_dimensions(last_p), Some((72, 144)));
    }

    #[test]
    fn builds_crop_and_scale_filter() {
        let vf = build_hevc_vf(Some((390.0, 844.0)), 960);
        assert!(vf.contains("crop=w="));
        assert!(vf.contains("390"));
        assert!(vf.contains("844"));
        assert!(vf.contains("scale=w="));
        assert!(vf.contains("960"));
        assert_eq!(jpeg_quality_to_qscale(82), 5);
        assert_eq!(jpeg_quality_to_qscale(95), 2);
    }

    #[test]
    fn perceptual_hash_ignores_status_bar_and_minor_noise_but_detects_ui_change() {
        let mut base = RgbImage::from_pixel(320, 640, image::Rgb([120, 120, 120]));
        for y in 120..300 {
            for x in 40..280 {
                base.put_pixel(x, y, image::Rgb([220, 60, 40]));
            }
        }
        let h_base = perceptual_frame_hash(&base);
        assert!(h_base.starts_with("p16:"));

        // Mutate top 5% status bar only (rows 0..32 of 640) -> hash must match identically.
        let mut status_bar_changed = base.clone();
        for y in 0..30 {
            for x in 0..320 {
                status_bar_changed.put_pixel(x, y, image::Rgb([255, 255, 0]));
            }
        }
        assert_eq!(perceptual_frame_hash(&status_bar_changed), h_base);

        // Apply slight +/-2 alternating compression-like jitter -> hash must stay stable.
        let mut noisy = base.clone();
        for (x, y, px) in noisy.enumerate_pixels_mut() {
            let delta: i16 = if (x + y) % 2 == 0 { 2 } else { -2 };
            for c in 0..3 {
                px[c] = (px[c] as i16 + delta).clamp(0, 255) as u8;
            }
        }
        assert_eq!(perceptual_frame_hash(&noisy), h_base);

        // Real UI change in screen body -> hash must change.
        let mut ui_changed = base.clone();
        for y in 400..520 {
            for x in 60..260 {
                ui_changed.put_pixel(x, y, image::Rgb([20, 200, 80]));
            }
        }
        assert_ne!(perceptual_frame_hash(&ui_changed), h_base);
    }
}
