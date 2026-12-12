//! Text and QR code recognition. Text uses the OCR engine built into the OS
//! (Apple Vision on macOS, Windows.Media.Ocr on Windows), so it adds nothing to
//! the app size; Linux has none, so it runs Tesseract when it's installed. QR
//! codes use Vision on macOS and `rqrr` elsewhere.

use xcap::image::RgbaImage;

pub fn recognize(img: &RgbaImage) -> Result<String, String> {
    imp::recognize(img)
}

/// Loads the OS text model now, so the first real read is quick.
pub fn warm_up() {
    #[cfg(target_os = "macos")]
    if imp::in_helper() {
        return;
    }
    let _ = recognize(&RgbaImage::new(64, 32));
}

/// Runs the text helper and returns true when this process was launched as
/// one (macOS); the app then exits without starting.
#[cfg(target_os = "macos")]
pub use imp::helper_main;
#[cfg(not(target_os = "macos"))]
pub fn helper_main() -> bool {
    false
}

/// A recognized word and where it is, in image pixels (`x, y, w, h`).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Word {
    pub text: String,
    pub rect: [f64; 4],
    /// Words on the same line share this number.
    pub line: usize,
}

/// The words in the image, in reading order.
pub fn words(img: &RgbaImage) -> Result<Vec<Word>, String> {
    imp::words(img)
}

/// Byte ranges of the whitespace-separated words in `s`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn word_ranges(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in s.char_indices() {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(st)) => {
                out.push((st, i));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(st) = start {
        out.push((st, s.len()));
    }
    out
}

/// The payloads of the QR codes (and on macOS, other barcodes) in the image.
pub fn scan_codes(img: &RgbaImage) -> Result<Vec<String>, String> {
    imp::scan_codes(img)
}

#[cfg(not(target_os = "macos"))]
fn scan_qr(img: &RgbaImage) -> Result<Vec<String>, String> {
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(
        img.width() as usize,
        img.height() as usize,
        |x, y| {
            let [r, g, b, _] = img.get_pixel(x as u32, y as u32).0;
            ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8
        },
    );
    Ok(prepared
        .detect_grids()
        .into_iter()
        .filter_map(|grid| grid.decode().ok())
        .map(|(_, content)| content)
        .collect())
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_void, CStr};
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};

    use objc2::rc::{autoreleasepool, Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel};
    use objc2_core_foundation::CGRect;
    use objc2_foundation::NSRange;
    use serde::{de::DeserializeOwned, Serialize};
    use xcap::image::RgbaImage;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const c_void,
            size: usize,
            release: *const c_void,
        ) -> *mut c_void;
        fn CGImageCreate(
            width: usize,
            height: usize,
            bits_per_component: usize,
            bits_per_pixel: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
            provider: *mut c_void,
            decode: *const f64,
            should_interpolate: bool,
            intent: i32,
        ) -> *mut c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "Vision", kind = "framework")]
    extern "C" {}

    const ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const REQUEST_ACCURATE: isize = 0;
    /// On macOS 27 the default revision 3 accurate recognizer works only for the
    /// first request in a process (later ones, at any revision, fail with
    /// CRImageReaderError 1), and the app's warm-up is always that first one.
    const REVISION: usize = 2;

    fn class(name: &CStr) -> Result<&'static AnyClass, String> {
        AnyClass::get(name).ok_or_else(|| format!("{name:?} is unavailable"))
    }

    pub fn recognize(img: &RgbaImage) -> Result<String, String> {
        guarded(TEXT, img, text_here)
    }

    pub fn scan_codes(img: &RgbaImage) -> Result<Vec<String>, String> {
        with_cg_image(img, |cg_image| unsafe { run_barcodes(cg_image) })
    }

    pub fn words(img: &RgbaImage) -> Result<Vec<super::Word>, String> {
        guarded(WORDS, img, words_here)
    }

    fn text_here(img: &RgbaImage) -> Result<String, String> {
        with_cg_image(img, |cg_image| unsafe { run_vision(cg_image) })
    }

    fn words_here(img: &RgbaImage) -> Result<Vec<super::Word>, String> {
        let size = (img.width() as f64, img.height() as f64);
        with_cg_image(img, |cg_image| unsafe { run_words(cg_image, size) })
    }

    const HELPER_FLAG: &str = "--ocr-helper";
    const TEXT: &str = "text";
    const WORDS: &str = "words";

    /// Set once text recognition fails in this process even on the CPU. On
    /// macOS 27 a long-running process can lose the text model for good: every
    /// request then fails with E5RT error 13 (CRImageReaderError 1), on the
    /// CPU too, while a new process reads the same image fine. From then on
    /// each read runs in a short-lived helper process.
    static IN_HELPER: AtomicBool = AtomicBool::new(false);

    pub fn in_helper() -> bool {
        IN_HELPER.load(Ordering::Relaxed)
    }

    /// Reads `img` in this process, or in a helper once that has failed here.
    fn guarded<T: Default + Serialize + DeserializeOwned>(
        mode: &str,
        img: &RgbaImage,
        here: fn(&RgbaImage) -> Result<T, String>,
    ) -> Result<T, String> {
        // Vision rejects images of 2 pixels or less in either dimension; they
        // hold no text, and the failure must not count against the process.
        if img.width() <= 2 || img.height() <= 2 {
            return Ok(T::default());
        }
        if !in_helper() {
            match here(img) {
                Ok(v) => return Ok(v),
                Err(e) => eprintln!("text recognition failed ({e}); using a helper process"),
            }
            IN_HELPER.store(true, Ordering::Relaxed);
        }
        in_new_process(mode, img)
    }

    /// Runs `mode` on `img` in a new process of this app: the image goes in
    /// as raw RGBA on stdin, the result comes back as JSON on stdout.
    fn in_new_process<T: DeserializeOwned>(mode: &str, img: &RgbaImage) -> Result<T, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .args([
                HELPER_FLAG,
                mode,
                &img.width().to_string(),
                &img.height().to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("could not start the text helper: {e}"))?;
        // The helper reads all of stdin before it writes, so this can't deadlock.
        let wrote = child.stdin.take().map(|mut s| s.write_all(img.as_raw()));
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if let Some(Err(e)) = wrote {
            return Err(format!("text helper failed: {e}"));
        }
        serde_json::from_slice::<Result<T, String>>(&out.stdout)
            .map_err(|_| format!("text helper failed ({})", out.status))?
    }

    /// The helper side of `in_new_process`. Returns false when this process
    /// was not launched as a helper.
    pub fn helper_main() -> bool {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().map(String::as_str) != Some(HELPER_FLAG) {
            return false;
        }
        let img = || -> Result<RgbaImage, String> {
            let size = |i: usize| args.get(i).and_then(|v| v.parse::<u32>().ok());
            let (w, h) = size(2).zip(size(3)).ok_or("bad helper arguments")?;
            let mut raw = Vec::new();
            std::io::stdin()
                .read_to_end(&mut raw)
                .map_err(|e| e.to_string())?;
            RgbaImage::from_raw(w, h, raw).ok_or_else(|| "bad image".into())
        };
        let reply = match args.get(1).map(String::as_str) {
            Some(TEXT) => serde_json::to_vec(&img().and_then(|i| text_here(&i))),
            Some(WORDS) => serde_json::to_vec(&img().and_then(|i| words_here(&i))),
            _ => serde_json::to_vec(&Err::<(), _>("bad helper mode")),
        };
        if let Ok(bytes) = reply {
            let _ = std::io::stdout().write_all(&bytes);
        }
        true
    }

    fn with_cg_image<T>(
        img: &RgbaImage,
        f: impl FnOnce(*mut c_void) -> Result<T, String>,
    ) -> Result<T, String> {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let raw = img.as_raw();
        unsafe {
            // `raw` outlives the CGImage: both are released before this returns.
            let space = CGColorSpaceCreateDeviceRGB();
            let provider = CGDataProviderCreateWithData(
                std::ptr::null_mut(),
                raw.as_ptr().cast(),
                raw.len(),
                std::ptr::null(),
            );
            let cg_image = CGImageCreate(
                w,
                h,
                8,
                32,
                w * 4,
                space,
                ALPHA_PREMULTIPLIED_LAST,
                provider,
                std::ptr::null(),
                false,
                0,
            );
            let result = if cg_image.is_null() {
                Err("could not create image".into())
            } else {
                autoreleasepool(|_| f(cg_image))
            };
            for cf in [cg_image, provider, space] {
                if !cf.is_null() {
                    CFRelease(cf);
                }
            }
            result
        }
    }

    /// The message of an `NSError`, or a generic one if there is none.
    unsafe fn describe(error: *mut AnyObject) -> String {
        if error.is_null() {
            return "text recognition failed".into();
        }
        let message: *mut AnyObject = msg_send![error, localizedDescription];
        to_string(message).unwrap_or_else(|| "text recognition failed".into())
    }

    unsafe fn text_request() -> Result<Retained<AnyObject>, String> {
        let request: Retained<AnyObject> = msg_send![class(c"VNRecognizeTextRequest")?, new];
        let _: () = msg_send![&*request, setRevision: REVISION];
        let _: () = msg_send![&*request, setRecognitionLevel: REQUEST_ACCURATE];
        let _: () = msg_send![&*request, setUsesLanguageCorrection: true];
        let auto_language: Bool =
            msg_send![&*request, respondsToSelector: sel!(setAutomaticallyDetectsLanguage:)];
        if auto_language.as_bool() {
            let _: () = msg_send![&*request, setAutomaticallyDetectsLanguage: true];
        }
        Ok(request)
    }

    static ON_CPU: AtomicBool = AtomicBool::new(false);

    /// Runs a text request, moving to the CPU for good once it fails: after
    /// some system events the Neural Engine stops running the text model for
    /// the rest of the process (E5RT error 13, so CRImageReaderError 1).
    /// Returns the request too, as it owns the observations.
    unsafe fn perform_text(
        cg_image: *mut c_void,
    ) -> Result<(Retained<AnyObject>, Vec<*mut AnyObject>), String> {
        if !ON_CPU.load(Ordering::Relaxed) {
            let request = text_request()?;
            match perform(cg_image, &request) {
                Ok(observations) => return Ok((request, observations)),
                Err(e) => eprintln!("text recognition failed ({e}); retrying on the CPU"),
            }
            ON_CPU.store(true, Ordering::Relaxed);
        }
        let request = text_request()?;
        use_cpu(&request)?;
        let observations = perform(cg_image, &request)?;
        Ok((request, observations))
    }

    /// Sends every stage of the request to the CPU.
    unsafe fn use_cpu(request: &AnyObject) -> Result<(), String> {
        let modern: Bool = msg_send![
            request,
            respondsToSelector: sel!(supportedComputeStageDevicesAndReturnError:)
        ];
        if !modern.as_bool() {
            let _: () = msg_send![request, setUsesCPUOnly: true];
            return Ok(());
        }
        let cpu = class(c"MLCPUComputeDevice")?;
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let stages: *mut AnyObject =
            msg_send![request, supportedComputeStageDevicesAndReturnError: &mut error];
        if stages.is_null() {
            return Err(describe(error));
        }
        let keys: *mut AnyObject = msg_send![stages, allKeys];
        let count: usize = msg_send![keys, count];
        for i in 0..count {
            let stage: *mut AnyObject = msg_send![keys, objectAtIndex: i];
            let devices: *mut AnyObject = msg_send![stages, objectForKey: stage];
            let n: usize = msg_send![devices, count];
            for j in 0..n {
                let device: *mut AnyObject = msg_send![devices, objectAtIndex: j];
                let is_cpu: Bool = msg_send![device, isKindOfClass: cpu];
                if is_cpu.as_bool() {
                    let _: () =
                        msg_send![request, setComputeDevice: device, forComputeStage: stage];
                    break;
                }
            }
        }
        Ok(())
    }

    unsafe fn run_vision(cg_image: *mut c_void) -> Result<String, String> {
        let (_request, observations) = perform_text(cg_image)?;
        let mut lines = Vec::new();
        for observation in observations {
            let candidates: *mut AnyObject = msg_send![observation, topCandidates: 1usize];
            let best: *mut AnyObject = msg_send![candidates, firstObject];
            if best.is_null() {
                continue;
            }
            let string: *mut AnyObject = msg_send![best, string];
            lines.extend(to_string(string));
        }
        Ok(lines.join("\n"))
    }

    /// Each line's words with their boxes. Vision boxes are normalized with
    /// the origin at the bottom left.
    unsafe fn run_words(
        cg_image: *mut c_void,
        (w, h): (f64, f64),
    ) -> Result<Vec<super::Word>, String> {
        let (_request, observations) = perform_text(cg_image)?;
        let mut words = Vec::new();
        for (line, observation) in observations.into_iter().enumerate() {
            let candidates: *mut AnyObject = msg_send![observation, topCandidates: 1usize];
            let best: *mut AnyObject = msg_send![candidates, firstObject];
            if best.is_null() {
                continue;
            }
            let ns: *mut AnyObject = msg_send![best, string];
            let Some(text) = to_string(ns) else { continue };
            for (start, end) in super::word_ranges(&text) {
                // NSRange counts UTF-16 units.
                let loc = text[..start].encode_utf16().count();
                let len = text[start..end].encode_utf16().count();
                let range = NSRange::new(loc, len);
                let mut error: *mut AnyObject = std::ptr::null_mut();
                let rect: *mut AnyObject =
                    msg_send![best, boundingBoxForRange: range, error: &mut error];
                if rect.is_null() {
                    continue;
                }
                let b: CGRect = msg_send![rect, boundingBox];
                words.push(super::Word {
                    text: text[start..end].to_string(),
                    rect: [
                        b.origin.x * w,
                        (1.0 - b.origin.y - b.size.height) * h,
                        b.size.width * w,
                        b.size.height * h,
                    ],
                    line,
                });
            }
        }
        Ok(words)
    }

    unsafe fn run_barcodes(cg_image: *mut c_void) -> Result<Vec<String>, String> {
        let request: Retained<AnyObject> = msg_send![class(c"VNDetectBarcodesRequest")?, new];
        let mut codes = Vec::new();
        for observation in perform(cg_image, &request)? {
            let payload: *mut AnyObject = msg_send![observation, payloadStringValue];
            codes.extend(to_string(payload));
        }
        Ok(codes)
    }

    /// Runs a Vision request on the image and returns its result observations.
    unsafe fn perform(
        cg_image: *mut c_void,
        request: &AnyObject,
    ) -> Result<Vec<*mut AnyObject>, String> {
        let options: *mut AnyObject = msg_send![class(c"NSDictionary")?, dictionary];
        let handler: Allocated<AnyObject> = msg_send![class(c"VNImageRequestHandler")?, alloc];
        let handler: Retained<AnyObject> =
            msg_send![handler, initWithCGImage: cg_image, options: options];
        let requests: *mut AnyObject = msg_send![class(c"NSArray")?, arrayWithObject: request];
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let ok: Bool = msg_send![&*handler, performRequests: requests, error: &mut error];
        if !ok.as_bool() {
            return Err(describe(error));
        }
        let observations: *mut AnyObject = msg_send![request, results];
        if observations.is_null() {
            return Ok(Vec::new());
        }
        let count: usize = msg_send![observations, count];
        Ok((0..count)
            .map(|i| msg_send![observations, objectAtIndex: i])
            .collect())
    }

    /// Copies an `NSString`, which may be nil.
    unsafe fn to_string(string: *mut AnyObject) -> Option<String> {
        if string.is_null() {
            return None;
        }
        let utf8: *const std::ffi::c_char = msg_send![string, UTF8String];
        (!utf8.is_null()).then(|| CStr::from_ptr(utf8).to_string_lossy().into_owned())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::{OcrEngine, OcrResult};
    use windows::Storage::Streams::DataWriter;
    use xcap::image::{imageops, RgbaImage};

    pub fn recognize(img: &RgbaImage) -> Result<String, String> {
        let result = run(img).map_err(|e| e.message().to_string())?.0;
        let mut lines = Vec::new();
        for line in result.Lines().map_err(|e| e.message().to_string())? {
            lines.push(
                line.Text()
                    .map_err(|e| e.message().to_string())?
                    .to_string(),
            );
        }
        Ok(lines.join("\n"))
    }

    pub fn words(img: &RgbaImage) -> Result<Vec<super::Word>, String> {
        let collect = || -> windows::core::Result<Vec<super::Word>> {
            let (result, k) = run(img)?;
            let mut words = Vec::new();
            for (line, l) in result.Lines()?.into_iter().enumerate() {
                for w in l.Words()? {
                    let r = w.BoundingRect()?;
                    words.push(super::Word {
                        text: w.Text()?.to_string(),
                        rect: [
                            r.X as f64 / k,
                            r.Y as f64 / k,
                            r.Width as f64 / k,
                            r.Height as f64 / k,
                        ],
                        line,
                    });
                }
            }
            Ok(words)
        };
        collect().map_err(|e| e.message().to_string())
    }

    /// Runs the engine; also returns the factor the image was scaled by.
    fn run(img: &RgbaImage) -> windows::core::Result<(OcrResult, f64)> {
        // The engine rejects images larger than MaxImageDimension.
        let max = OcrEngine::MaxImageDimension()?;
        let scaled;
        let mut k = 1.0;
        let img = if img.width() > max || img.height() > max {
            k = max as f64 / img.width().max(img.height()) as f64;
            let (w, h) = (
                (img.width() as f64 * k) as u32,
                (img.height() as f64 * k) as u32,
            );
            scaled = imageops::resize(img, w, h, imageops::FilterType::Triangle);
            &scaled
        } else {
            img
        };

        let bgra: Vec<u8> = img
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[r, g, b, _]| [b, g, r, 255])
            .collect();
        let writer = DataWriter::new()?;
        writer.WriteBytes(&bgra)?;
        let buffer = writer.DetachBuffer()?;
        let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            img.width() as i32,
            img.height() as i32,
            BitmapAlphaMode::Premultiplied,
        )?;
        // No engine and no error code: none of the user's languages can be read.
        let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
            if e.code().is_ok() {
                windows::core::Error::new(
                    windows::core::HRESULT(0x80004005_u32 as i32),
                    "no language with text recognition is installed: add one in \
                     Windows Settings → Time & language → Language & region",
                )
            } else {
                e
            }
        })?;
        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        Ok((result, k))
    }

    pub fn scan_codes(img: &RgbaImage) -> Result<Vec<String>, String> {
        super::scan_qr(img)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::OnceLock;

    use xcap::image::{imageops, RgbaImage};

    use crate::output::{self, Format};

    const MISSING: &str = "Copy Text needs Tesseract: install the tesseract-ocr package";

    pub fn recognize(img: &RgbaImage) -> Result<String, String> {
        let (text, _) = run(img, false)?;
        Ok(text
            .trim_matches(|c: char| c == '\u{c}' || c.is_whitespace())
            .to_string())
    }

    pub fn scan_codes(img: &RgbaImage) -> Result<Vec<String>, String> {
        super::scan_qr(img)
    }

    pub fn words(img: &RgbaImage) -> Result<Vec<super::Word>, String> {
        let (tsv, k) = run(img, true)?;
        Ok(parse_tsv(&tsv, k))
    }

    /// Tesseract's output for the image, and how much the image was enlarged
    /// for it: it reads screen-sized text far better at twice the size.
    fn run(img: &RgbaImage, tsv: bool) -> Result<(String, f64), String> {
        static N: AtomicU32 = AtomicU32::new(0);
        let k = if img.width().max(img.height()) < 2000 {
            2
        } else {
            1
        };
        let big;
        let img = if k > 1 {
            big = imageops::resize(
                img,
                img.width() * k,
                img.height() * k,
                imageops::FilterType::Triangle,
            );
            &big
        } else {
            img
        };
        let path = std::env::temp_dir().join(format!(
            "kliksnap-ocr-{}-{}.png",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        output::save(img, &path, Format::Png)?;
        let mut cmd = Command::new("tesseract");
        cmd.arg(&path).arg("stdout").args(["-l", langs()]);
        if tsv {
            cmd.arg("tsv");
        }
        let out = cmd.output();
        let _ = std::fs::remove_file(&path);
        let out = out.map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => MISSING.to_string(),
            _ => e.to_string(),
        })?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok((String::from_utf8_lossy(&out.stdout).into_owned(), k as f64))
    }

    /// English and Indonesian, as far as they're installed.
    fn langs() -> &'static str {
        static LANGS: OnceLock<String> = OnceLock::new();
        LANGS.get_or_init(|| {
            let listed = Command::new("tesseract")
                .arg("--list-langs")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let have: Vec<&str> = listed.lines().map(str::trim).collect();
            let picked: Vec<&str> = ["eng", "ind"]
                .into_iter()
                .filter(|l| have.contains(l))
                .collect();
            if picked.is_empty() {
                "eng".into()
            } else {
                picked.join("+")
            }
        })
    }

    /// The words in Tesseract's TSV, with their boxes divided by `k`.
    pub(super) fn parse_tsv(tsv: &str, k: f64) -> Vec<super::Word> {
        let mut words = Vec::new();
        let mut last_line = None;
        let mut line = 0;
        for row in tsv.lines().skip(1) {
            let f: Vec<&str> = row.splitn(12, '\t').collect();
            if f.len() < 12 || f[0] != "5" || f[11].trim().is_empty() {
                continue;
            }
            let n = |i: usize| f[i].parse::<f64>().unwrap_or(0.0);
            let key = (f[1], f[2], f[3], f[4]);
            if last_line.is_some_and(|l| l != key) {
                line += 1;
            }
            last_line = Some(key);
            words.push(super::Word {
                text: f[11].trim().to_string(),
                rect: [n(6) / k, n(7) / k, n(8) / k, n(9) / k],
                line,
            });
        }
        words
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn parses_words_and_lines() {
            let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                4\t1\t1\t1\t1\t0\t10\t10\t200\t20\t-1\t\n\
                5\t1\t1\t1\t1\t1\t10\t10\t80\t20\t96\tHello\n\
                5\t1\t1\t1\t1\t2\t100\t10\t80\t20\t95\tworld\n\
                5\t1\t1\t1\t2\t1\t10\t40\t60\t20\t91\tagain\n";
            let words = super::parse_tsv(tsv, 2.0);
            let got: Vec<_> = words.iter().map(|w| (w.text.as_str(), w.line)).collect();
            assert_eq!(got, [("Hello", 0), ("world", 0), ("again", 1)]);
            assert_eq!(words[1].rect, [50.0, 5.0, 40.0, 10.0]);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "needs OCR_IMAGE pointing at a PNG with text"]
    fn recognizes_text() {
        let path = std::env::var("OCR_IMAGE").unwrap();
        let img = xcap::image::open(path).unwrap().to_rgba8();
        // The app warms the engine up first, so the real request is never the first one.
        let _ = super::recognize(&xcap::image::RgbaImage::new(64, 32));
        for _ in 0..2 {
            let text = super::recognize(&img).unwrap();
            println!("{text}");
            assert!(!text.trim().is_empty());
        }
    }
}

#[cfg(test)]
mod qr_tests {
    #[test]
    #[ignore = "needs QR_IMAGE pointing at a PNG with a QR code"]
    fn scans_qr_code() {
        let path = std::env::var("QR_IMAGE").unwrap();
        let img = xcap::image::open(path).unwrap().to_rgba8();
        let codes = super::scan_codes(&img).unwrap();
        println!("{codes:?}");
        assert!(!codes.is_empty());
    }
}
