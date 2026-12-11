//! Convert embedded ICC profiles to sRGB when Little CMS is enabled.

#[cfg(feature = "lcms2")]
pub fn to_srgb(samples: &mut [u8], channels: u8, icc: &[u8]) -> bool {
    use lcms2_sys::{
        cmsCloseProfile, cmsCreateTransform, cmsCreate_sRGBProfile, cmsDeleteTransform, cmsDoTransform,
        cmsOpenProfileFromMem, Intent, PixelFormat, FLAGS_COPY_ALPHA,
    };

    if icc.is_empty() || samples.is_empty() || !matches!(channels, 1 | 3 | 4) {
        return false;
    }
    let pixels = samples.len() / channels as usize;
    if pixels == 0 || samples.len() != pixels * channels as usize {
        return false;
    }

    unsafe {
        let src = cmsOpenProfileFromMem(icc.as_ptr().cast(), icc.len() as u32);
        if src.is_null() {
            return false;
        }
        let dst = cmsCreate_sRGBProfile();
        if dst.is_null() {
            cmsCloseProfile(src);
            return false;
        }
        let (src_fmt, dst_fmt, flags) = match channels {
            1 => (PixelFormat::GRAY_8, PixelFormat::GRAY_8, 0),
            3 => (PixelFormat::RGB_8, PixelFormat::RGB_8, 0),
            _ => (PixelFormat::RGBA_8, PixelFormat::RGBA_8, FLAGS_COPY_ALPHA),
        };
        let transform = cmsCreateTransform(src, src_fmt, dst, dst_fmt, Intent::Perceptual, flags);
        if transform.is_null() {
            cmsCloseProfile(src);
            cmsCloseProfile(dst);
            return false;
        }
        cmsDoTransform(
            transform,
            samples.as_ptr().cast(),
            samples.as_mut_ptr().cast(),
            pixels as u32,
        );
        cmsDeleteTransform(transform);
        cmsCloseProfile(src);
        cmsCloseProfile(dst);
        true
    }
}

#[cfg(not(feature = "lcms2"))]
pub fn to_srgb(_samples: &mut [u8], _channels: u8, _icc: &[u8]) -> bool {
    false
}
