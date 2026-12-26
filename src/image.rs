//! Fetching remote images and converting them into the RGBA
//! `image-data` D-Bus hint payload for notifications.
//!
//! Fetching is bounded: http/https and `allowed_hosts` checks run
//! before any network I/O, plus body-size, decode, pixel-count, and
//! downscale limits. Any failure returns `Err` and the caller
//! dispatches without an image.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;

use crate::urlpolicy::AllowedHosts;
use serde::{Deserialize, Serialize};
use tracing::info;
use url::Url;
use zbus::Type;
use zvariant::OwnedValue;

/// Maximum response body size in bytes (20 MiB), enforced by the Content-Length early rejection and the hard streaming cap in `fetch_image_as_dbus_hint`.
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum total pixel count (width × height), enforced after decoding by `downscale_target()`.
const MAX_PIXELS: u64 = 50_000_000;
/// Maximum longest-side dimension (in pixels) for notification images.
/// Images larger than this are downscaled to fit, preserving aspect ratio.
const MAX_OUTPUT_DIMENSION: u32 = 256;
/// Maximum per-side dimension (in pixels) accepted by the decoder.
/// 4K camera snapshots (3840x2160) fit, while header-declared bombs such as
/// 20000x20000 are rejected before their pixel data is allocated.
const MAX_DECODE_DIMENSION: u32 = 10_000;
/// Maximum decoder allocation in bytes (64 MiB).
/// Applied via `image::Limits::max_alloc` in `decode_image`; bounds
/// allocation while decoding, independent of the encoded format.
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

/// Payload for the `image-data` D-Bus hint, in hint field order:
/// `(width, height, rowstride, has_alpha, bits_per_sample, channels, data)`.
///
/// Invariants (established by `fetch_image_as_dbus_hint`): RGBA8, so
/// `has_alpha` is `true`, `bits_per_sample` is 8, `channels` is 4,
/// `rowstride == width * 4`, and `data.len() == width * height * 4`.
#[derive(Debug, Clone, OwnedValue, Type, Serialize, Deserialize)]
pub(crate) struct ImageData {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) rowstride: i32,
    pub(crate) has_alpha: bool,
    pub(crate) bits_per_sample: i32,
    pub(crate) channels: i32,
    pub(crate) data: Vec<u8>,
}

/// Return the dimensions to downscale `(width, height)` to, or `None`
/// if both dimensions are already at most `MAX_OUTPUT_DIMENSION`.
///
/// On `Some`, the longest side is exactly `MAX_OUTPUT_DIMENSION`, aspect
/// ratio is preserved by rounding, and each side is at least 1.
/// Returns `Err` if `width * height` exceeds `MAX_PIXELS`; this is a
/// post-decode guard — see `decode_image` for the pre-allocation limits.
fn downscale_target(width: u32, height: u32) -> Result<Option<(u32, u32)>> {
    // Allocation during decode is bounded by the decoder limits in
    // decode_image(); this is a post-decode pixel-count guard.
    if (width as u64) * (height as u64) > MAX_PIXELS {
        anyhow::bail!("image dimensions too large ({width}x{height}, max {MAX_PIXELS} pixels)");
    }

    if width <= MAX_OUTPUT_DIMENSION && height <= MAX_OUTPUT_DIMENSION {
        return Ok(None);
    }
    let scale = MAX_OUTPUT_DIMENSION as f64 / width.max(height) as f64;
    let [new_w, new_h] = [width, height].map(|d| (d as f64 * scale).round().max(1.0) as u32);
    Ok(Some((new_w, new_h)))
}

/// Fetch the image at `url`, decode it, and return it as the RGBA
/// `image-data` D-Bus hint payload.
///
/// On success the image is RGBA8 with its longest side at most 256 px:
/// larger images are downscaled preserving aspect ratio, smaller ones
/// pass through unchanged. `Err` means no usable image; the caller
/// should dispatch the notification without `image_data`.
///
/// Before any network I/O, the initial URL must use http/https and its
/// host must pass `allowed_hosts` (an empty list imposes no restriction).
/// The caller must supply a `Client` with redirects disabled, since
/// redirects are not re-checked. The request times out after 5 s;
/// non-2xx responses, bodies over 20 MiB, decoder limits, and areas
/// over 50,000,000 px all return `Err`.
pub(crate) async fn fetch_image_as_dbus_hint(
    http: &Client,
    url: &str,
    allowed_hosts: &AllowedHosts,
) -> Result<ImageData> {
    let parsed_url = Url::parse(url).with_context(|| format!("invalid image URL '{url}'"))?;

    if !matches!(parsed_url.scheme(), "http" | "https") {
        anyhow::bail!("refusing non-http(s) image URL: {url}");
    }

    allowed_hosts.check_url(&parsed_url)?;

    let mut response = http
        .get(parsed_url.as_str())
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .with_context(|| format!("failed to fetch image from {url}"))?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status} fetching image from {url}");
    }

    // Early rejection only: a missing or lying header is caught by the streaming cap below.
    if let Some(len) = response.content_length()
        && len > MAX_IMAGE_BYTES
    {
        anyhow::bail!("image response too large ({len} bytes, max {MAX_IMAGE_BYTES}): {url}");
    }

    // Stream body with a hard cap (handles missing/lying Content-Length)
    let mut body: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() as u64 + chunk.len() as u64 > MAX_IMAGE_BYTES {
                    anyhow::bail!(
                        "image response exceeded size cap ({MAX_IMAGE_BYTES} bytes): {url}"
                    );
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                anyhow::bail!("failed to read image body from {url}: {e}");
            }
        }
    }

    let img = decode_image(&body).with_context(|| format!("failed to decode image from {url}"))?;

    let rgba = if let Some((new_w, new_h)) =
        downscale_target(img.width(), img.height()).with_context(|| format!("image url: {url}"))?
    {
        info!(
            from_w = img.width(),
            from_h = img.height(),
            to_w = new_w,
            to_h = new_h,
            "Downscaling image"
        );
        image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Lanczos3)
    } else {
        img.to_rgba8()
    };

    let (width, height) = rgba.dimensions();

    // The `image-data` hint is specified as `(iiibiiay)`, so the
    // dimensions must be `i32` on the wire even though they are
    // inherently non-negative. The casts are safe: `downscale_target`
    // caps the longest side at `MAX_OUTPUT_DIMENSION` (256), so
    // `width`, `height`, and `rowstride` (width * 4) always fit.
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

/// Decode `bytes` (format guessed from the content) into a
/// `DynamicImage`, without resizing or converting to RGBA.
///
/// Declared widths/heights over `MAX_DECODE_DIMENSION` (10,000 px) are
/// rejected from the header before pixel data is allocated; decoder
/// allocation is capped at `MAX_DECODE_ALLOC` (64 MiB). `Err` on
/// malformed input or any limit breach.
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

    /// Build a PNG signature + IHDR chunk (8-bit grayscale) declaring the
    /// given dimensions. No IDAT or pixel data follows.
    ///
    /// Hand-rolled because fixtures need declared dimensions with no matching
    /// pixel data; a real encoder would allocate that data first. CRCs are
    /// correct, so decoder rejection is attributable to the declared
    /// dimensions, not corruption.
    fn png_header_only(width: u32, height: u32) -> Vec<u8> {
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

    /// Extract the `LimitErrorKind` from an `image::ImageError::Limits` error. Panics on any other error.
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
        let png = png_header_only(20_001, 20_001);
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
        let mut png = png_header_only(9_000, 9_000);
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
        // encoder must decode normally, with dimensions unchanged.
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(64, 32)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let img = decode_image(&buf.into_inner()).unwrap();
        assert_eq!((img.width(), img.height()), (64, 32));
    }

    #[test]
    fn exactly_at_threshold_no_downscale() {
        assert_eq!(downscale_target(256, 256).unwrap(), None);
    }

    #[test]
    fn just_below_threshold_no_downscale() {
        assert_eq!(downscale_target(255, 255).unwrap(), None);
    }

    #[test]
    fn small_image_passes_through_unchanged() {
        assert_eq!(downscale_target(100, 50).unwrap(), None);
        assert_eq!(downscale_target(1, 1).unwrap(), None);
    }

    #[test]
    fn width_just_above_threshold_downscales() {
        // scale = 256/257 ≈ 0.9961; new_h = round(100 * 0.9961) = 100
        assert_eq!(downscale_target(257, 100).unwrap(), Some((256, 100)));
    }

    #[test]
    fn height_just_above_threshold_downscales() {
        // scale = 256/257 ≈ 0.9961; new_w = round(100 * 0.9961) = 100
        assert_eq!(downscale_target(100, 257).unwrap(), Some((100, 256)));
    }

    #[test]
    fn width_well_above_downscales_preserving_aspect_ratio() {
        // scale = 256/300 ≈ 0.8533; new_h = round(100 * 0.8533) = 85
        assert_eq!(downscale_target(300, 100).unwrap(), Some((256, 85)));
    }

    #[test]
    fn height_well_above_downscales_preserving_aspect_ratio() {
        // scale = 256/400 = 0.64; new_w = round(100 * 0.64) = 64
        assert_eq!(downscale_target(100, 400).unwrap(), Some((64, 256)));
    }

    #[test]
    fn elongated_image_clamps_small_dimension_to_one() {
        // scale = 256/1000 = 0.256; new_h = round(1 * 0.256) = 0 → clamped to 1
        assert_eq!(downscale_target(1000, 1).unwrap(), Some((256, 1)));
    }

    #[test]
    fn bomb_guard_triggers() {
        // 8000 * 7000 = 56_000_000 > MAX_PIXELS (50_000_000)
        assert!(downscale_target(8000, 7000).is_err());
    }

    #[test]
    fn just_under_pixel_limit_does_not_trigger_bomb() {
        // 7071 * 7071 = 49_999_041 ≤ MAX_PIXELS; will downscale since > 256
        let result = downscale_target(7071, 7071).unwrap();
        assert_eq!(result, Some((256, 256)));
    }

    #[test]
    fn just_over_pixel_limit_triggers_bomb() {
        // 7072 * 7072 = 50_013_184 > MAX_PIXELS
        assert!(downscale_target(7072, 7072).is_err());
    }
}
