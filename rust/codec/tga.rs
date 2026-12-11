//! TGA decode and optimal RLE encode, including quantized color-mapped output.

use super::quantize::quantize;
use super::{zero_transparent_rgba, CodecError, DecodedImage, EncodeJob, Samples};

pub fn decode(data: &[u8]) -> Result<DecodedImage, CodecError> {
    if data.len() < 18 {
        return Err(CodecError::Read("tga header is truncated".into()));
    }
    let id_len = data[0] as usize;
    let cmap_type = data[1];
    let image_type = data[2];
    let cmap_start = u16::from_le_bytes([data[3], data[4]]) as usize;
    let cmap_len = u16::from_le_bytes([data[5], data[6]]) as usize;
    let cmap_depth = data[7];
    let width = u16::from_le_bytes([data[12], data[13]]) as u32;
    let height = u16::from_le_bytes([data[14], data[15]]) as u32;
    let depth = data[16];
    let descriptor = data[17];
    if width == 0 || height == 0 {
        return Err(CodecError::Read("tga image is empty".into()));
    }
    let mut offset = 18 + id_len;
    let cmap_bpp = cmap_depth as usize / 8;
    let cmap_bytes = if cmap_type == 1 { cmap_len * cmap_bpp.max(1) } else { 0 };
    if offset + cmap_bytes > data.len() {
        return Err(CodecError::Read("tga colormap is truncated".into()));
    }
    let colormap = data[offset..offset + cmap_bytes].to_vec();
    offset += cmap_bytes;

    let bpp = match image_type {
        1 | 9 => 1,
        3 | 11 => 1,
        2 | 10 => depth as usize / 8,
        _ => return Err(CodecError::Unsupported(format!("tga image type {image_type}"))),
    };
    if bpp == 0 {
        return Err(CodecError::Read("tga pixel depth is invalid".into()));
    }
    let pixel_count = width as usize * height as usize;
    let rle = matches!(image_type, 9 | 10 | 11);
    let raw = if rle {
        decode_rle(&data[offset..], pixel_count, bpp)?
    } else {
        let nbytes = pixel_count * bpp;
        if offset + nbytes > data.len() {
            return Err(CodecError::Read("tga pixel data is truncated".into()));
        }
        data[offset..offset + nbytes].to_vec()
    };
    let mut rgba = match image_type {
        1 | 9 => expand_mapped(&raw, &colormap, cmap_start, cmap_bpp)?,
        3 | 11 => {
            let mut px = Vec::with_capacity(raw.len() * 4);
            for g in &raw {
                px.extend_from_slice(&[*g, *g, *g, 255]);
            }
            px
        }
        _ => bgr_to_rgba(&raw, bpp)?,
    };
    if descriptor & 0x20 == 0 {
        flip_rows(&mut rgba, width as usize);
    }
    Ok(DecodedImage {
        width,
        height,
        channels: 4,
        samples: Samples::U8(rgba),
        icc: None,
        exif: None,
        source: super::ImageFormat::Tga,
    })
}

pub fn encode(image: &DecodedImage, job: &EncodeJob) -> Result<Vec<u8>, CodecError> {
    if image.width > u16::MAX as u32 || image.height > u16::MAX as u32 {
        return Err(CodecError::Unsupported("tga dimensions must fit in 16 bits".into()));
    }
    if job.lossless {
        let mut rgba = image.to_rgba8();
        zero_transparent_rgba(&mut rgba);
        let opaque = rgba.chunks_exact(4).all(|px| px[3] == 255);
        let (pixels, depth, descriptor) = if opaque {
            (rgba_to_bgr(&rgba), 24, 0x20)
        } else {
            (rgba_to_bgra(&rgba), 32, 0x28)
        };
        let bpp = depth / 8;
        let rle = rle_encode(&pixels, bpp);
        let (image_type, body) = if rle.len() < pixels.len() {
            (10u8, rle)
        } else {
            (2u8, pixels)
        };
        return Ok(write_truecolor(
            image.width as u16,
            image.height as u16,
            depth as u8,
            descriptor,
            image_type,
            &body,
        ));
    }

    let quantized = quantize(image, job)?;
    let mut cmap = Vec::with_capacity(quantized.palette.len() * 4);
    let mut any_alpha = false;
    for color in &quantized.palette {
        cmap.extend_from_slice(&[color.b, color.g, color.r, color.a]);
        any_alpha |= color.a < 255;
    }
    let cmap_depth = if any_alpha { 32 } else { 24 };
    if cmap_depth == 24 {
        let rgb: Vec<u8> = quantized
            .palette
            .iter()
            .flat_map(|color| [color.b, color.g, color.r])
            .collect();
        cmap = rgb;
    }
    let body = rle_encode(&quantized.indices, 1);
    let mut out = Vec::new();
    push_header(
        &mut out,
        true,
        9,
        quantized.palette.len() as u16,
        cmap_depth,
        image.width as u16,
        image.height as u16,
        8,
        if any_alpha { 0x28 } else { 0x20 },
    );
    out.extend_from_slice(&cmap);
    out.extend_from_slice(&body);
    Ok(out)
}

fn write_truecolor(width: u16, height: u16, depth: u8, descriptor: u8, image_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(18 + body.len());
    push_header(&mut out, false, image_type, 0, 0, width, height, depth, descriptor);
    out.extend_from_slice(body);
    out
}

fn push_header(
    out: &mut Vec<u8>,
    cmap: bool,
    image_type: u8,
    cmap_len: u16,
    cmap_depth: u8,
    width: u16,
    height: u16,
    depth: u8,
    descriptor: u8,
) {
    out.push(0);
    out.push(u8::from(cmap));
    out.push(image_type);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&cmap_len.to_le_bytes());
    out.push(cmap_depth);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(depth);
    out.push(descriptor);
}

fn rle_encode(pixels: &[u8], bpp: usize) -> Vec<u8> {
    let count = pixels.len() / bpp;
    let mut out = Vec::with_capacity(pixels.len());
    let mut index = 0;
    while index < count {
        let mut run = 1;
        while index + run < count && run < 128 && pixel(pixels, bpp, index) == pixel(pixels, bpp, index + run) {
            run += 1;
        }
        if run >= 2 {
            out.push(0x80 | (run as u8 - 1));
            out.extend_from_slice(pixel(pixels, bpp, index));
            index += run;
            continue;
        }
        let start = index;
        index += 1;
        while index < count && index - start < 128 {
            let mut peek = 1;
            while index + peek < count && peek < 128 && pixel(pixels, bpp, index) == pixel(pixels, bpp, index + peek) {
                peek += 1;
            }
            if peek >= 2 {
                break;
            }
            index += 1;
        }
        let raw = index - start;
        out.push((raw as u8) - 1);
        out.extend_from_slice(&pixels[start * bpp..index * bpp]);
    }
    out
}

fn pixel(pixels: &[u8], bpp: usize, index: usize) -> &[u8] {
    &pixels[index * bpp..(index + 1) * bpp]
}

fn decode_rle(data: &[u8], pixels: usize, bpp: usize) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(pixels * bpp);
    let mut index = 0;
    let mut produced = 0;
    while produced < pixels {
        if index >= data.len() {
            return Err(CodecError::Read("truncated tga rle stream".into()));
        }
        let header = data[index];
        index += 1;
        let count = (header & 0x7F) as usize + 1;
        if produced + count > pixels {
            return Err(CodecError::Read("tga rle overruns the image".into()));
        }
        if header & 0x80 != 0 {
            if index + bpp > data.len() {
                return Err(CodecError::Read("truncated tga rle packet".into()));
            }
            let px = &data[index..index + bpp];
            index += bpp;
            for _ in 0..count {
                out.extend_from_slice(px);
            }
        } else {
            let nbytes = count * bpp;
            if index + nbytes > data.len() {
                return Err(CodecError::Read("truncated tga raw packet".into()));
            }
            out.extend_from_slice(&data[index..index + nbytes]);
            index += nbytes;
        }
        produced += count;
    }
    Ok(out)
}

fn bgr_to_rgba(raw: &[u8], bpp: usize) -> Result<Vec<u8>, CodecError> {
    if !matches!(bpp, 3 | 4) {
        return Err(CodecError::Unsupported(format!("tga pixel size {bpp}")));
    }
    let mut rgba = Vec::with_capacity(raw.len() / bpp * 4);
    for px in raw.chunks_exact(bpp) {
        let alpha = if bpp == 4 { px[3] } else { 255 };
        rgba.extend_from_slice(&[px[2], px[1], px[0], alpha]);
    }
    Ok(rgba)
}

fn expand_mapped(indices: &[u8], colormap: &[u8], start: usize, cmap_bpp: usize) -> Result<Vec<u8>, CodecError> {
    if !matches!(cmap_bpp, 3 | 4) {
        return Err(CodecError::Unsupported(format!("tga colormap depth {cmap_bpp}")));
    }
    let mut rgba = Vec::with_capacity(indices.len() * 4);
    for &index in indices {
        let slot = index as usize;
        if slot < start {
            return Err(CodecError::Read("tga color index before colormap start".into()));
        }
        let entry = slot - start;
        let at = entry * cmap_bpp;
        if at + cmap_bpp > colormap.len() {
            return Err(CodecError::Read("tga color index outside colormap".into()));
        }
        let px = &colormap[at..at + cmap_bpp];
        let alpha = if cmap_bpp == 4 { px[3] } else { 255 };
        rgba.extend_from_slice(&[px[2], px[1], px[0], alpha]);
    }
    Ok(rgba)
}

fn rgba_to_bgr(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len() / 4 * 3);
    for px in rgba.chunks_exact(4) {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    out
}

fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    out
}

fn flip_rows(rgba: &mut [u8], width: usize) {
    let stride = width * 4;
    let height = rgba.len() / stride;
    for y in 0..height / 2 {
        let a = y * stride;
        let b = (height - 1 - y) * stride;
        for offset in 0..stride {
            rgba.swap(a + offset, b + offset);
        }
    }
}
