//! MozJPEG lossy encoding and DCT-coefficient lossless rewrite.

use super::{CodecError, DecodedImage, EncodeJob, Samples};
use mozjpeg::{ColorSpace, Compress, Marker};

pub fn decode(data: &[u8]) -> Result<DecodedImage, CodecError> {
    let (icc, exif) = extract_metadata(data);
    let image = image::load_from_memory(data).map_err(|err| CodecError::Read(format!("jpeg: {err}")))?;
    let rgba = image.to_rgba8();
    Ok(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        channels: 4,
        samples: Samples::U8(rgba.into_raw()),
        icc,
        exif,
        source: super::ImageFormat::Jpeg,
    })
}

pub fn encode(image: &DecodedImage, job: &EncodeJob) -> Result<Vec<u8>, CodecError> {
    let quality = if job.quality_set {
        f32::from(job.max_quality.clamp(1, 100))
    } else {
        75.0
    };
    let gray = image.channels == 1 && image.is_opaque();
    let pixels = if gray {
        image.to_gray8().unwrap_or_else(|| image.to_rgb8())
    } else {
        image.to_rgb8()
    };
    let color = if gray && image.channels == 1 {
        ColorSpace::JCS_GRAYSCALE
    } else {
        ColorSpace::JCS_RGB
    };
    let width = image.width as usize;
    let height = image.height as usize;
    let effort = job.effort;
    let strip = job.strip;
    let icc = if strip { None } else { image.icc.clone() };
    let exif = if strip { None } else { image.exif.clone() };

    let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        encode_mozjpeg(&pixels, width, height, color, quality, effort, icc.as_deref(), exif.as_deref())
    }));
    match encoded {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(CodecError::Write("mozjpeg aborted while encoding".into())),
    }
}

fn encode_mozjpeg(
    pixels: &[u8],
    width: usize,
    height: usize,
    color: ColorSpace,
    quality: f32,
    effort: u8,
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
) -> Result<Vec<u8>, CodecError> {
    let mut comp = Compress::new(color);
    comp.set_size(width, height);
    comp.set_quality(quality);
    comp.set_optimize_coding(true);
    if color == ColorSpace::JCS_RGB {
        if quality >= 90.0 {
            comp.set_chroma_sampling_pixel_sizes((1, 1), (1, 1));
        } else {
            comp.set_chroma_sampling_pixel_sizes((2, 2), (2, 2));
        }
    }
    if effort >= 2 {
        comp.set_progressive_mode();
    }
    if effort >= 3 {
        comp.set_optimize_scans(true);
        comp.set_use_scans_in_trellis(true);
    }
    let mut started = comp
        .start_compress(Vec::new())
        .map_err(|err| CodecError::Write(format!("jpeg: {err}")))?;
    if let Some(exif) = exif {
        if !exif.is_empty() && exif.len() <= 65533 {
            started.write_marker(Marker::APP(1), exif);
        }
    }
    if let Some(icc) = icc {
        if !icc.is_empty() {
            started.write_icc_profile(icc);
        }
    }
    started
        .write_scanlines(pixels)
        .map_err(|err| CodecError::Write(format!("jpeg: {err}")))?;
    started
        .finish()
        .map_err(|err| CodecError::Write(format!("jpeg: {err}")))
}

pub fn optimize_coefficients(data: &[u8], strip: bool, effort: u8) -> Result<Vec<u8>, CodecError> {
    let optimized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        transcode_coefficients(data, strip, effort)
    }));
    match optimized {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(CodecError::Write("jpeg coefficient rewrite failed".into())),
    }
}

unsafe fn transcode_coefficients(data: &[u8], strip: bool, effort: u8) -> Result<Vec<u8>, CodecError> {
    use mozjpeg_sys::*;
    use std::mem;

    unsafe extern "C-unwind" fn abort_on_error(_cinfo: &mut jpeg_common_struct) {
        std::panic::resume_unwind(Box::new("mozjpeg error"));
    }

    let mut dinfo: jpeg_decompress_struct = mem::zeroed();
    let mut derr: jpeg_error_mgr = mem::zeroed();
    dinfo.common.err = jpeg_std_error(&mut derr);
    (*dinfo.common.err).error_exit = Some(abort_on_error);
    jpeg_create_decompress(&mut dinfo);
    jpeg_mem_src(&mut dinfo, data.as_ptr(), data.len() as c_ulong);
    if !strip {
        for marker in 0xE0..=0xEF {
            jpeg_save_markers(&mut dinfo, marker, 0xFFFF);
        }
        jpeg_save_markers(&mut dinfo, 0xFE, 0xFFFF);
    }
    let header = jpeg_read_header(&mut dinfo, 1);
    if header != 1 {
        jpeg_destroy_decompress(&mut dinfo);
        return Err(CodecError::Read("not a complete JPEG datastream".into()));
    }
    let coefs = jpeg_read_coefficients(&mut dinfo);
    if coefs.is_null() {
        jpeg_destroy_decompress(&mut dinfo);
        return Err(CodecError::Read("unable to read JPEG coefficients".into()));
    }

    let mut cinfo: jpeg_compress_struct = mem::zeroed();
    let mut cerr: jpeg_error_mgr = mem::zeroed();
    cinfo.common.err = jpeg_std_error(&mut cerr);
    (*cinfo.common.err).error_exit = Some(abort_on_error);
    jpeg_create_compress(&mut cinfo);
    let mut out_ptr: *mut u8 = std::ptr::null_mut();
    let mut out_len: c_ulong = 0;
    jpeg_mem_dest(&mut cinfo, &mut out_ptr, &mut out_len);
    jpeg_copy_critical_parameters(&dinfo, &mut cinfo);
    cinfo.optimize_coding = 1;
    if effort >= 2 {
        jpeg_simple_progression(&mut cinfo);
    }
    jpeg_write_coefficients(&mut cinfo, coefs);
    if !strip {
        let mut marker = dinfo.marker_list;
        while !marker.is_null() {
            let item = &*marker;
            if item.data_length > 0 && !item.data.is_null() {
                let bytes = std::slice::from_raw_parts(item.data, item.data_length as usize);
                jpeg_write_marker(&mut cinfo, c_int::from(item.marker), bytes.as_ptr(), item.data_length);
            }
            marker = item.next;
        }
    }
    jpeg_finish_compress(&mut cinfo);
    jpeg_finish_decompress(&mut dinfo);
    let bytes = if out_ptr.is_null() || out_len == 0 {
        None
    } else {
        Some(std::slice::from_raw_parts(out_ptr, out_len as usize).to_vec())
    };
    jpeg_destroy_compress(&mut cinfo);
    jpeg_destroy_decompress(&mut dinfo);
    if !out_ptr.is_null() {
        libc::free(out_ptr.cast());
    }
    bytes.ok_or_else(|| CodecError::Write("empty JPEG output".into()))
}

pub fn extract_metadata(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut icc_parts: Vec<(u8, u8, Vec<u8>)> = Vec::new();
    let mut exif = None;
    for (marker, payload) in segments(data) {
        if marker == 0xE1 && exif.is_none() && payload.starts_with(b"Exif\0\0") {
            exif = Some(payload);
        } else if marker == 0xE2 && payload.starts_with(b"ICC_PROFILE\0") && payload.len() >= 14 {
            let seq = payload[12];
            let count = payload[13];
            icc_parts.push((seq, count, payload[14..].to_vec()));
        }
    }
    let icc = assemble_icc(&mut icc_parts);
    (icc, exif)
}

fn assemble_icc(parts: &mut [(u8, u8, Vec<u8>)]) -> Option<Vec<u8>> {
    if parts.is_empty() {
        return None;
    }
    parts.sort_by_key(|part| part.0);
    let mut out = Vec::new();
    for part in parts.iter() {
        out.extend_from_slice(&part.2);
    }
    Some(out)
}

fn segments(data: &[u8]) -> Vec<(u8, Vec<u8>)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return Vec::new();
    }
    let mut index = 2;
    let mut out = Vec::new();
    while index + 3 < data.len() {
        if data[index] != 0xFF {
            break;
        }
        while index < data.len() && data[index] == 0xFF {
            index += 1;
        }
        if index >= data.len() {
            break;
        }
        let marker = data[index];
        index += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if index + 1 >= data.len() {
            break;
        }
        let len = u16::from_be_bytes([data[index], data[index + 1]]) as usize;
        if len < 2 || index + len > data.len() {
            break;
        }
        out.push((marker, data[index + 2..index + len].to_vec()));
        index += len;
    }
    out
}
