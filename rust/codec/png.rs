//! PNG decode, indexed/truecolor encode, and oxipng recompression.

use super::quantize::quantize;
use super::{CodecError, DecodedImage, EncodeJob, Samples};
use oxipng::{Deflater, Options, StripChunks, ZopfliOptions};
use png::{BitDepth, ColorType, Decoder, Encoder, Transformations};
use std::io::Cursor;
use std::num::NonZero;

pub fn decode(data: &[u8]) -> Result<DecodedImage, CodecError> {
    let mut limits = png::Limits::default();
    limits.bytes = 512 * 1024 * 1024;
    let mut decoder = Decoder::new_with_limits(Cursor::new(data), limits);
    decoder.set_transformations(Transformations::EXPAND);
    let mut reader = decoder
        .read_info()
        .map_err(|err| CodecError::Read(format!("png: {err}")))?;
    let icc = reader.info().icc_profile.as_ref().map(|profile| profile.to_vec());
    let mut buf = vec![0; reader.output_buffer_size()];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|err| CodecError::Read(format!("png: {err}")))?;
    let channels = match frame.color_type {
        ColorType::Grayscale => 1,
        ColorType::GrayscaleAlpha => 2,
        ColorType::Rgb => 3,
        ColorType::Rgba => 4,
        ColorType::Indexed => {
            return Err(CodecError::Read("png palette was not expanded".into()));
        }
    } as u8;
    let samples = match frame.bit_depth {
        BitDepth::Eight => Samples::U8(buf[..frame.buffer_size()].to_vec()),
        BitDepth::Sixteen => {
            let bytes = &buf[..frame.buffer_size()];
            let mut wide = Vec::with_capacity(bytes.len() / 2);
            for pair in bytes.chunks_exact(2) {
                wide.push(u16::from_be_bytes([pair[0], pair[1]]));
            }
            Samples::U16(wide)
        }
        other => {
            return Err(CodecError::Unsupported(format!("png bit depth {other:?}")));
        }
    };
    Ok(DecodedImage {
        width: frame.width,
        height: frame.height,
        channels,
        samples,
        icc,
        exif: None,
        source: super::ImageFormat::Png,
    })
}

pub fn optimize_bytes(data: &[u8], effort: u8, strip: bool) -> Result<Vec<u8>, CodecError> {
    let mut opts = options_for_effort(effort);
    opts.optimize_alpha = true;
    opts.strip = if strip { StripChunks::All } else { StripChunks::None };
    opts.force = true;
    oxipng::optimize_from_memory(data, &opts).map_err(|err| CodecError::Write(format!("oxipng: {err}")))
}

pub fn encode(image: &DecodedImage, job: &EncodeJob) -> Result<(Vec<u8>, Option<u8>), CodecError> {
    let (encoded, quality) = if job.lossless {
        (encode_truecolor(image, !job.strip)?, None)
    } else {
        let quantized = quantize(image, job)?;
        let quality = quantized.quality;
        let bytes = encode_indexed(
            image.width,
            image.height,
            &quantized.indices,
            &quantized.palette,
            !job.strip,
            image,
        )?;
        (bytes, Some(quality))
    };
    let mut optimized = optimize_bytes(&encoded, job.effort, job.strip)?;
    if optimized.len() > encoded.len() && job.effort <= 1 {
        optimized = encoded;
    }
    Ok((optimized, quality))
}

fn encode_indexed(
    width: u32,
    height: u32,
    indices: &[u8],
    palette: &[imagequant::RGBA],
    keep_metadata: bool,
    image: &DecodedImage,
) -> Result<Vec<u8>, CodecError> {
    let mut buf = Vec::new();
    let mut encoder = Encoder::new(&mut buf, width, height);
    encoder.set_color(ColorType::Indexed);
    encoder.set_depth(BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut rgb = Vec::with_capacity(palette.len() * 3);
    let mut alpha = Vec::with_capacity(palette.len());
    let mut uses_alpha = false;
    for color in palette {
        rgb.extend_from_slice(&[color.r, color.g, color.b]);
        alpha.push(color.a);
        uses_alpha |= color.a < 255;
    }
    encoder.set_palette(rgb);
    if uses_alpha {
        encoder.set_trns(alpha);
    }
    let mut writer = encoder
        .write_header()
        .map_err(|err| CodecError::Write(format!("png: {err}")))?;
    if keep_metadata {
        write_icc(&mut writer, image.icc.as_deref())?;
    }
    writer
        .write_image_data(indices)
        .map_err(|err| CodecError::Write(format!("png: {err}")))?;
    drop(writer);
    Ok(buf)
}

fn encode_truecolor(image: &DecodedImage, keep_metadata: bool) -> Result<Vec<u8>, CodecError> {
    let mut buf = Vec::new();
    let mut encoder = Encoder::new(&mut buf, image.width, image.height);
    let color = match image.channels {
        1 => ColorType::Grayscale,
        2 => ColorType::GrayscaleAlpha,
        3 => ColorType::Rgb,
        _ => ColorType::Rgba,
    };
    encoder.set_color(color);
    encoder.set_depth(if image.bit_depth() == 16 {
        BitDepth::Sixteen
    } else {
        BitDepth::Eight
    });
    encoder.set_compression(png::Compression::Fast);
    let bytes = match &image.samples {
        Samples::U8(data) => data.clone(),
        Samples::U16(data) => {
            let mut be = Vec::with_capacity(data.len() * 2);
            for sample in data {
                be.extend_from_slice(&sample.to_be_bytes());
            }
            be
        }
    };
    let mut writer = encoder
        .write_header()
        .map_err(|err| CodecError::Write(format!("png: {err}")))?;
    if keep_metadata {
        write_icc(&mut writer, image.icc.as_deref())?;
    }
    writer
        .write_image_data(&bytes)
        .map_err(|err| CodecError::Write(format!("png: {err}")))?;
    drop(writer);
    Ok(buf)
}

fn write_icc(writer: &mut png::Writer<&mut Vec<u8>>, icc: Option<&[u8]>) -> Result<(), CodecError> {
    let Some(icc) = icc else {
        return Ok(());
    };
    if icc.is_empty() {
        return Ok(());
    }
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut payload = Vec::new();
    payload.extend_from_slice(b"icc\0\0");
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    zlib.write_all(icc)
        .and_then(|_| zlib.finish())
        .map_err(|err| CodecError::Write(format!("icc: {err}")))
        .map(|compressed| payload.extend_from_slice(&compressed))?;
    writer
        .write_chunk(png::chunk::iCCP, &payload)
        .map_err(|err| CodecError::Write(format!("png icc: {err}")))?;
    Ok(())
}

fn options_for_effort(effort: u8) -> Options {
    let preset = match effort {
        0 | 1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 5,
        _ => 6,
    };
    let mut opts = Options::from_preset(preset);
    opts.optimize_alpha = true;
    if effort >= 6 {
        let mut zopfli = ZopfliOptions::default();
        zopfli.iteration_count = NonZero::new(8).unwrap();
        opts.deflater = Deflater::Zopfli(zopfli);
    }
    opts
}
