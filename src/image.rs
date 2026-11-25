//! Image fetching and D-Bus image-data hint construction.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::info;
use url::Url;
use zbus::zvariant::Type;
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

/// Fetches an image from a URL, converts to RGBA, and returns the data
/// in the format expected by the `image-data` D-Bus hint:
/// (width, height, rowstride, has_alpha, bits_per_sample, channels, raw_bytes)
pub async fn fetch_image_as_dbus_hint(http: &Client, url_str: &str) -> Result<ImageData> {
    // Validate URL scheme — only allow http/https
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

    // Guard against decompression bomb before allocating RGBA buffer
    let (w, h) = (img.width(), img.height());
    if (w as u64) * (h as u64) > MAX_PIXELS {
        anyhow::bail!("image dimensions too large ({w}x{h}, max {MAX_PIXELS} pixels): {url_str}");
    }

    // Downscale if the longest side exceeds MAX_IMAGE_DIMENSION
    let rgba: image::RgbaImage =
        if img.width() > MAX_IMAGE_DIMENSION || img.height() > MAX_IMAGE_DIMENSION {
            let scale = MAX_IMAGE_DIMENSION as f64 / img.width().max(img.height()) as f64;
            let [new_w, new_h] =
                [img.width(), img.height()].map(|d| (d as f64 * scale).round().max(1.0) as u32);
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
