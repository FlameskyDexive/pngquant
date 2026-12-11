//! File dispatch for every format other than classic PNG quantization.
//!
//! File-level work runs on OS threads. libimagequant and oxipng already use the
//! global Rayon pool, so nesting this loop on that same pool can stall.

use crate::codec::{
    self, effort_from_speed, CodecError, EncodeJob, ImageFormat, TiffMethod,
};
use crate::ffi::pngquant_error;
use crate::ffi::pngquant_error::*;
use rayon::current_num_threads;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub struct RunOptions {
    pub files: Vec<String>,
    pub using_stdin: bool,
    pub using_stdout: bool,
    pub output_file: Option<String>,
    pub extension: Option<String>,
    pub format: Option<ImageFormat>,
    pub lossless: bool,
    pub effort: Option<u8>,
    pub tiff_compression: Option<TiffMethod>,
    pub min_quality: u8,
    pub max_quality: u8,
    pub quality_set: bool,
    pub colors: u32,
    pub speed: u8,
    pub posterize: u8,
    pub floyd: f32,
    pub force: bool,
    pub skip_if_larger: bool,
    pub strip: bool,
    pub last_index_transparent: bool,
    pub verbose: bool,
    pub map_file: Option<String>,
}

pub fn needs_rust_pipeline(
    explicit_format: bool,
    lossless: bool,
    effort_set: bool,
    tiff_set: bool,
    files: &[String],
    using_stdin: bool,
) -> bool {
    if explicit_format || lossless || effort_set || tiff_set {
        return true;
    }
    if using_stdin {
        return false;
    }
    files.iter().any(|path| {
        ImageFormat::from_path(path)
            .map(|format| format != ImageFormat::Png)
            .unwrap_or(false)
    })
}

pub fn execute(options: &RunOptions) -> pngquant_error {
    let map_png = if let Some(path) = &options.map_file {
        match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                eprintln!("  error: unable to load {path}: {err}");
                return INVALID_ARGUMENT;
            }
        }
    } else {
        None
    };
    let effort = options.effort.unwrap_or_else(|| effort_from_speed(options.speed));
    let job = EncodeJob {
        target: options.format,
        lossless: options.lossless,
        effort,
        tiff_compression: options.tiff_compression.unwrap_or(TiffMethod::Deflate),
        min_quality: options.min_quality,
        max_quality: options.max_quality,
        quality_set: options.quality_set,
        colors: options.colors,
        speed: options.speed.clamp(1, 10),
        posterize: options.posterize,
        floyd: options.floyd,
        strip: options.strip,
        last_index_transparent: options.last_index_transparent,
        map_png,
    };

    if options.using_stdin {
        return match process_one(options, &job, None) {
            Ok(()) => SUCCESS,
            Err(code) => code,
        };
    }

    let results = map_parallel(&options.files, &|path| process_one(options, &job, Some(path)));
    let mut latest = SUCCESS;
    let mut errors = 0usize;
    let mut skipped = 0usize;
    for result in &results {
        if let Err(code) = result {
            latest = *code;
            if *code == TOO_LOW_QUALITY || *code == TOO_LARGE_FILE {
                skipped += 1;
            } else {
                errors += 1;
            }
        }
    }
    if options.verbose {
        let total = results.len();
        if errors > 0 {
            eprintln!("There were errors compressing {errors} file(s) out of {total}.");
        }
        if skipped > 0 {
            eprintln!("Skipped {skipped} file(s) out of {total}.");
        }
        if errors == 0 && skipped == 0 {
            eprintln!("Compressed {total} image(s).");
        }
    }
    latest
}

fn process_one(options: &RunOptions, job: &EncodeJob, path: Option<&str>) -> Result<(), pngquant_error> {
    let label = path.unwrap_or("stdin");
    if options.verbose {
        eprintln!("{label}:");
    }
    let input = if path.is_none() {
        let mut bytes = Vec::new();
        set_binary_stdio();
        io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|_| READ_ERROR)?;
        bytes
    } else {
        fs::read(path.unwrap()).map_err(|err| {
            eprintln!("  error: cannot read '{label}': {err}");
            READ_ERROR
        })?
    };
    let hint = path.and_then(ImageFormat::from_path);
    let source = codec::detect_format(&input).or(hint);
    let target = job.target.or(source).unwrap_or(ImageFormat::Png);
    let output_path = if options.using_stdout {
        None
    } else if let Some(path) = &options.output_file {
        Some(PathBuf::from(path))
    } else {
        Some(PathBuf::from(output_name(
            path.unwrap_or("image"),
            options.extension.as_deref(),
            job.target.is_some() || options.output_file.is_some(),
            job.lossless,
            options.floyd,
            target,
        )))
    };
    if let Some(dest) = &output_path {
        if dest.exists() && !options.force {
            eprintln!("  error: '{}' exists; not overwriting", dest.display());
            return Err(NOT_OVERWRITING_ERROR);
        }
    }

    let encoded = codec::transcode(&input, hint, job).map_err(|err| {
        report_codec_error(label, &err);
        map_codec_error(&err)
    })?;
    if skip_output(options.skip_if_larger, input.len(), encoded.bytes.len(), encoded.format, job.lossless, encoded.quality) {
        if options.verbose {
            eprintln!("  skipped, result is not smaller enough");
        }
        return Err(TOO_LARGE_FILE);
    }
    if options.verbose {
        eprintln!(
            "  writing {} ({} -> {} bytes)",
            encoded.format.extension(),
            input.len(),
            encoded.bytes.len()
        );
    }
    if let Some(dest) = output_path {
        atomic_write(&dest, &encoded.bytes).map_err(|err| {
            eprintln!("  error: cannot write '{}': {err}", dest.display());
            CANT_WRITE_ERROR
        })?;
    } else {
        set_binary_stdio();
        io::stdout().write_all(&encoded.bytes).map_err(|_| CANT_WRITE_ERROR)?;
    }
    Ok(())
}

fn skip_output(enabled: bool, input_len: usize, output_len: usize, format: ImageFormat, lossless: bool, quality: Option<u8>) -> bool {
    if !enabled || input_len == 0 {
        return false;
    }
    if format == ImageFormat::Png && !lossless {
        if let Some(quality) = quality {
            let quality = f64::from(quality) / 100.0;
            let expected = quality.powf(1.5);
            let factor = if expected < 0.5 { 0.5 } else { expected };
            let limit = ((input_len.saturating_sub(1)) as f64 * factor) as usize;
            return output_len > limit.max(1);
        }
    }
    output_len >= input_len
}

fn output_name(
    input: &str,
    extension: Option<&str>,
    explicit_target: bool,
    lossless: bool,
    floyd: f32,
    target: ImageFormat,
) -> String {
    if let Some(extension) = extension {
        return apply_suffix(input, extension);
    }
    if !explicit_target && target == ImageFormat::Png && !lossless {
        let suffix = if floyd > 0.0 { "-fs8.png" } else { "-or8.png" };
        return apply_suffix(input, suffix);
    }
    let stem = strip_extension(input);
    format!("{stem}-opt.{}", target.extension())
}

fn apply_suffix(filename: &str, newext: &str) -> String {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".png") {
        format!("{}{newext}", &filename[..filename.len() - 4])
    } else {
        format!("{filename}{newext}")
    }
}

fn strip_extension(filename: &str) -> &str {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let dir_len = filename.len() - name.len();
    match name.rfind('.') {
        Some(dot) if dot > 0 => &filename[..dir_len + dot],
        _ => filename,
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = temp_path(path);
    fs::write(&tmp, bytes)?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    if fs::rename(&tmp, path).is_err() {
        fs::copy(&tmp, path)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    PathBuf::from(name)
}

fn report_codec_error(label: &str, err: &CodecError) {
    match err {
        CodecError::Quality => eprintln!("  {label}: quality too low"),
        CodecError::TooLarge => eprintln!("  {label}: result is larger than allowed"),
        other => eprintln!("  error: {label}: {other}"),
    }
}

fn map_codec_error(err: &CodecError) -> pngquant_error {
    match err {
        CodecError::Read(_) => READ_ERROR,
        CodecError::Write(_) => CANT_WRITE_ERROR,
        CodecError::Invalid(_) | CodecError::Unsupported(_) => INVALID_ARGUMENT,
        CodecError::Quality => TOO_LOW_QUALITY,
        CodecError::TooLarge => TOO_LARGE_FILE,
        CodecError::Memory => OUT_OF_MEMORY_ERROR,
    }
}

fn map_parallel<T, R, F>(items: &[T], function: &F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.len() <= 1 {
        return items.iter().map(function).collect();
    }
    let workers = current_num_threads().clamp(1, items.len());
    let next = Mutex::new(0usize);
    let slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    let slots = Mutex::new(slots);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = {
                    let mut cursor = next.lock().unwrap();
                    if *cursor >= items.len() {
                        return;
                    }
                    let index = *cursor;
                    *cursor += 1;
                    index
                };
                let value = function(&items[index]);
                slots.lock().unwrap()[index] = Some(value);
            });
        }
    });
    let mut slots = slots.into_inner().unwrap();
    slots.drain(..).map(|item| item.expect("worker stored a result")).collect()
}

fn set_binary_stdio() {
    #[cfg(windows)]
    unsafe {
        extern "C" {
            fn _setmode(fd: i32, mode: i32) -> i32;
        }
        _setmode(0, 0x8000);
        _setmode(1, 0x8000);
    }
}
