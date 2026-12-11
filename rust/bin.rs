/*
** © 2019 by Kornel Lesiński.
**
** See COPYRIGHT file for license.
*/

extern crate libpng_sys;

#[cfg(feature = "cocoa")]
pub mod rwpng_cocoa;

#[cfg(feature = "lcms2")]
extern crate lcms2_sys;
use imagequant_sys::liq_error::LIQ_OK;
use imagequant_sys::*;
use libc::FILE;
use crate::ffi::pngquant_internal_print_config;
use std::os::raw::{c_uint, c_char};

use std::ptr;
use std::io;
use std::ffi::{CString, CStr};

mod codec;
mod ffi;
mod pipeline;
use crate::ffi::*;
use crate::ffi::pngquant_error::*;

fn unwrap_ptr(opt: Option<&CString>) -> *const c_char {
    opt.map_or(ptr::null(), |c| c.as_ptr())
}

fn print_full_version(fd: &mut dyn io::Write, c_fd: *mut FILE) {
    let _ = writeln!(fd, "pngquant, {} (Rust), by Kornel Lesinski, Greg Roelofs.", env!("CARGO_PKG_VERSION"));
    let _ = fd.flush();
    unsafe{pngquant_internal_print_config(c_fd);}
    let _ = writeln!(fd);
}

fn print_usage(fd: &mut dyn io::Write) {
    let _ = writeln!(fd, "{}", unsafe { CStr::from_ptr(PNGQUANT_USAGE) }.to_str().unwrap());
}

/**
 *   N = automatic quality, uses limit unless force is set (N-N or 0-N)
 *  -N = no better than N (same as 0-N)
 * N-M = no worse than N, no better than M
 * N-  = no worse than N, perfect if possible (same as N-100)
 *
 * where N,M are numbers between 0 (lousy) and 100 (perfect)
 */
fn rewrite_obsolete_options(args: &mut [String]) {
    const REPLACEMENTS: &[(&str, &str)] = &[
        ("-fs", "--floyd=1"),
        ("-nofs", "--ordered"),
        ("-floyd", "--floyd=1"),
        ("-nofloyd", "--ordered"),
        ("-ordered", "--ordered"),
        ("-force", "--force"),
        ("-noforce", "--no-force"),
        ("-verbose", "--verbose"),
        ("-quiet", "--quiet"),
        ("-noverbose", "--quiet"),
        ("-noquiet", "--verbose"),
        ("-help", "--help"),
        ("-version", "--version"),
        ("-ext", "--ext"),
        ("-speed", "--speed"),
    ];
    for arg in args.iter_mut() {
        if arg.starts_with("--") {
            break;
        }
        if let Some((_, replacement)) = REPLACEMENTS.iter().find(|(old, _)| old == arg) {
            eprintln!("  warning: option '{arg}' has been replaced with '{replacement}'.");
            *arg = (*replacement).to_owned();
        }
    }
}

fn parse_quality(quality: &str) -> Option<(u8, u8)> {
    let mut parts = quality.splitn(2, '-');
    let left = parts.next().unwrap();
    let right = parts.next();

    Some(match (left, right) {
        // quality="%d-"
        (t, Some("")) => {
            (t.parse().ok()?, 100)
        },
        // quality="-%d"
        ("", Some(t)) => {
            (0, t.parse().ok()?)
        },
        // quality="%d"
        (t, None) => {
            let target = t.parse().ok()?;
            ((u16::from(target)*9/10) as u8, target)
        },
        // quality="%d-%d"
        (l, Some(t)) => {
            (l.parse().ok()?, t.parse().ok()?)
        },
    })
}

unsafe extern "C" fn log_callback(_a: &liq_attr, msg: *const c_char, _user: AnySyncSendPtr) {
    println!("{}", CStr::from_ptr(msg).to_str().unwrap());
}

fn main() {
    std::process::exit(run() as _);
}

fn run() -> ffi::pngquant_error {
    let mut opts = getopts::Options::new();

    opts.optflag("v", "verbose", "");
    opts.optflag("h", "help", "");
    opts.optflag("q", "quiet", "");
    opts.optflag("f", "force", "");
    opts.optflag("", "no-force", "");
    opts.optflag("", "ordered", "");
    opts.optflag("", "nofs", "");
    opts.optflag("", "iebug", "");
    opts.optflag("", "transbug", "");
    opts.optflag("", "skip-if-larger", "");
    opts.optflag("", "strip", "");
    opts.optflag("V", "version", "");
    opts.optflagopt("", "floyd", "0.0-1.0", "");
    opts.optopt("", "ext", "extension", "");
    opts.optopt("o", "output", "file", "");
    opts.optopt("s", "speed", "4", "");
    opts.optopt("Q", "quality", "0-100", "");
    opts.optopt("", "posterize", "0", "");
    opts.optopt("", "map", "png", "");
    opts.optopt("", "colors", "0", "");
    opts.optopt("", "format", "auto", "");
    opts.optflag("", "lossless", "");
    opts.optopt("", "effort", "1-6|max", "");
    opts.optopt("", "tiff-compression", "deflate", "");

    let mut args: Vec<_> = wild::args().skip(1).collect();
    rewrite_obsolete_options(&mut args);
    let has_some_explicit_args = !args.is_empty();
    let mut m = match opts.parse(args) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("{err}");
            print_usage(&mut io::stderr());
            return MISSING_ARGUMENT;
        },
    };

    let posterize = m.opt_str("posterize").and_then(|p| p.parse().ok()).unwrap_or(0);
    let floyd = m.opt_str("floyd").and_then(|p| p.parse().ok()).unwrap_or(1.);

    let quality = m.opt_str("quality");
    let extension_string = m.opt_str("ext");
    let extension = extension_string.as_deref().and_then(|s| CString::new(s).ok());
    let map_string = m.opt_str("map");
    let map_file = map_string.as_deref().and_then(|s| CString::new(s).ok());
    let speed_string = m.opt_str("speed");
    let format_string = m.opt_str("format");
    let lossless = m.opt_present("lossless");
    let effort_string = m.opt_str("effort");
    let tiff_string = m.opt_str("tiff-compression");

    let colors = if let Some(c) = m.opt_str("colors").as_ref().or(m.free.first()).and_then(|s| s.parse().ok()) {
        if !m.opt_present("colors") {
            m.free.remove(0);
            if m.free.is_empty() {
                m.free.push("-".to_owned()); // stdin default
            }
        }
        c
    } else {0};
    let using_stdin = m.free.len() == 1 && Some("-") == m.free.get(0).map(|s| s.as_str());
    let mut using_stdout = using_stdin;
    let mut output_string = None;
    let output_file_path = m.opt_str("o").and_then(|s| {
        if s == "-" {
            using_stdout = true;
            None
        } else {
            using_stdout = false;
            output_string = Some(s.clone());
            CString::new(s).ok()
        }
    });

    let mut file_strings = Vec::new();
    let mut files = Vec::new();
    for path in m.free.drain(..) {
        if let Ok(c_path) = CString::new(path.as_str()) {
            file_strings.push(path);
            files.push(c_path);
        }
    }
    let file_ptrs: Vec<_> = files.iter().map(|s| s.as_ptr()).collect();

    let mut options = pngquant_options {
        quality: ptr::null_mut(), // handled in Rust now
        extension: unwrap_ptr(extension.as_ref()),
        output_file_path: unwrap_ptr(output_file_path.as_ref()),
        map_file: unwrap_ptr(map_file.as_ref()),
        files: file_ptrs.as_ptr(),
        num_files: file_ptrs.len() as c_uint,
        using_stdin,
        using_stdout,
        missing_arguments: !has_some_explicit_args,
        colors,
        speed: 0, // handled in Rust
        posterize,
        floyd,
        force: m.opt_present("force") && !m.opt_present("no-force"),
        skip_if_larger: m.opt_present("skip-if-larger"),
        strip: m.opt_present("strip"),
        iebug: false,
        last_index_transparent: false, // handled in Rust
        print_help: m.opt_present("h"),
        print_version: m.opt_present("V"),
        verbose: m.opt_present("v"),

        fixed_palette_image: ptr::null_mut(),
        log_callback: None,
        log_callback_user_info: ptr::null_mut(),
        fast_compression: false,
        min_quality_limit: false,
    };

    if m.opt_present("nofs") || m.opt_present("ordered") {
        options.floyd = 0.;
    }

    if options.print_version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return SUCCESS;
    }

    if options.missing_arguments {
        print_full_version(&mut io::stderr(), unsafe { pngquant_c_stderr() });
        print_usage(&mut io::stderr());
        return MISSING_ARGUMENT;
    }

    if options.print_help {
        print_full_version(&mut io::stdout(), unsafe { pngquant_c_stdout() });
        print_usage(&mut io::stdout());
        return SUCCESS;
    }

    let mut liq = liq_attr_create().unwrap();
    let liq = &mut *liq;

    if options.verbose {
        unsafe { liq_set_log_callback(liq, Some(log_callback), Default::default()); }
        options.log_callback = Some(log_callback);
    }

    if m.opt_present("transbug") {
        liq_set_last_index_transparent(liq, i32::from(true));
    }

    if let Some(speed) = speed_string.as_ref() {
        let set_ok = speed.parse().ok()
            .filter(|&s: &u8| (1..=11).contains(&s))
            .map_or(false, |mut speed| {
                if speed >= 10 {
                    options.fast_compression = true;
                    if speed == 11 {
                        speed = 10;
                        options.floyd = 0.0;
                    }
                }
                LIQ_OK == liq_set_speed(liq, speed.into())
            });
        if !set_ok {
            eprintln!("Speed should be between 1 (slow) and 11 (fast).");
            return INVALID_ARGUMENT;
        }
    }

    if let Some(q) = quality.as_ref() {
        if let Some((limit, target)) = parse_quality(q) {
            options.min_quality_limit = limit > 0;
            if LIQ_OK != liq_set_quality(liq, limit.into(), target.into()) {
                eprintln!("Quality value(s) must be numbers in range 0-100.");
                return INVALID_ARGUMENT;
            }
        } else {
            eprintln!("Quality should be in format min-max where min and max are numbers in range 0-100.");
            return INVALID_ARGUMENT;
        }
    }

    if options.colors > 0 && LIQ_OK != liq_set_max_colors(liq, options.colors as _) {
        eprintln!("Number of colors must be between 2 and 256.");
        return INVALID_ARGUMENT;
    }

    if options.posterize > 0 && LIQ_OK != liq_set_min_posterization(liq, options.posterize as _) {
        eprintln!("Posterization should be number of bits in range 0-4.");
        return INVALID_ARGUMENT;
    }

    if !options.extension.is_null() && !options.output_file_path.is_null() {
        eprintln!("--ext and --output options can't be used at the same time\n");
        return INVALID_ARGUMENT;
    }

    // new filename extension depends on options used. Typically basename-fs8.png
    if options.extension.is_null() {
        options.extension = if options.floyd > 0. { b"-fs8.png\0" } else { b"-or8.png\0" }.as_ptr().cast();
    }

    if !options.output_file_path.is_null() && options.num_files != 1 {
        eprintln!("  error: Only one input file is allowed when --output is used. This error also happens when filenames with spaces are not in quotes.");
        return INVALID_ARGUMENT;
    }

    if options.using_stdout && !options.using_stdin && options.num_files != 1 {
        eprintln!("  error: Only one input file is allowed when using the special output path \"-\" to write to stdout. This error also happens when filenames with spaces are not in quotes.");
        return INVALID_ARGUMENT;
    }

    if options.num_files == 0 && !options.using_stdin {
        eprintln!("No input files specified.");
        if options.verbose {
            print_full_version(&mut io::stdout(), unsafe { pngquant_c_stdout() });
        }
        print_usage(&mut io::stderr());
        return MISSING_ARGUMENT;
    }

    let format = if let Some(text) = format_string.as_deref() {
        match codec::ImageFormat::parse_setting(text) {
            Ok(format) => format,
            Err(()) => {
                eprintln!("Format must be auto, png, jpg, tga, tif, or webp.");
                return INVALID_ARGUMENT;
            }
        }
    } else {
        None
    };
    let effort = if let Some(text) = effort_string.as_deref() {
        match codec::parse_effort(text) {
            Some(level) => Some(level),
            None => {
                eprintln!("Effort must be 1-6 or max.");
                return INVALID_ARGUMENT;
            }
        }
    } else {
        None
    };
    let tiff_compression = if let Some(text) = tiff_string.as_deref() {
        match codec::TiffMethod::parse(text) {
            Some(method) => Some(method),
            None => {
                eprintln!("TIFF compression must be deflate, zstd, lzw, packbits, or jpeg.");
                return INVALID_ARGUMENT;
            }
        }
    } else {
        None
    };
    let (min_quality, max_quality) = quality
        .as_deref()
        .and_then(parse_quality)
        .unwrap_or((0, 100));

    if pipeline::needs_rust_pipeline(
        format_string.is_some(),
        lossless,
        effort.is_some(),
        tiff_compression.is_some(),
        &file_strings,
        using_stdin,
    ) {
        let speed = speed_string
            .as_deref()
            .and_then(|text| text.parse::<u8>().ok())
            .unwrap_or(4)
            .clamp(1, 10);
        return pipeline::execute(&pipeline::RunOptions {
            files: file_strings,
            using_stdin,
            using_stdout,
            output_file: output_string,
            extension: extension_string,
            format,
            lossless,
            effort,
            tiff_compression,
            min_quality,
            max_quality,
            quality_set: quality.is_some(),
            colors,
            speed,
            posterize: posterize as u8,
            floyd: options.floyd,
            force: options.force,
            skip_if_larger: options.skip_if_larger,
            strip: options.strip,
            last_index_transparent: m.opt_present("transbug"),
            verbose: options.verbose,
            map_file: map_string,
        });
    }

    unsafe {pngquant_main_internal(&mut options, liq)}
}
