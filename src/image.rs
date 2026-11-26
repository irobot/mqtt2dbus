//! Image fetching and D-Bus image-data hint construction.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;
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
    // Guard against decompression bomb before allocating RGBA buffer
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
pub async fn fetch_image_as_dbus_hint(http: &Client, url_str: &str) -> Result<ImageData> {
    // Validate URL scheme - only allow http/https
    let parsed_url =
        Url::parse(url_str).with_context(|| format!("invalid image URL '{url_str}'"))?;

    if !matches!(parsed_url.scheme(), "http" | "https") {
        anyhow::bail!("refusing non-http(s) image URL: {url_str}");
    }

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
    let img = image::load_from_memory(&body)
        .with_context(|| format!("failed to decode image from {url_str}"))?;

    let rgba = if let Some((new_w, new_h)) =
        resize_target(img.width(), img.height()).with_context(|| format!("image url: {url_str}"))?
    {
        info!(
            "Downscaling image from {}x{} to {}x{}",
            img.width(),
            img.height(),
            new_w,
            new_h
        );
        // resize() on a DynamicImage returns its default container (RgbaImage)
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

#[cfg(test)]
mod tests {
    use super::*;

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
