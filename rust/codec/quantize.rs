//! Palette quantization plus spatial palette reordering.

use super::{zero_transparent_rgba, CodecError, DecodedImage, EncodeJob};
use imagequant::{Attributes, QuantizationResult, RGBA};

pub struct Quantized {
    pub indices: Vec<u8>,
    pub palette: Vec<RGBA>,
    pub quality: u8,
}

pub fn quantize(image: &DecodedImage, job: &EncodeJob) -> Result<Quantized, CodecError> {
    let mut rgba = image.to_rgba8();
    zero_transparent_rgba(&mut rgba);
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return Err(CodecError::Invalid("empty image".into()));
    }

    let mut attr = Attributes::new();
    attr.set_speed(i32::from(job.speed.clamp(1, 10)))
        .map_err(|_| CodecError::Invalid("speed must be between 1 and 10".into()))?;
    attr.set_quality(job.min_quality, job.max_quality)
        .map_err(|_| CodecError::Invalid("quality must be min-max in range 0-100".into()))?;
    if job.colors > 0 {
        attr.set_max_colors(job.colors)
            .map_err(|_| CodecError::Invalid("number of colors must be between 2 and 256".into()))?;
    }
    if job.posterize > 0 {
        attr.set_min_posterization(job.posterize)
            .map_err(|_| CodecError::Invalid("posterization should be 0-4 bits".into()))?;
    }
    attr.set_last_index_transparent(job.last_index_transparent);

    let pixels = to_rgba_pixels(&rgba);
    let mut src = attr
        .new_image(pixels, width, height, 0.0)
        .map_err(|_| CodecError::Memory)?;

    let mut result = if let Some(map) = &job.map_png {
        quantize_from_map(&attr, map)?
    } else {
        attr.quantize(&mut src).map_err(map_liq_error)?
    };
    result
        .set_dithering_level(job.floyd.clamp(0.0, 1.0))
        .map_err(|_| CodecError::Invalid("dithering level must be between 0 and 1".into()))?;
    let _ = result.set_output_gamma(0.45455);

    let (mut palette, mut indices) = result.remapped(&mut src).map_err(map_liq_error)?;
    let quality = result.quantization_quality().unwrap_or(job.max_quality);
    reorder_palette(&mut indices, &mut palette, width);
    Ok(Quantized {
        indices,
        palette,
        quality,
    })
}

fn quantize_from_map(attr: &Attributes, map_png: &[u8]) -> Result<QuantizationResult, CodecError> {
    let decoded = super::decode(map_png, super::detect_format(map_png).unwrap_or(super::ImageFormat::Png))?;
    let rgba = decoded.to_rgba8();
    let pixels = to_rgba_pixels(&rgba);
    let mut map_image = attr
        .new_image(pixels, decoded.width as usize, decoded.height as usize, 0.0)
        .map_err(|_| CodecError::Invalid("unable to load --map image".into()))?;
    let mut mapped = attr
        .quantize(&mut map_image)
        .map_err(|_| CodecError::Invalid("unable to read colors from --map image".into()))?;
    let palette = mapped.palette().to_vec();
    QuantizationResult::from_palette(attr, &palette, 0.0)
        .map_err(|_| CodecError::Invalid("unable to apply --map palette".into()))
}

fn to_rgba_pixels(rgba: &[u8]) -> Vec<RGBA> {
    rgba.chunks_exact(4)
        .map(|px| RGBA {
            r: px[0],
            g: px[1],
            b: px[2],
            a: px[3],
        })
        .collect()
}

fn map_liq_error(err: imagequant::Error) -> CodecError {
    if err == imagequant::Error::QualityTooLow {
        CodecError::Quality
    } else if err == imagequant::Error::OutOfMemory {
        CodecError::Memory
    } else {
        CodecError::Invalid(err.to_string())
    }
}

/// Greedy co-occurrence reorder so neighboring pixels get nearby indices.
pub fn reorder_palette(indices: &mut [u8], palette: &mut [RGBA], width: usize) {
    let n = palette.len();
    if n <= 2 || width == 0 {
        return;
    }
    let mut freq = vec![0u32; n];
    for &idx in indices.iter() {
        if (idx as usize) < n {
            freq[idx as usize] += 1;
        }
    }
    let mut co = vec![0u32; n * n];
    for row in indices.chunks(width) {
        for pair in row.windows(2) {
            let a = pair[0] as usize;
            let b = pair[1] as usize;
            if a < n && b < n && a != b {
                co[a * n + b] += 1;
                co[b * n + a] += 1;
            }
        }
    }
    let mut used = vec![false; n];
    let mut order = Vec::with_capacity(n);
    let mut current = (0..n).max_by_key(|&i| freq[i]).unwrap_or(0);
    for _ in 0..n {
        used[current] = true;
        order.push(current);
        let mut best = None;
        let mut best_score = 0u32;
        for candidate in 0..n {
            if used[candidate] {
                continue;
            }
            let score = co[current * n + candidate];
            if score > best_score {
                best_score = score;
                best = Some(candidate);
            }
        }
        current = best.unwrap_or_else(|| (0..n).find(|&i| !used[i]).unwrap_or(0));
    }

    let old_palette = palette.to_vec();
    let mut remap = vec![0u8; n];
    for (new_index, &old_index) in order.iter().enumerate() {
        remap[old_index] = new_index as u8;
        palette[new_index] = old_palette[old_index];
    }
    for idx in indices.iter_mut() {
        let old = *idx as usize;
        if old < n {
            *idx = remap[old];
        }
    }
}
