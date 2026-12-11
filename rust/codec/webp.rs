//! WebP lossy (VP8) and lossless (VP8L) encoding via libwebp.

use super::{CodecError, DecodedImage, EncodeJob, Samples};

pub fn decode(data: &[u8]) -> Result<DecodedImage, CodecError> {
    let image = webp::Decoder::new(data)
        .decode()
        .ok_or_else(|| CodecError::Read("webp decode failed".into()))?;
    let channels = if image.is_alpha() { 4 } else { 3 };
    Ok(DecodedImage {
        width: image.width(),
        height: image.height(),
        channels,
        samples: Samples::U8(image.to_vec()),
        icc: None,
        exif: None,
        source: super::ImageFormat::Webp,
    })
}

pub fn encode(image: &DecodedImage, job: &EncodeJob) -> Result<Vec<u8>, CodecError> {
    let opaque = !image.has_alpha() || image.is_opaque();
    let pixels;
    let encoder = if opaque && image.channels != 4 && image.channels != 2 {
        pixels = image.to_rgb8();
        webp::Encoder::from_rgb(&pixels, image.width, image.height)
    } else if opaque && image.channels <= 3 {
        pixels = image.to_rgb8();
        webp::Encoder::from_rgb(&pixels, image.width, image.height)
    } else {
        pixels = image.to_rgba8();
        webp::Encoder::from_rgba(&pixels, image.width, image.height)
    };
    let quality = if job.quality_set {
        f32::from(job.max_quality.clamp(1, 100))
    } else {
        75.0
    };
    let mut config = webp::WebPConfig::new().map_err(|_| CodecError::Write("webp config failed".into()))?;
    config.lossless = i32::from(job.lossless);
    config.quality = if job.lossless { 100.0 } else { quality };
    config.method = i32::from(job.effort.min(6));
    config.alpha_compression = 1;
    let memory = encoder
        .encode_advanced(&config)
        .map_err(|err| CodecError::Write(format!("webp: {err:?}")))?;
    Ok(memory.to_vec())
}
