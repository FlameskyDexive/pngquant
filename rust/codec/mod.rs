//! Multi-format decode, quantize, and encode pipeline.

mod color;
mod jpeg;
mod png;
mod quantize;
mod tga;
mod tiff;
mod webp;

use std::fmt;

pub use tiff::TiffMethod;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Tga,
    Tiff,
    Webp,
}

impl ImageFormat {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => None,
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "tga" => Some(Self::Tga),
            "tif" | "tiff" => Some(Self::Tiff),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    /// `auto` is accepted by [`Self::parse_setting`] and rejected here.
    pub fn parse_setting(text: &str) -> Result<Option<Self>, ()> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(None),
            "png" => Ok(Some(Self::Png)),
            "jpg" | "jpeg" => Ok(Some(Self::Jpeg)),
            "tga" => Ok(Some(Self::Tga)),
            "tif" | "tiff" => Ok(Some(Self::Tiff)),
            "webp" => Ok(Some(Self::Webp)),
            _ => Err(()),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Tga => "tga",
            Self::Tiff => "tif",
            Self::Webp => "webp",
        }
    }

    pub fn from_path(path: &str) -> Option<Self> {
        let ext = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let ext = ext.rsplit('.').next()?.to_ascii_lowercase();
        Self::parse(&ext)
    }
}

#[derive(Clone, Debug)]
pub enum CodecError {
    Read(String),
    Write(String),
    Invalid(String),
    Unsupported(String),
    Quality,
    #[allow(dead_code)]
    TooLarge,
    Memory,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(msg) | Self::Write(msg) | Self::Invalid(msg) | Self::Unsupported(msg) => {
                f.write_str(msg)
            }
            Self::Quality => f.write_str("quality too low"),
            Self::TooLarge => f.write_str("result is larger than the limit"),
            Self::Memory => f.write_str("out of memory"),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Samples {
    U8(Vec<u8>),
    U16(Vec<u16>),
}

#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// 1 = gray, 2 = gray+alpha, 3 = rgb, 4 = rgba.
    pub channels: u8,
    pub samples: Samples,
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
    pub source: ImageFormat,
}

impl DecodedImage {
    pub fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    pub fn bit_depth(&self) -> u8 {
        match self.samples {
            Samples::U8(_) => 8,
            Samples::U16(_) => 16,
        }
    }

    pub fn has_alpha(&self) -> bool {
        self.channels == 2 || self.channels == 4
    }

    pub fn is_opaque(&self) -> bool {
        match self.channels {
            1 | 3 => true,
            2 => match &self.samples {
                Samples::U8(data) => data.chunks_exact(2).all(|px| px[1] == 255),
                Samples::U16(data) => data.chunks_exact(2).all(|px| px[1] == u16::MAX),
            },
            4 => match &self.samples {
                Samples::U8(data) => data.chunks_exact(4).all(|px| px[3] == 255),
                Samples::U16(data) => data.chunks_exact(4).all(|px| px[3] == u16::MAX),
            },
            _ => false,
        }
    }

    /// 8-bit RGBA, scaling 16-bit channels down by 8 bits.
    pub fn to_rgba8(&self) -> Vec<u8> {
        let pixels = self.pixel_count();
        let mut out = vec![0u8; pixels * 4];
        match &self.samples {
            Samples::U8(data) => expand_u8(data, self.channels, &mut out),
            Samples::U16(data) => {
                let shifted: Vec<u8> = data.iter().map(|s| (*s >> 8) as u8).collect();
                expand_u8(&shifted, self.channels, &mut out);
            }
        }
        out
    }

    /// RGB composited over white. JPEG has no alpha channel.
    pub fn to_rgb8(&self) -> Vec<u8> {
        let rgba = self.to_rgba8();
        let mut rgb = Vec::with_capacity(self.pixel_count() * 3);
        for px in rgba.chunks_exact(4) {
            let a = u16::from(px[3]);
            let blend = |c: u8| -> u8 {
                ((u16::from(c) * a + 255 * (255 - a)) / 255) as u8
            };
            rgb.push(blend(px[0]));
            rgb.push(blend(px[1]));
            rgb.push(blend(px[2]));
        }
        rgb
    }

    pub fn to_gray8(&self) -> Option<Vec<u8>> {
        if self.channels != 1 {
            return None;
        }
        Some(match &self.samples {
            Samples::U8(data) => data.clone(),
            Samples::U16(data) => data.iter().map(|s| (*s >> 8) as u8).collect(),
        })
    }
}

fn expand_u8(data: &[u8], channels: u8, out: &mut [u8]) {
    match channels {
        1 => {
            for (src, dst) in data.iter().zip(out.chunks_exact_mut(4)) {
                dst[0] = *src;
                dst[1] = *src;
                dst[2] = *src;
                dst[3] = 255;
            }
        }
        2 => {
            for (src, dst) in data.chunks_exact(2).zip(out.chunks_exact_mut(4)) {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = src[1];
            }
        }
        3 => {
            for (src, dst) in data.chunks_exact(3).zip(out.chunks_exact_mut(4)) {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
            }
        }
        4 => out.copy_from_slice(data),
        _ => {}
    }
}

pub fn zero_transparent_rgba(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        if px[3] == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        }
    }
}

#[derive(Clone, Debug)]
pub struct EncodeJob {
    pub target: Option<ImageFormat>,
    pub lossless: bool,
    pub effort: u8,
    pub tiff_compression: TiffMethod,
    pub min_quality: u8,
    pub max_quality: u8,
    pub quality_set: bool,
    pub colors: u32,
    pub speed: u8,
    pub posterize: u8,
    pub floyd: f32,
    pub strip: bool,
    pub last_index_transparent: bool,
    pub map_png: Option<Vec<u8>>,
}

pub struct Encoded {
    pub bytes: Vec<u8>,
    pub format: ImageFormat,
    pub quality: Option<u8>,
}

pub fn detect_format(data: &[u8]) -> Option<ImageFormat> {
    if data.len() >= 8 && data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageFormat::Png);
    }
    if data.len() >= 3 && data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageFormat::Jpeg);
    }
    if data.len() >= 4 && (data.starts_with(b"II*\0") || data.starts_with(b"MM\0*")) {
        return Some(ImageFormat::Tiff);
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if data.len() >= 18 && looks_like_tga(data) {
        return Some(ImageFormat::Tga);
    }
    None
}

fn looks_like_tga(data: &[u8]) -> bool {
    if data.len() >= 26 && data[data.len() - 18..].starts_with(b"TRUEVISION-XFILE.") {
        return true;
    }
    let image_type = data[2];
    if !matches!(image_type, 1 | 2 | 3 | 9 | 10 | 11) {
        return false;
    }
    let width = u16::from_le_bytes([data[12], data[13]]);
    let height = u16::from_le_bytes([data[14], data[15]]);
    let depth = data[16];
    width > 0 && height > 0 && matches!(depth, 8 | 15 | 16 | 24 | 32)
}

pub fn transcode(input: &[u8], hint: Option<ImageFormat>, job: &EncodeJob) -> Result<Encoded, CodecError> {
    let source = detect_format(input).or(hint).ok_or_else(|| {
        CodecError::Read("unrecognized image format (expected png, jpeg, tga, tiff, or webp)".into())
    })?;
    let target = job.target.unwrap_or(source);

    if job.lossless && source == ImageFormat::Png && target == ImageFormat::Png {
        let bytes = png::optimize_bytes(input, job.effort, job.strip)?;
        return Ok(Encoded { bytes, format: target, quality: None });
    }
    if job.lossless && source == ImageFormat::Jpeg && target == ImageFormat::Jpeg {
        let bytes = jpeg::optimize_coefficients(input, job.strip, job.effort)?;
        return Ok(Encoded { bytes, format: target, quality: None });
    }
    if job.lossless && target == ImageFormat::Jpeg {
        return Err(CodecError::Unsupported(
            "pixel-lossless JPEG output needs a JPEG input; DCT coefficients cannot be invented from other formats".into(),
        ));
    }

    let mut image = decode(input, source)?;
    if job.lossless && image.bit_depth() > 8 && !matches!(target, ImageFormat::Png | ImageFormat::Tiff) {
        return Err(CodecError::Unsupported(format!(
            "16-bit data cannot be stored losslessly in {}",
            target.extension()
        )));
    }
    if !job.lossless {
        if let Some(icc) = image.icc.clone() {
            if image.bit_depth() == 8 {
                if let Samples::U8(samples) = &mut image.samples {
                    if color::to_srgb(samples, image.channels, &icc) {
                        image.icc = None;
                    }
                }
            }
        }
    }

    let (bytes, quality) = match target {
        ImageFormat::Png => png::encode(&image, job)?,
        ImageFormat::Jpeg => (jpeg::encode(&image, job)?, None),
        ImageFormat::Tga => (tga::encode(&image, job)?, None),
        ImageFormat::Tiff => (tiff::encode(&image, job)?, None),
        ImageFormat::Webp => (webp::encode(&image, job)?, None),
    };
    Ok(Encoded { bytes, format: target, quality })
}

pub fn decode(input: &[u8], format: ImageFormat) -> Result<DecodedImage, CodecError> {
    match format {
        ImageFormat::Png => png::decode(input),
        ImageFormat::Jpeg => jpeg::decode(input),
        ImageFormat::Tga => tga::decode(input),
        ImageFormat::Tiff => tiff::decode(input),
        ImageFormat::Webp => webp::decode(input),
    }
}

pub fn effort_from_speed(speed: u8) -> u8 {
    match speed {
        0 | 1 => 6,
        2 => 5,
        3 => 4,
        4 | 5 => 3,
        6 | 7 => 2,
        _ => 1,
    }
}

pub fn parse_effort(text: &str) -> Option<u8> {
    match text.trim().to_ascii_lowercase().as_str() {
        "max" => Some(6),
        other => other.parse::<u8>().ok().filter(|n| (1..=6).contains(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn gradient(width: u32, height: u32, alpha: u8) -> DecodedImage {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                data.extend_from_slice(&[
                    (x * 255 / width.max(1)) as u8,
                    (y * 255 / height.max(1)) as u8,
                    ((x + y) / 2) as u8,
                    alpha,
                ]);
            }
        }
        DecodedImage {
            width,
            height,
            channels: 4,
            samples: Samples::U8(data),
            icc: None,
            exif: None,
            source: ImageFormat::Png,
        }
    }

    fn job(lossless: bool, target: ImageFormat) -> EncodeJob {
        EncodeJob {
            target: Some(target),
            lossless,
            effort: 3,
            tiff_compression: TiffMethod::Deflate,
            min_quality: 0,
            max_quality: 80,
            quality_set: true,
            colors: 0,
            speed: 4,
            posterize: 0,
            floyd: 1.0,
            strip: true,
            last_index_transparent: false,
            map_png: None,
        }
    }

    #[test]
    fn png_lossless_roundtrip_keeps_opaque_pixels() {
        let image = gradient(24, 24, 255);
        let (bytes, _) = png::encode(&image, &job(true, ImageFormat::Png)).unwrap();
        let back = png::decode(&bytes).unwrap();
        assert_eq!(back.to_rgba8(), image.to_rgba8());
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn png_lossy_is_smaller_than_truecolor() {
        // Smooth gradients compress extremely well as filtered truecolor.
        // A noisy image is the case where palette quantization should win.
        let mut image = gradient(64, 64, 255);
        if let Samples::U8(data) = &mut image.samples {
            let mut state = 0x1234_5678u32;
            for px in data.chunks_exact_mut(4) {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                px[0] = (state >> 16) as u8;
                px[1] = (state >> 8) as u8;
                px[2] = state as u8;
            }
        }
        let (lossy, quality) = png::encode(&image, &job(false, ImageFormat::Png)).unwrap();
        let (lossless, _) = png::encode(&image, &job(true, ImageFormat::Png)).unwrap();
        assert!(quality.unwrap() > 0);
        assert!(lossy.len() < lossless.len());
    }

    #[test]
    fn tga_lossless_roundtrip_and_clears_invisible_rgb() {
        let mut image = gradient(16, 8, 255);
        if let Samples::U8(data) = &mut image.samples {
            data[0] = 9;
            data[1] = 8;
            data[2] = 7;
            data[3] = 0;
        }
        let bytes = tga::encode(&image, &job(true, ImageFormat::Tga)).unwrap();
        let back = tga::decode(&bytes).unwrap();
        let pixels = back.to_rgba8();
        assert_eq!(&pixels[0..4], &[0, 0, 0, 0]);
        assert_eq!(&pixels[4..], &image.to_rgba8()[4..]);
        assert!(bytes.len() <= 18 + 16 * 8 * 4);

        let mut solid = gradient(32, 16, 255);
        if let Samples::U8(data) = &mut solid.samples {
            for px in data.chunks_exact_mut(4) {
                px.copy_from_slice(&[10, 20, 30, 255]);
            }
        }
        let packed = tga::encode(&solid, &job(true, ImageFormat::Tga)).unwrap();
        assert!(packed.len() < solid.to_rgba8().len());
    }

    #[test]
    fn tiff_lossless_roundtrip_8_and_16() {
        let image = gradient(20, 12, 255);
        let bytes = tiff::encode(&image, &job(true, ImageFormat::Tiff)).unwrap();
        let back = tiff::decode(&bytes).unwrap();
        assert_eq!(back.to_rgba8(), image.to_rgba8());

        let mut wide = Vec::new();
        for y in 0..8u16 {
            for x in 0..8u16 {
                wide.extend_from_slice(&[x * 1000, y * 2000, 40000]);
            }
        }
        let image16 = DecodedImage {
            width: 8,
            height: 8,
            channels: 3,
            samples: Samples::U16(wide.clone()),
            icc: None,
            exif: None,
            source: ImageFormat::Tiff,
        };
        let bytes = tiff::encode(&image16, &job(true, ImageFormat::Tiff)).unwrap();
        let back = tiff::decode(&bytes).unwrap();
        match back.samples {
            Samples::U16(values) => assert_eq!(values, wide),
            Samples::U8(_) => panic!("16-bit tiff was reduced"),
        }
    }

    #[test]
    fn tiff_zstd_and_palette_roundtrip() {
        let image = gradient(18, 10, 255);
        let mut zstd_job = job(true, ImageFormat::Tiff);
        zstd_job.tiff_compression = TiffMethod::Zstd;
        let bytes = tiff::encode(&image, &zstd_job).unwrap();
        let back = tiff::decode(&bytes).unwrap();
        assert_eq!(back.to_rgba8(), image.to_rgba8());

        let larger = gradient(80, 60, 255);
        let mut lossy = job(false, ImageFormat::Tiff);
        lossy.max_quality = 70;
        let bytes = tiff::encode(&larger, &lossy).unwrap();
        let back = tiff::decode(&bytes).unwrap();
        assert_eq!(back.width, larger.width);
        assert_eq!(back.pixel_count(), larger.pixel_count());
        assert!(bytes.len() < larger.to_rgba8().len());
    }

    #[test]
    fn jpeg_coefficient_rewrite_preserves_pixels() {
        let image = gradient(32, 24, 255);
        let mut lossy = job(false, ImageFormat::Jpeg);
        lossy.max_quality = 55;
        lossy.effort = 2;
        let original = jpeg::encode(&image, &lossy).unwrap();
        let rewritten = jpeg::optimize_coefficients(&original, true, 4).unwrap();
        assert_eq!(rewritten[0], 0xFF);
        assert_eq!(rewritten[1], 0xD8);
        let left = jpeg::decode(&original).unwrap().to_rgb8();
        let right = jpeg::decode(&rewritten).unwrap().to_rgb8();
        assert_eq!(left, right);
    }

    #[test]
    fn webp_lossless_roundtrip() {
        let image = gradient(17, 13, 255);
        let bytes = webp::encode(&image, &job(true, ImageFormat::Webp)).unwrap();
        assert!(bytes.len() >= 12 && &bytes[8..12] == b"WEBP");
        let back = webp::decode(&bytes).unwrap();
        assert_eq!(back.to_rgba8(), image.to_rgba8());
    }

    #[test]
    fn compression_benchmark_report() {
        let image = gradient(64, 48, 255);
        let mut rows = Vec::new();
        let cases = [
            ("png-lossless", true, ImageFormat::Png, TiffMethod::Deflate),
            ("png-lossy", false, ImageFormat::Png, TiffMethod::Deflate),
            ("jpeg-mozjpeg", false, ImageFormat::Jpeg, TiffMethod::Deflate),
            ("tga-rle", true, ImageFormat::Tga, TiffMethod::Deflate),
            ("tiff-deflate", true, ImageFormat::Tiff, TiffMethod::Deflate),
            ("tiff-zstd", true, ImageFormat::Tiff, TiffMethod::Zstd),
            ("webp-lossless", true, ImageFormat::Webp, TiffMethod::Deflate),
        ];
        let raw = image.to_rgba8().len();
        for (name, lossless, format, tiff_method) in cases {
            let mut settings = job(lossless, format);
            settings.tiff_compression = tiff_method;
            settings.effort = if name == "png-lossless" { 4 } else { 3 };
            let started = Instant::now();
            let bytes = match format {
                ImageFormat::Png => png::encode(&image, &settings).unwrap().0,
                ImageFormat::Jpeg => jpeg::encode(&image, &settings).unwrap(),
                ImageFormat::Tga => tga::encode(&image, &settings).unwrap(),
                ImageFormat::Tiff => tiff::encode(&image, &settings).unwrap(),
                ImageFormat::Webp => webp::encode(&image, &settings).unwrap(),
            };
            let elapsed = started.elapsed();
            rows.push(format!(
                "{name:16} {:>8} bytes  {:>5.1}% of raw  {:>6.1} ms",
                bytes.len(),
                bytes.len() as f64 * 100.0 / raw as f64,
                elapsed.as_secs_f64() * 1000.0
            ));
            assert!(bytes.len() < raw, "{name} did not beat raw RGBA");
        }
        let report = format!("raw RGBA {raw} bytes\n{}\n", rows.join("\n"));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/multiformat-bench.txt");
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        std::fs::write(&path, &report).unwrap();
        println!("{report}");
    }
}
