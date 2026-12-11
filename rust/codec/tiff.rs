//! TIFF decode and encode: Deflate/LZW/PackBits, Zstd, palette, and JPEG strips.

use super::jpeg;
use super::quantize::quantize;
use super::{CodecError, DecodedImage, EncodeJob, Samples};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression as FlateCompression;
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use tiff::encoder::colortype::{Gray16, Gray8, RGB16, RGB8, RGBA16, RGBA8};
use tiff::encoder::compression::{Deflate, DeflateLevel, Lzw, Packbits};
use tiff::encoder::TiffEncoder;
use tiff::tags::{Predictor, Tag};
use tiff::ColorType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TiffMethod {
    Deflate,
    Zstd,
    Lzw,
    Packbits,
    Jpeg,
}

impl TiffMethod {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "deflate" => Some(Self::Deflate),
            "zstd" => Some(Self::Zstd),
            "lzw" => Some(Self::Lzw),
            "packbits" => Some(Self::Packbits),
            "jpeg" => Some(Self::Jpeg),
            _ => None,
        }
    }
}

const ZSTD: u16 = 50000;

pub fn decode(data: &[u8]) -> Result<DecodedImage, CodecError> {
    match decode_with_crate(data) {
        Ok(image) => Ok(image),
        Err(crate_err) => decode_custom(data).map_err(|custom| {
            CodecError::Read(format!("{crate_err}; {custom}"))
        }),
    }
}

fn decode_with_crate(data: &[u8]) -> Result<DecodedImage, CodecError> {
    let mut decoder = tiff::decoder::Decoder::new(Cursor::new(data))
        .map_err(|err| CodecError::Read(format!("tiff: {err}")))?;
    let (width, height) = decoder
        .dimensions()
        .map_err(|err| CodecError::Read(format!("tiff: {err}")))?;
    let color = decoder
        .colortype()
        .map_err(|err| CodecError::Read(format!("tiff: {err}")))?;
    let icc = match decoder.find_tag(Tag::Unknown(34675)) {
        Ok(Some(value)) => value.into_u8_vec().ok(),
        _ => None,
    };
    let decoded = decoder
        .read_image()
        .map_err(|err| CodecError::Read(format!("tiff: {err}")))?;
    let (channels, samples) = match (color, decoded) {
        (ColorType::Gray(8), tiff::decoder::DecodingResult::U8(buf)) => (1, Samples::U8(buf)),
        (ColorType::Gray(16), tiff::decoder::DecodingResult::U16(buf)) => (1, Samples::U16(buf)),
        (ColorType::RGB(8), tiff::decoder::DecodingResult::U8(buf)) => (3, Samples::U8(buf)),
        (ColorType::RGB(16), tiff::decoder::DecodingResult::U16(buf)) => (3, Samples::U16(buf)),
        (ColorType::RGBA(8), tiff::decoder::DecodingResult::U8(buf)) => (4, Samples::U8(buf)),
        (ColorType::RGBA(16), tiff::decoder::DecodingResult::U16(buf)) => (4, Samples::U16(buf)),
        (color, _) => {
            return Err(CodecError::Unsupported(format!("tiff color {color:?}")));
        }
    };
    Ok(DecodedImage {
        width,
        height,
        channels,
        samples,
        icc,
        exif: None,
        source: super::ImageFormat::Tiff,
    })
}

pub fn encode(image: &DecodedImage, job: &EncodeJob) -> Result<Vec<u8>, CodecError> {
    if job.lossless && job.tiff_compression == TiffMethod::Jpeg {
        return Err(CodecError::Unsupported(
            "tiff jpeg compression is lossy; use deflate, zstd, lzw, or packbits with --lossless".into(),
        ));
    }
    if !job.lossless && job.tiff_compression == TiffMethod::Jpeg {
        return encode_jpeg_strip(image, job);
    }
    if job.lossless {
        return encode_samples(image, job.tiff_compression, job.effort, true, image.icc.as_deref(), !job.strip);
    }

    let quantized = quantize(image, job)?;
    if image.is_opaque() && matches!(job.tiff_compression, TiffMethod::Deflate | TiffMethod::Zstd) {
        return encode_palette(image.width, image.height, &quantized.indices, &quantized.palette, job);
    }
    let expanded = expand_quantized(image.width, image.height, &quantized, image.has_alpha() && !image.is_opaque());
    encode_samples(&expanded, job.tiff_compression, job.effort, true, None, false)
}

fn encode_jpeg_strip(image: &DecodedImage, job: &EncodeJob) -> Result<Vec<u8>, CodecError> {
    let mut jpeg_job = job.clone();
    jpeg_job.lossless = false;
    jpeg_job.target = Some(super::ImageFormat::Jpeg);
    let jpeg_bytes = jpeg::encode(image, &jpeg_job)?;
    write_container(
        image.width,
        image.height,
        8,
        3,
        6,
        7,
        1,
        None,
        None,
        None,
        &jpeg_bytes,
    )
}

fn expand_quantized(
    width: u32,
    height: u32,
    quantized: &super::quantize::Quantized,
    keep_alpha: bool,
) -> DecodedImage {
    let channels = if keep_alpha { 4 } else { 3 };
    let mut data = Vec::with_capacity(quantized.indices.len() * channels);
    for &index in &quantized.indices {
        let color = quantized.palette.get(index as usize).copied().unwrap_or(imagequant::RGBA {
            r: 0,
            g: 0,
            b: 0,
            a: 255,
        });
        if keep_alpha {
            data.extend_from_slice(&[color.r, color.g, color.b, color.a]);
        } else {
            data.extend_from_slice(&[color.r, color.g, color.b]);
        }
    }
    DecodedImage {
        width,
        height,
        channels: channels as u8,
        samples: Samples::U8(data),
        icc: None,
        exif: None,
        source: super::ImageFormat::Tiff,
    }
}

fn encode_samples(
    image: &DecodedImage,
    method: TiffMethod,
    effort: u8,
    predictor: bool,
    icc: Option<&[u8]>,
    _keep_icc: bool,
) -> Result<Vec<u8>, CodecError> {
    match method {
        TiffMethod::Zstd => encode_zstd(image, effort, predictor, icc),
        TiffMethod::Jpeg => Err(CodecError::Unsupported("internal jpeg tiff path".into())),
        TiffMethod::Deflate | TiffMethod::Lzw | TiffMethod::Packbits => {
            encode_with_crate(image, method, effort, predictor, icc)
        }
    }
}

fn encode_with_crate(
    image: &DecodedImage,
    method: TiffMethod,
    effort: u8,
    predictor: bool,
    icc: Option<&[u8]>,
) -> Result<Vec<u8>, CodecError> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut buffer).map_err(|err| CodecError::Write(format!("tiff: {err}")))?;
        match (&image.samples, image.channels, method) {
            (Samples::U8(data), 1, TiffMethod::Deflate) => {
                write_typed::<_, Gray8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 1, predictor), Deflate::with_level(deflate_level(effort)), predictor, icc)?;
            }
            (Samples::U8(data), 3, TiffMethod::Deflate) => {
                write_typed::<_, RGB8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 3, predictor), Deflate::with_level(deflate_level(effort)), predictor, icc)?;
            }
            (Samples::U8(data), 4, TiffMethod::Deflate) => {
                write_typed::<_, RGBA8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 4, predictor), Deflate::with_level(deflate_level(effort)), predictor, icc)?;
            }
            (Samples::U16(data), 1, TiffMethod::Deflate) => {
                write_typed::<_, Gray16, _>(&mut encoder, image, differenced_u16(data, image.width as usize, 1, predictor), Deflate::with_level(deflate_level(effort)), predictor, icc)?;
            }
            (Samples::U16(data), 3, TiffMethod::Deflate) => {
                write_typed::<_, RGB16, _>(&mut encoder, image, differenced_u16(data, image.width as usize, 3, predictor), Deflate::with_level(deflate_level(effort)), predictor, icc)?;
            }
            (Samples::U16(data), 4, TiffMethod::Deflate) => {
                write_typed::<_, RGBA16, _>(&mut encoder, image, differenced_u16(data, image.width as usize, 4, predictor), Deflate::with_level(deflate_level(effort)), predictor, icc)?;
            }
            (Samples::U8(data), 1, TiffMethod::Lzw) => {
                write_typed::<_, Gray8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 1, predictor), Lzw, predictor, icc)?;
            }
            (Samples::U8(data), 3, TiffMethod::Lzw) => {
                write_typed::<_, RGB8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 3, predictor), Lzw, predictor, icc)?;
            }
            (Samples::U8(data), 4, TiffMethod::Lzw) => {
                write_typed::<_, RGBA8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 4, predictor), Lzw, predictor, icc)?;
            }
            (Samples::U16(data), 1, TiffMethod::Lzw) => {
                write_typed::<_, Gray16, _>(&mut encoder, image, differenced_u16(data, image.width as usize, 1, predictor), Lzw, predictor, icc)?;
            }
            (Samples::U16(data), 3, TiffMethod::Lzw) => {
                write_typed::<_, RGB16, _>(&mut encoder, image, differenced_u16(data, image.width as usize, 3, predictor), Lzw, predictor, icc)?;
            }
            (Samples::U16(data), 4, TiffMethod::Lzw) => {
                write_typed::<_, RGBA16, _>(&mut encoder, image, differenced_u16(data, image.width as usize, 4, predictor), Lzw, predictor, icc)?;
            }
            (Samples::U8(data), 1, TiffMethod::Packbits) => {
                write_typed::<_, Gray8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 1, predictor), Packbits, predictor, icc)?;
            }
            (Samples::U8(data), 3, TiffMethod::Packbits) => {
                write_typed::<_, RGB8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 3, predictor), Packbits, predictor, icc)?;
            }
            (Samples::U8(data), 4, TiffMethod::Packbits) => {
                write_typed::<_, RGBA8, _>(&mut encoder, image, differenced_u8(data, image.width as usize, 4, predictor), Packbits, predictor, icc)?;
            }
            (Samples::U8(_), 2, method) | (Samples::U16(_), 2, method) => {
                let expanded = expand_gray_alpha(image);
                return encode_with_crate(&expanded, method, effort, predictor, icc);
            }
            _ => {
                return Err(CodecError::Unsupported(
                    "this tiff compression does not support the source sample format".into(),
                ));
            }
        }
    }
    Ok(buffer.into_inner())
}

fn write_typed<W, C, D>(
    encoder: &mut TiffEncoder<W>,
    image: &DecodedImage,
    samples: Vec<C::Inner>,
    compression: D,
    predictor: bool,
    icc: Option<&[u8]>,
) -> Result<(), CodecError>
where
    W: Write + std::io::Seek,
    C: tiff::encoder::colortype::ColorType,
    D: tiff::encoder::compression::Compression,
    [C::Inner]: tiff::encoder::TiffValue,
{
    let mut image_encoder = encoder
        .new_image_with_compression::<C, D>(image.width, image.height, compression)
        .map_err(|err| CodecError::Write(format!("tiff: {err}")))?;
    if predictor {
        image_encoder
            .encoder()
            .write_tag(Tag::Predictor, Predictor::Horizontal.to_u16())
            .map_err(|err| CodecError::Write(format!("tiff: {err}")))?;
    }
    if image.channels == 4 {
        image_encoder
            .encoder()
            .write_tag(Tag::ExtraSamples, 2u16)
            .map_err(|err| CodecError::Write(format!("tiff: {err}")))?;
    }
    if let Some(icc) = icc {
        image_encoder
            .encoder()
            .write_tag(Tag::Unknown(34675), icc)
            .map_err(|err| CodecError::Write(format!("tiff icc: {err}")))?;
    }
    image_encoder
        .write_data(&samples)
        .map_err(|err| CodecError::Write(format!("tiff: {err}")))?;
    Ok(())
}

fn encode_zstd(image: &DecodedImage, effort: u8, predictor: bool, icc: Option<&[u8]>) -> Result<Vec<u8>, CodecError> {
    let (bits, spp, payload) = raw_samples(image, predictor)?;
    let level = match effort {
        0 | 1 => 1,
        2 => 3,
        3 => 6,
        4 => 10,
        5 => 15,
        _ => 19,
    };
    let compressed = zstd::stream::encode_all(Cursor::new(payload), level)
        .map_err(|err| CodecError::Write(format!("zstd: {err}")))?;
    write_container(
        image.width,
        image.height,
        bits,
        spp,
        photometric(spp),
        ZSTD,
        if predictor { 2 } else { 1 },
        extra_samples(spp),
        icc,
        None,
        &compressed,
    )
}

fn encode_palette(
    width: u32,
    height: u32,
    indices: &[u8],
    palette: &[imagequant::RGBA],
    job: &EncodeJob,
) -> Result<Vec<u8>, CodecError> {
    let mut stored = indices.to_vec();
    difference_u8(&mut stored, width as usize, 1);
    let compressed = if job.tiff_compression == TiffMethod::Zstd {
        zstd::stream::encode_all(Cursor::new(stored), 10)
            .map_err(|err| CodecError::Write(format!("zstd: {err}")))?
    } else {
        zlib_compress(&stored, deflate_level(job.effort))?
    };
    let compression = if job.tiff_compression == TiffMethod::Zstd { ZSTD } else { 8 };
    let mut colormap = vec![0u16; 256 * 3];
    for (index, color) in palette.iter().enumerate().take(256) {
        colormap[index] = u16::from(color.r) * 257;
        colormap[256 + index] = u16::from(color.g) * 257;
        colormap[512 + index] = u16::from(color.b) * 257;
    }
    write_container(
        width,
        height,
        8,
        1,
        3,
        compression,
        2,
        None,
        None,
        Some(&colormap),
        &compressed,
    )
}

fn photometric(spp: u16) -> u16 {
    if spp == 1 { 1 } else { 2 }
}

fn extra_samples(spp: u16) -> Option<u16> {
    if spp == 2 || spp == 4 { Some(2) } else { None }
}

fn raw_samples(image: &DecodedImage, predictor: bool) -> Result<(u16, u16, Vec<u8>), CodecError> {
    let spp = u16::from(image.channels);
    match &image.samples {
        Samples::U8(data) => {
            let mut stored = data.clone();
            if predictor {
                difference_u8(
                    &mut stored,
                    image.width as usize * image.channels as usize,
                    image.channels as usize,
                );
            }
            Ok((8, spp, stored))
        }
        Samples::U16(data) => {
            let mut stored = data.clone();
            if predictor {
                difference_u16(
                    &mut stored,
                    image.width as usize * image.channels as usize,
                    image.channels as usize,
                );
            }
            let mut bytes = Vec::with_capacity(stored.len() * 2);
            for sample in stored {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            Ok((16, spp, bytes))
        }
    }
}

fn differenced_u8(data: &[u8], width: usize, spp: usize, predictor: bool) -> Vec<u8> {
    let mut stored = data.to_vec();
    if predictor {
        difference_u8(&mut stored, width.saturating_mul(spp), spp);
    }
    stored
}

fn differenced_u16(data: &[u16], width: usize, spp: usize, predictor: bool) -> Vec<u16> {
    let mut stored = data.to_vec();
    if predictor {
        difference_u16(&mut stored, width.saturating_mul(spp), spp);
    }
    stored
}

fn difference_u8(samples: &mut [u8], row_len: usize, spp: usize) {
    if spp == 0 || row_len == 0 {
        return;
    }
    for row in samples.chunks_mut(row_len) {
        for index in (spp..row.len()).rev() {
            row[index] = row[index].wrapping_sub(row[index - spp]);
        }
    }
}

fn difference_u16(samples: &mut [u16], row_len: usize, spp: usize) {
    if spp == 0 || row_len == 0 {
        return;
    }
    for row in samples.chunks_mut(row_len) {
        for index in (spp..row.len()).rev() {
            row[index] = row[index].wrapping_sub(row[index - spp]);
        }
    }
}

fn integrate_u8(samples: &mut [u8], row_len: usize, spp: usize) {
    if spp == 0 || row_len == 0 {
        return;
    }
    for row in samples.chunks_mut(row_len) {
        for index in spp..row.len() {
            row[index] = row[index].wrapping_add(row[index - spp]);
        }
    }
}

fn integrate_u16(samples: &mut [u16], row_len: usize, spp: usize) {
    if spp == 0 || row_len == 0 {
        return;
    }
    for row in samples.chunks_mut(row_len) {
        for index in spp..row.len() {
            row[index] = row[index].wrapping_add(row[index - spp]);
        }
    }
}

fn deflate_level(effort: u8) -> DeflateLevel {
    match effort {
        0 | 1 => DeflateLevel::Fast,
        2..=4 => DeflateLevel::Balanced,
        _ => DeflateLevel::Best,
    }
}

fn zlib_level(level: DeflateLevel) -> FlateCompression {
    match level {
        DeflateLevel::Fast => FlateCompression::fast(),
        DeflateLevel::Balanced => FlateCompression::new(6),
        DeflateLevel::Best => FlateCompression::best(),
        _ => FlateCompression::best(),
    }
}

fn zlib_compress(data: &[u8], level: DeflateLevel) -> Result<Vec<u8>, CodecError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), zlib_level(level));
    encoder
        .write_all(data)
        .and_then(|_| encoder.finish())
        .map_err(|err| CodecError::Write(format!("deflate: {err}")))
}

fn expand_gray_alpha(image: &DecodedImage) -> DecodedImage {
    let rgba = image.to_rgba8();
    DecodedImage {
        width: image.width,
        height: image.height,
        channels: 4,
        samples: Samples::U8(rgba),
        icc: image.icc.clone(),
        exif: None,
        source: image.source,
    }
}

struct Field {
    tag: u16,
    kind: u16,
    count: u32,
    data: Vec<u8>,
}

fn write_container(
    width: u32,
    height: u32,
    bits: u16,
    spp: u16,
    photometric: u16,
    compression: u16,
    predictor: u16,
    extra: Option<u16>,
    icc: Option<&[u8]>,
    colormap: Option<&[u16]>,
    strip: &[u8],
) -> Result<Vec<u8>, CodecError> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"II");
    bytes.extend_from_slice(&42u16.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    let strip_offset = bytes.len() as u32;
    bytes.extend_from_slice(strip);
    let ifd_offset = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&ifd_offset.to_le_bytes());

    let mut fields = vec![
        field_long(256, width),
        field_long(257, height),
        field_shorts(258, &vec![bits; spp as usize]),
        field_short(259, compression),
        field_short(262, photometric),
        field_long(273, strip_offset),
        field_short(277, spp),
        field_long(278, height),
        field_long(279, strip.len() as u32),
        field_short(284, 1),
    ];
    fields.push(field_short(317, predictor));
    if let Some(colormap) = colormap {
        fields.push(field_shorts(320, colormap));
    }
    if let Some(extra) = extra {
        fields.push(field_short(338, extra));
    }
    if compression == 7 || compression == 6 {
        fields.push(field_long(513, strip_offset));
        fields.push(field_long(514, strip.len() as u32));
    }
    if let Some(icc) = icc {
        fields.push(Field {
            tag: 34675,
            kind: 7,
            count: icc.len() as u32,
            data: icc.to_vec(),
        });
    }
    fields.sort_by_key(|field| field.tag);
    write_ifd(&mut bytes, ifd_offset, &fields)?;
    Ok(bytes)
}

fn field_short(tag: u16, value: u16) -> Field {
    Field { tag, kind: 3, count: 1, data: value.to_le_bytes().to_vec() }
}

fn field_long(tag: u16, value: u32) -> Field {
    Field { tag, kind: 4, count: 1, data: value.to_le_bytes().to_vec() }
}

fn field_shorts(tag: u16, values: &[u16]) -> Field {
    let mut data = Vec::with_capacity(values.len() * 2);
    for value in values {
        data.extend_from_slice(&value.to_le_bytes());
    }
    Field { tag, kind: 3, count: values.len() as u32, data }
}

fn write_ifd(bytes: &mut Vec<u8>, ifd_offset: u32, fields: &[Field]) -> Result<(), CodecError> {
    let ifd_bytes = 2 + fields.len() * 12 + 4;
    let mut overflow = Vec::new();
    bytes.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    for field in fields {
        bytes.extend_from_slice(&field.tag.to_le_bytes());
        bytes.extend_from_slice(&field.kind.to_le_bytes());
        bytes.extend_from_slice(&field.count.to_le_bytes());
        if field.data.len() <= 4 {
            let mut inline = [0u8; 4];
            inline[..field.data.len()].copy_from_slice(&field.data);
            bytes.extend_from_slice(&inline);
        } else {
            let offset = ifd_offset + ifd_bytes as u32 + overflow.len() as u32;
            bytes.extend_from_slice(&offset.to_le_bytes());
            overflow.extend_from_slice(&field.data);
            if overflow.len() % 2 == 1 {
                overflow.push(0);
            }
        }
    }
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&overflow);
    Ok(())
}

fn decode_custom(data: &[u8]) -> Result<DecodedImage, String> {
    if data.len() < 8 || !data.starts_with(b"II*\0") {
        return Err("not a little-endian TIFF".into());
    }
    let ifd = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    let fields = read_ifd(data, ifd)?;
    let width = field_u32(&fields, 256).ok_or("missing width")?;
    let height = field_u32(&fields, 257).ok_or("missing height")?;
    let compression = field_u16(&fields, 259).unwrap_or(1);
    let photometric = field_u16(&fields, 262).unwrap_or(2);
    let spp = field_u16(&fields, 277).unwrap_or(1) as usize;
    let predictor = field_u16(&fields, 317).unwrap_or(1);
    let bits = field_u16_vec(&fields, 258);
    let bit_depth = bits.first().copied().unwrap_or(8);
    let offset = field_u32(&fields, 273).ok_or("missing strip offset")? as usize;
    let length = field_u32(&fields, 279).ok_or("missing strip length")? as usize;
    if offset + length > data.len() {
        return Err("strip is outside the file".into());
    }
    let strip = &data[offset..offset + length];
    let raw = match compression {
        1 => strip.to_vec(),
        8 => zlib_decode(strip)?,
        ZSTD => zstd::stream::decode_all(strip).map_err(|err| err.to_string())?,
        7 | 6 => {
            let image = jpeg::decode(strip).map_err(|err| err.to_string())?;
            return Ok(image);
        }
        other => return Err(format!("unsupported tiff compression {other}")),
    };
    if photometric == 3 {
        let colormap = field_u16_vec(&fields, 320);
        let mut indices = raw;
        if predictor == 2 {
            integrate_u8(&mut indices, width as usize, 1);
        }
        let mut rgba = Vec::with_capacity(indices.len() * 4);
        for index in indices {
            let slot = index as usize;
            let r = colormap.get(slot).copied().unwrap_or(0) >> 8;
            let g = colormap.get(256 + slot).copied().unwrap_or(0) >> 8;
            let b = colormap.get(512 + slot).copied().unwrap_or(0) >> 8;
            rgba.extend_from_slice(&[r as u8, g as u8, b as u8, 255]);
        }
        return Ok(DecodedImage {
            width,
            height,
            channels: 4,
            samples: Samples::U8(rgba),
            icc: field_bytes(&fields, 34675),
            exif: None,
            source: super::ImageFormat::Tiff,
        });
    }
    let samples = if bit_depth == 16 {
        let mut wide = Vec::with_capacity(raw.len() / 2);
        for pair in raw.chunks_exact(2) {
            wide.push(u16::from_le_bytes([pair[0], pair[1]]));
        }
        if predictor == 2 {
            integrate_u16(&mut wide, width as usize * spp, spp);
        }
        Samples::U16(wide)
    } else {
        let mut bytes = raw;
        if predictor == 2 {
            integrate_u8(&mut bytes, width as usize * spp, spp);
        }
        Samples::U8(bytes)
    };
    Ok(DecodedImage {
        width,
        height,
        channels: spp as u8,
        samples,
        icc: field_bytes(&fields, 34675),
        exif: None,
        source: super::ImageFormat::Tiff,
    })
}

fn zlib_decode(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoder = ZlibDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(|err| err.to_string())?;
    Ok(out)
}

fn read_ifd(data: &[u8], offset: usize) -> Result<BTreeMap<u16, (u16, u32, Vec<u8>)>, String> {
    if offset + 2 > data.len() {
        return Err("ifd is outside the file".into());
    }
    let count = u16::from_le_bytes([data[offset], data[offset + 1]]) as usize;
    let mut fields = BTreeMap::new();
    for index in 0..count {
        let at = offset + 2 + index * 12;
        if at + 12 > data.len() {
            return Err("ifd entry is outside the file".into());
        }
        let tag = u16::from_le_bytes([data[at], data[at + 1]]);
        let kind = u16::from_le_bytes([data[at + 2], data[at + 3]]);
        let count = u32::from_le_bytes(data[at + 4..at + 8].try_into().unwrap());
        let unit = match kind {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => 1,
        };
        let nbytes = count as usize * unit;
        let value = if nbytes <= 4 {
            data[at + 8..at + 8 + nbytes].to_vec()
        } else {
            let ptr = u32::from_le_bytes(data[at + 8..at + 12].try_into().unwrap()) as usize;
            if ptr + nbytes > data.len() {
                return Err(format!("tag {tag} points outside the file"));
            }
            data[ptr..ptr + nbytes].to_vec()
        };
        fields.insert(tag, (kind, count, value));
    }
    Ok(fields)
}

fn field_u16(fields: &BTreeMap<u16, (u16, u32, Vec<u8>)>, tag: u16) -> Option<u16> {
    let (_, _, data) = fields.get(&tag)?;
    if data.len() < 2 {
        return None;
    }
    Some(u16::from_le_bytes([data[0], data[1]]))
}

fn field_u32(fields: &BTreeMap<u16, (u16, u32, Vec<u8>)>, tag: u16) -> Option<u32> {
    let (kind, _, data) = fields.get(&tag)?;
    if *kind == 3 && data.len() >= 2 {
        return Some(u32::from(u16::from_le_bytes([data[0], data[1]])));
    }
    if data.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes(data[..4].try_into().ok()?))
}

fn field_u16_vec(fields: &BTreeMap<u16, (u16, u32, Vec<u8>)>, tag: u16) -> Vec<u16> {
    let Some((_, _, data)) = fields.get(&tag) else {
        return Vec::new();
    };
    data.chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

fn field_bytes(fields: &BTreeMap<u16, (u16, u32, Vec<u8>)>, tag: u16) -> Option<Vec<u8>> {
    fields.get(&tag).map(|(_, _, data)| data.clone())
}
