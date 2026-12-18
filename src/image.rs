//! Image fetching and D-Bus image-data hint construction.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;

use crate::urlpolicy::AllowedHosts;
use serde::{Deserialize, Serialize};
use tracing::info;
use url::Url;
use zbus::Type;
use zvariant::OwnedValue;

/// Maximum response body size in bytes (20 MB).
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum total pixel count (width × height) to prevent decompression bombs.
const MAX_PIXELS: u64 = 50_000_000; // ~50 MP
/// Maximum longest-side dimension (in pixels) for notification images.
/// Images larger than this are downscaled to fit, preserving aspect ratio.
const MAX_IMAGE_DIMENSION: u32 = 256;
/// Maximum per-side dimension (in pixels) accepted by the decoder.
/// 4K camera snapshots (3840x2160) fit, while header-declared bombs such as
/// 20000x20000 are rejected before their pixel data is allocated.
const MAX_DECODE_DIMENSION: u32 = 10_000;
/// Maximum decoder allocation in bytes (64 MiB, roughly 16.7 MP of RGBA).
/// Notification images are downscaled to 256 px anyway, so this is far above
/// legitimate sources; combined with the dispatch concurrency cap in
/// `main.rs` it bounds worst-case concurrent decode memory.
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, OwnedValue, Type, Serialize, Deserialize)]
pub struct ImageData {
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub has_alpha: bool,
    pub bits_per_sample: i32,
    pub channels: i32,
    pub data: Vec<u8>,
}

/// Compute the target dimensions for downscaling, or `None` if no resize is needed.
///
/// Returns `Ok(None)` if neither dimension exceeds `MAX_IMAGE_DIMENSION` (no resize needed).
/// Returns `Err` if the image area exceeds `MAX_PIXELS` (decompression bomb guard).
fn resize_target(width: u32, height: u32) -> Result<Option<(u32, u32)>> {
    // Allocation during decode is bounded by the decoder limits in
    // decode_image(); this is a post-decode pixel-count guard.
    if (width as u64) * (height as u64) > MAX_PIXELS {
        anyhow::bail!("image dimensions too large ({width}x{height}, max {MAX_PIXELS} pixels)");
    }

    if width <= MAX_IMAGE_DIMENSION && height <= MAX_IMAGE_DIMENSION {
        return Ok(None);
    }
    let scale = MAX_IMAGE_DIMENSION as f64 / width.max(height) as f64;
    let [new_w, new_h] = [width, height].map(|d| (d as f64 * scale).round().max(1.0) as u32);
    Ok(Some((new_w, new_h)))
}

/// Fetches an image from a URL, converts to RGBA, and returns the data
/// in the format expected by the `image-data` D-Bus hint:
/// (width, height, rowstride, has_alpha, bits_per_sample, channels, raw_bytes)
///
/// The URL must use the http/https scheme and its host must pass the
/// config-level `allowed_hosts` check (an empty list imposes no restriction);
/// both checks run before any network I/O.
pub async fn fetch_image_as_dbus_hint(
    http: &Client,
    url_str: &str,
    allowlist: &AllowedHosts,
) -> Result<ImageData> {
    // Validate URL scheme - only allow http/https
    let parsed_url =
        Url::parse(url_str).with_context(|| format!("invalid image URL '{url_str}'"))?;

    if !matches!(parsed_url.scheme(), "http" | "https") {
        anyhow::bail!("refusing non-http(s) image URL: {url_str}");
    }

    allowlist.check_url(&parsed_url)?;

    let mut response = http
        .get(parsed_url.as_str())
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .with_context(|| format!("failed to fetch image from {url_str}"))?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status} fetching image from {url_str}");
    }

    // Check Content-Length header as an early rejection (best-effort)
    if let Some(len) = response.content_length()
        && len > MAX_IMAGE_BYTES
    {
        anyhow::bail!("image response too large ({len} bytes, max {MAX_IMAGE_BYTES}): {url_str}");
    }

    // Stream body with a hard cap (handles missing/lying Content-Length)
    let mut body: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() as u64 + chunk.len() as u64 > MAX_IMAGE_BYTES {
                    anyhow::bail!(
                        "image response exceeded size cap ({MAX_IMAGE_BYTES} bytes): {url_str}"
                    );
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                anyhow::bail!("failed to read image body from {url_str}: {e}");
            }
        }
    }

    // Decode and convert to RGBA
    let img =
        decode_image(&body).with_context(|| format!("failed to decode image from {url_str}"))?;

    let rgba = if let Some((new_w, new_h)) =
        resize_target(img.width(), img.height()).with_context(|| format!("image url: {url_str}"))?
    {
        info!(
            from_w = img.width(),
            from_h = img.height(),
            to_w = new_w,
            to_h = new_h,
            "Downscaling image"
        );
        // resize() returns ImageBuffer<Rgba<u8>, _> for a DynamicImage input
        image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Lanczos3)
    } else {
        img.to_rgba8()
    };

    let (width, height) = rgba.dimensions();

    let channels: i32 = 4;
    let rowstride = (width as i32) * channels;

    Ok(ImageData {
        width: width as i32,
        height: height as i32,
        rowstride,
        has_alpha: true,
        bits_per_sample: 8,
        channels: 4,
        data: rgba.into_raw(),
    })
}

/// Decode image bytes with strict decoder resource limits, rejecting
/// decompression bombs before their pixel data is allocated.
fn decode_image(bytes: &[u8]) -> Result<image::DynamicImage> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(limits);
    Ok(reader.decode()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Assemble a PNG chunk with a correct CRC-32 over type + data.
    fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = chunk_type.to_vec();
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32fast::hash(&crc_input).to_be_bytes());
        out
    }

    /// Build a PNG signature + IHDR chunk (8-bit grayscale) with the given
    /// declared dimensions. The chunk CRCs are correct, so decoder rejection
    /// is attributable to the declared dimensions rather than corruption.
    /// Hand-rolled because bomb fixtures need an IHDR that declares
    /// dimensions with no matching pixel data; a real encoder would have to
    /// allocate that data first.
    fn crafted_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(0); // color type: grayscale
        ihdr.extend_from_slice(&[0, 0, 0]); // compression, filter, interlace
        png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        png
    }

    fn limits_kind(err: &anyhow::Error) -> image::error::LimitErrorKind {
        let img_err = err
            .downcast_ref::<image::ImageError>()
            .expect("expected an image::ImageError");
        match img_err {
            image::ImageError::Limits(e) => e.kind(),
            other => panic!("expected a Limits error, got {other:?}"),
        }
    }

    #[test]
    fn decode_rejects_dimensions_over_limit() {
        // 20001x20001 grayscale would decode to ~400 MB; exceeds both
        // max_image_width and max_image_height, and the PNG decoder checks
        // header dimensions before allocating pixel data.
        let png = crafted_png_header(20_001, 20_001);
        let err = decode_image(&png).unwrap_err();
        assert_eq!(
            limits_kind(&err),
            image::error::LimitErrorKind::DimensionError
        );
    }

    #[test]
    fn decode_rejects_allocation_over_limit() {
        // 9000x9000 grayscale is within the 10 000 px per-side limit but
        // declares ~81 MB of decoded pixels, over the 64 MiB allocation cap.
        // The IDAT payload is never decompressed: the decoder consults the
        // declared header size before allocating.
        let mut png = crafted_png_header(9_000, 9_000);
        png.extend_from_slice(&png_chunk(b"IDAT", &[0u8; 8]));
        let err = decode_image(&png).unwrap_err();
        assert_eq!(
            limits_kind(&err),
            image::error::LimitErrorKind::InsufficientMemory
        );
    }

    #[test]
    fn decode_accepts_normal_image() {
        // Positive control: a small image encoded by the crate's own PNG
        // encoder must pass the decode limits untouched.
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(64, 32)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let img = decode_image(&buf.into_inner()).unwrap();
        assert_eq!((img.width(), img.height()), (64, 32));
    }

    #[test]
    fn exactly_at_threshold_no_resize() {
        assert_eq!(resize_target(256, 256).unwrap(), None);
    }

    #[test]
    fn just_below_threshold_no_resize() {
        assert_eq!(resize_target(255, 255).unwrap(), None);
    }

    #[test]
    fn small_image_passes_through_unchanged() {
        assert_eq!(resize_target(100, 50).unwrap(), None);
        assert_eq!(resize_target(1, 1).unwrap(), None);
    }

    #[test]
    fn width_just_above_threshold_resizes() {
        // scale = 256/257 ≈ 0.9961; new_h = round(100 * 0.9961) = 100
        assert_eq!(resize_target(257, 100).unwrap(), Some((256, 100)));
    }

    #[test]
    fn height_just_above_threshold_resizes() {
        // scale = 256/257 ≈ 0.9961; new_w = round(100 * 0.9961) = 100
        assert_eq!(resize_target(100, 257).unwrap(), Some((100, 256)));
    }

    #[test]
    fn width_well_above_resizes_preserving_aspect_ratio() {
        // scale = 256/300 ≈ 0.8533; new_h = round(100 * 0.8533) = 85
        assert_eq!(resize_target(300, 100).unwrap(), Some((256, 85)));
    }

    #[test]
    fn height_well_above_resizes_preserving_aspect_ratio() {
        // scale = 256/400 = 0.64; new_w = round(100 * 0.64) = 64
        assert_eq!(resize_target(100, 400).unwrap(), Some((64, 256)));
    }

    #[test]
    fn elongated_image_clamps_small_dimension_to_one() {
        // scale = 256/1000 = 0.256; new_h = round(1 * 0.256) = 0 → clamped to 1
        assert_eq!(resize_target(1000, 1).unwrap(), Some((256, 1)));
    }

    #[test]
    fn bomb_guard_triggers() {
        // 8000 * 7000 = 56_000_000 > MAX_PIXELS (50_000_000)
        assert!(resize_target(8000, 7000).is_err());
    }

    #[test]
    fn just_under_pixel_limit_does_not_trigger_bomb() {
        // 7071 * 7071 = 49_999_041 ≤ MAX_PIXELS; will resize since > 256
        let result = resize_target(7071, 7071).unwrap();
        assert_eq!(result, Some((256, 256)));
    }

    #[test]
    fn just_over_pixel_limit_triggers_bomb() {
        // 7072 * 7072 = 50_013_184 > MAX_PIXELS
        assert!(resize_target(7072, 7072).is_err());
    }
}
