//! Image decoding: full-size (for the viewer) and reduced-size (for
//! thumbnails). JPEG goes through zune-jpeg directly so that thumbnails can use
//! DCT-domain scaling (decoding at 1/2, 1/4 or 1/8 size). Everything else goes
//! through the `image` crate (WebP via image-webp, AVIF via dav1d, PNG, GIF,
//! BMP, TIFF).

use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use fast_image_resize as fr;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use parking_lot::{Condvar, Mutex};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::{JpegDecoder, JpegScale};

use crate::avif;

pub type Result<T> = std::result::Result<T, String>;

/// A decoded RGBA8 image.
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Rgba {
    fn from_image(img: RgbaImage) -> Self {
        let (width, height) = img.dimensions();
        Rgba {
            width,
            height,
            pixels: img.into_raw(),
        }
    }
}

/// The size an image is needed at, in physical pixels.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Target {
    Full,
    /// Fitted into this box (infinite height: fit to width).
    Fit(f32, f32),
    /// Physical pixels per image pixel.
    Scale(f32),
}

impl Target {
    /// Size to prepare for a `w` x `h` image, never larger than the image.
    pub fn size(self, w: u32, h: u32) -> (u32, u32) {
        let (fw, fh) = (f64::from(w), f64::from(h));
        let s = match self {
            Target::Full => 1.0,
            Target::Fit(bw, bh) => (f64::from(bw) / fw).min(f64::from(bh) / fh),
            Target::Scale(z) => f64::from(z),
        };
        if s >= 1.0 {
            return (w, h);
        }
        let scaled = |v: f64| ((v * s).round() as u32).max(1);
        (scaled(fw), scaled(fh))
    }
}

/// An image decoded for the viewer.
pub struct Decoded {
    pub image: Rgba,
    /// `image` has the highest resolution available (`decode_view` did not
    /// reduce it to the target size).
    pub full_res: bool,
    /// Original image dimensions (after orientation), before any downscaling.
    pub orig_width: u32,
    pub orig_height: u32,
    /// Animated GIF: all frames (composited, scaled like `image`) with their
    /// display durations; empty for still images.
    pub frames: Vec<(Rgba, Duration)>,
}

/// Memory cap for the decoded frames of one animation; longer animations are
/// cut short.
const ANIM_MAX_BYTES: usize = 256 << 20;
const ANIM_MAX_FRAMES: usize = 10_000;

pub fn is_gif(data: &[u8]) -> bool {
    data.starts_with(b"GIF8")
}

/// All frames of an animated GIF (none if it has only one), each scaled to
/// fit `max_dim`. Stops at `ANIM_MAX_BYTES` or `ANIM_MAX_FRAMES`.
fn decode_gif_frames(data: &[u8], max_dim: u32) -> Result<Vec<(Rgba, Duration)>> {
    use image::AnimationDecoder;
    let decoder =
        image::codecs::gif::GifDecoder::new(Cursor::new(data)).map_err(|e| e.to_string())?;
    let (w, h) = decoder.dimensions();
    if (w as usize).saturating_mul(h as usize) > MAX_PIXELS {
        return Err(format!("image too large ({w} x {h})"));
    }
    let mut frames = Vec::new();
    let mut bytes = 0;
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|e| e.to_string())?;
        let (num, den) = frame.delay().numer_denom_ms();
        let ms = num as u64 / den.max(1) as u64;
        // Like browsers: tiny delays mean "as fast as allowed" = 100 ms.
        let delay = Duration::from_millis(if ms < 20 { 100 } else { ms });
        let img = fit_within(frame.into_buffer(), max_dim, max_dim)?;
        bytes += img.as_raw().len();
        if (bytes > ANIM_MAX_BYTES && !frames.is_empty()) || frames.len() >= ANIM_MAX_FRAMES {
            break;
        }
        frames.push((Rgba::from_image(img), delay));
    }
    if frames.len() < 2 {
        frames.clear();
    }
    Ok(frames)
}

fn is_jpeg(data: &[u8]) -> bool {
    data.len() > 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF
}

/// Find the EXIF orientation in a JPEG's APP1 segment.
fn jpeg_orientation(data: &[u8]) -> Orientation {
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            break;
        }
        let marker = data[i + 1];
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            i += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break; // start of scan: no more metadata
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        let seg = data.get(i + 4..i + 2 + len);
        if let Some(seg) = seg.filter(|s| marker == 0xE1 && s.starts_with(b"Exif\0\0")) {
            return Orientation::from_exif_chunk(&seg[6..]).unwrap_or(Orientation::NoTransforms);
        }
        i += 2 + len;
    }
    Orientation::NoTransforms
}

/// Largest decoded image we allocate, in pixels (512 MiB of RGBA, the same as
/// the `image` crate's default allocation limit). Image headers are untrusted:
/// a tiny file can claim to be 65535 x 65535.
const MAX_PIXELS: usize = 128 << 20;

/// Progressive JPEGs need about 6 bytes per pixel to decode, at any scale.
const MAX_PROGRESSIVE_PIXELS: usize = 2 * MAX_PIXELS;

/// Larger files are not read.
const MAX_FILE_BYTES: u64 = 512 << 20;

/// Memory for decoding thumbnails, shared by all worker threads.
static THUMB_BUDGET: Budget = Budget::new(2 << 30);

/// Thumbnails of files over this size are made one at a time.
const BIG_FILE_BYTES: u64 = 64 << 20;
static BIG_FILE: Mutex<()> = Mutex::new(());

struct Budget {
    max: usize,
    used: Mutex<usize>,
    freed: Condvar,
}

/// Part of a budget; returned on drop.
struct Reserved<'a>(&'a Budget, usize);

impl Budget {
    const fn new(max: usize) -> Self {
        Budget {
            max,
            used: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    /// Wait until `bytes` are free, or nothing else is in use. A thread must
    /// not reserve again while holding a reservation.
    fn reserve(&self, bytes: usize) -> Reserved<'_> {
        let mut used = self.used.lock();
        while *used > 0 && used.saturating_add(bytes) > self.max {
            self.freed.wait(&mut used);
        }
        *used += bytes;
        Reserved(self, bytes)
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        *self.0.used.lock() -= self.1;
        self.0.freed.notify_all();
    }
}

/// Progressive JPEGs with more scans than this are rejected (a CPU-exhaustion
/// vector).
const JPEG_SCAN_LIMIT: usize = 500;

/// DCT scale (1/n) for decoding a `w` x `h` JPEG: the smallest of 1/8, 1/4,
/// 1/2, 1 that is at least `min_w` x `min_h`, made smaller as needed to stay
/// within `MAX_PIXELS`. `None` if even 1/8 is too big.
fn jpeg_scale(w: usize, h: usize, (min_w, min_h): (u32, u32)) -> Option<usize> {
    let denoms = [1, 2, 4, 8];
    let idx = denoms
        .iter()
        .rposition(|&d| w.div_ceil(d) >= min_w as usize && h.div_ceil(d) >= min_h as usize)
        .unwrap_or(0);
    denoms[idx..]
        .iter()
        .copied()
        .find(|&d| w.div_ceil(d).saturating_mul(h.div_ceil(d)) <= MAX_PIXELS)
}

/// Decode a JPEG at the smallest DCT scale that covers the size
/// `min_size(width, height)`. Images over `MAX_PIXELS` are decoded at a smaller
/// DCT scale. Returns the image and the JPEG's unscaled dimensions.
fn decode_jpeg_scaled(
    data: &[u8],
    min_size: impl Fn(u32, u32) -> (u32, u32),
    before_alloc: &mut dyn FnMut(usize),
) -> Result<(RgbaImage, (u32, u32))> {
    let options = DecoderOptions::default()
        .set_max_width(u16::MAX.into())
        .set_max_height(u16::MAX.into())
        .jpeg_set_max_scans(JPEG_SCAN_LIMIT)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut d = JpegDecoder::new_with_options(ZCursor::new(data), options);
    d.decode_headers().map_err(|e| e.to_string())?;
    let (w, h) = d.dimensions().ok_or("no jpeg dimensions")?;
    let denom = jpeg_scale(w, h, min_size(w as u32, h as u32))
        .ok_or_else(|| format!("image too large ({w} x {h})"))?;
    let scale = match denom {
        2 => Some(JpegScale::Half),
        4 => Some(JpegScale::Quarter),
        8 => Some(JpegScale::Eighth),
        _ => None,
    };
    if let Some(scale) = scale {
        d.set_options(options.jpeg_set_scale(scale));
    }
    let (sw, sh) = d.output_dimensions().ok_or("unsupported jpeg")?;
    let progressive = d.info().is_some_and(|i| i.sof.is_progressive());
    if progressive && w * h > MAX_PROGRESSIVE_PIXELS {
        return Err(format!("image too large ({w} x {h}, progressive)"));
    }
    before_alloc(sw * sh * 4 + if progressive { w * h * 6 } else { 0 });
    let mut pixels = vec![0u8; sw * sh * 4];
    d.decode_into(&mut pixels).map_err(|e| e.to_string())?;
    let img = RgbaImage::from_raw(sw as u32, sh as u32, pixels)
        .ok_or_else(|| "bad jpeg buffer".to_string())?;
    Ok((img, (w as u32, h as u32)))
}

fn decode_generic(
    data: &[u8],
    before_alloc: &mut dyn FnMut(usize),
) -> Result<(RgbaImage, Orientation)> {
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let is_avif = reader.format() == Some(ImageFormat::Avif);
    if is_avif {
        before_alloc(avif::check_size(data, MAX_PIXELS)? * 8);
    }
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    // The decoder's own allocation limit doesn't cover the RGBA8 conversion
    // and orientation copies below, so bound the pixel count up front.
    let (w, h) = decoder.dimensions();
    if (w as usize).saturating_mul(h as usize) > MAX_PIXELS {
        return Err(format!("image too large ({w} x {h})"));
    }
    if !is_avif {
        before_alloc((decoder.total_bytes() as usize).saturating_add(w as usize * h as usize * 4));
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    Ok((img.into_rgba8(), orientation))
}

/// Decode with orientation applied. Formats that support cheap reduced-size
/// decoding are only decoded at a size that covers `target`. Also returns the
/// original dimensions (after orientation), which can be larger than the
/// image if it was decoded at a reduced scale. `before_alloc` is called once
/// with the approximate memory needed.
fn decode_oriented(
    data: &[u8],
    target: Target,
    before_alloc: &mut dyn FnMut(usize),
) -> Result<(RgbaImage, (u32, u32))> {
    let (img, orig, orientation) = if is_jpeg(data) {
        let o = jpeg_orientation(data);
        let swap = matches!(
            o,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        );
        let min_size = |w, h| {
            if swap {
                let (th, tw) = target.size(h, w);
                (tw, th)
            } else {
                target.size(w, h)
            }
        };
        let (img, orig) = decode_jpeg_scaled(data, min_size, before_alloc)?;
        (img, orig, o)
    } else {
        let (img, o) = decode_generic(data, before_alloc)?;
        let orig = img.dimensions();
        (img, orig, o)
    };
    if orientation == Orientation::NoTransforms {
        return Ok((img, orig));
    }
    let before = img.dimensions();
    let mut dynimg = DynamicImage::ImageRgba8(img);
    dynimg.apply_orientation(orientation);
    let img = dynimg.into_rgba8();
    let orig = if img.dimensions() != before {
        (orig.1, orig.0) // rotated by 90 degrees
    } else {
        orig
    };
    Ok((img, orig))
}

/// Scale `img` so that it fits in `max_w` x `max_h`, keeping aspect ratio.
/// Never upscales.
pub fn fit_within(img: RgbaImage, max_w: u32, max_h: u32) -> Result<RgbaImage> {
    let (w, h) = img.dimensions();
    if w <= max_w && h <= max_h {
        return Ok(img);
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    resize(img, nw, nh)
}

fn resize(img: RgbaImage, nw: u32, nh: u32) -> Result<RgbaImage> {
    let (w, h) = img.dimensions();
    let src = fr::images::Image::from_vec_u8(w, h, img.into_raw(), fr::PixelType::U8x4)
        .map_err(|e| e.to_string())?;
    let mut dst = fr::images::Image::new(nw, nh, fr::PixelType::U8x4);
    let mut resizer = fr::Resizer::new();
    let opts =
        fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3));
    resizer
        .resize(&src, &mut dst, &opts)
        .map_err(|e| e.to_string())?;
    RgbaImage::from_raw(nw, nh, dst.into_vec()).ok_or_else(|| "resize failed".to_string())
}

/// Decode an image to fit within `size` x `size` (for thumbnails).
pub fn decode_thumbnail(data: &[u8], size: u32) -> Result<Rgba> {
    // JPEG: decode at the smallest DCT scale that is still large enough, then
    // let fit_within do a high-quality final resize.
    let mut reserved = None;
    let (img, _) = decode_oriented(data, Target::Fit(size as f32, size as f32), &mut |bytes| {
        reserved = Some(THUMB_BUDGET.reserve(bytes))
    })?;
    Ok(Rgba::from_image(fit_within(img, size, size)?))
}

/// Decode an image at the size `target` needs (bounded by `max_dim`, typically
/// the GPU texture limit, and by `MAX_PIXELS`).
pub fn decode_view(data: &[u8], max_dim: u32, target: Target) -> Result<Decoded> {
    let (img, (ow, oh)) = decode_oriented(data, target, &mut |_| ())?;
    let (tw, th) = target.size(ow, oh);
    // A decoder or texture limit, so this is all there is.
    let limited = tw > img.width() || th > img.height() || tw.max(th) > max_dim;
    let img = if limited {
        fit_within(img, max_dim, max_dim)?
    } else if (tw, th) != img.dimensions() {
        resize(img, tw, th)?
    } else {
        img
    };
    // A broken animation still shows its first frame.
    let frames = if is_gif(data) {
        decode_gif_frames(data, max_dim).unwrap_or_default()
    } else {
        vec![]
    };
    Ok(Decoded {
        image: Rgba::from_image(img),
        full_res: limited || (tw, th) == (ow, oh),
        orig_width: ow,
        orig_height: oh,
        frames,
    })
}

/// Read an image file and decode it to fit within `size` x `size`.
pub fn file_thumbnail(path: &Path, size: u32) -> Result<Rgba> {
    let (file, len) = open_file(path)?;
    let _one_at_a_time = (len > BIG_FILE_BYTES).then(|| BIG_FILE.lock());
    decode_thumbnail(&read_open(path, file, len)?, size)
}

pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    let (file, len) = open_file(path)?;
    read_open(path, file, len)
}

/// Open a regular file of acceptable size.
fn open_file(path: &Path) -> Result<(File, u64)> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK) // don't wait for the writer of a FIFO
        .open(path)
        .map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("{}: file too large", path.display()));
    }
    Ok((file, meta.len()))
}

/// Reads no more than `len`: files in /proc claim to be empty but can be endless.
fn read_open(path: &Path, file: File, len: u64) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(len as usize);
    file.take(len)
        .read_to_end(&mut data)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(img: &RgbaImage, fmt: image::ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        match fmt {
            image::ImageFormat::Jpeg => DynamicImage::ImageRgba8(img.clone())
                .into_rgb8()
                .write_to(&mut out, fmt)
                .unwrap(),
            _ => img.write_to(&mut out, fmt).unwrap(),
        }
        out.into_inner()
    }

    #[test]
    fn jpeg_scale_respects_pixel_budget() {
        let denom = |w: usize, h: usize, min: u32| {
            let target = match min {
                0 => Target::Full,
                _ => Target::Fit(min as f32, min as f32),
            };
            jpeg_scale(w, h, target.size(w as u32, h as u32))
        };
        assert_eq!(denom(4000, 3000, 0), Some(1));
        assert_eq!(denom(4000, 3000, 128), Some(8));
        assert_eq!(denom(4000, 3000, 1000), Some(4));
        assert_eq!(denom(4000, 3000, 1001), Some(2));
        // Both sides count: 1/2 is only 500 wide.
        assert_eq!(jpeg_scale(1000, 1501, (501, 751)), Some(1));
        // 20000 x 20000 = 400 Mpx: full decodes drop to 1/2 (100 Mpx).
        assert_eq!(denom(20000, 20000, 0), Some(2));
        // Largest possible JPEG header.
        assert_eq!(denom(65535, 65535, 0), Some(8));
        assert_eq!(denom(65535, 65535, 128), Some(8));
    }

    #[test]
    fn generic_rejects_oversized_header() {
        // 24-bit BMP header claiming 12000 x 12000 (144 Mpx, ~430 MB of RGB,
        // under the image crate's own 512 MiB limit), with no pixel data.
        let (w, h) = (12000i32, 12000i32);
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&0u32.to_le_bytes()); // file size
        bmp.extend_from_slice(&0u32.to_le_bytes()); // reserved
        bmp.extend_from_slice(&54u32.to_le_bytes()); // pixel data offset
        bmp.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
        bmp.extend_from_slice(&w.to_le_bytes());
        bmp.extend_from_slice(&h.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
        bmp.extend_from_slice(&24u16.to_le_bytes()); // bpp
        bmp.extend_from_slice(&[0; 24]); // compression .. important colors
        let e = decode_view(&bmp, 16384, Target::Full).err().unwrap();
        assert!(e.contains("too large"), "{e}");
    }

    #[test]
    fn rejects_huge_and_special_files() {
        let dir = std::env::temp_dir().join(format!("pxlv-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.png");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(read_file(&path).unwrap(), b"abc");
        // Sparse, takes no disk space.
        let f = File::create(&path).unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert!(read_file(&path).unwrap_err().contains("too large"));
        assert!(file_thumbnail(&path, 128).is_err());
        assert!(read_file(&dir).is_err());

        let fifo = dir.join("fifo.png");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c` is a valid path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_file(&fifo).unwrap_err().contains("not a regular"));

        // Reports a size of 0, but contains about 256 GiB.
        #[cfg(target_os = "linux")]
        {
            let link = dir.join("link.jpg");
            std::os::unix::fs::symlink("/proc/self/pagemap", &link).unwrap();
            assert_eq!(read_file(&link).unwrap(), b"");
            assert!(file_thumbnail(&link, 128).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_huge_progressive_jpeg() {
        let img = RgbaImage::from_pixel(64, 64, image::Rgba([90, 90, 90, 255]));
        let mut jpeg = encode(&img, image::ImageFormat::Jpeg);
        let sof = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        jpeg[sof + 1] = 0xC2;
        jpeg[sof + 5..sof + 9].fill(0xFF); // 65535 x 65535
        let e = decode_thumbnail(&jpeg, 128).err().unwrap();
        assert!(e.contains("too large"), "{e}");
    }

    #[test]
    fn budget_waits_for_space() {
        static BUDGET: Budget = Budget::new(100);
        // More than the budget is fine when nothing else is in use.
        let big = BUDGET.reserve(500);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let _a = BUDGET.reserve(60);
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(big);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        t.join().unwrap();
        assert_eq!(*BUDGET.used.lock(), 0);
    }

    #[test]
    fn thumbnail_png_and_jpeg() {
        let img = RgbaImage::from_fn(800, 400, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        for fmt in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::WebP,
        ] {
            let data = encode(&img, fmt);
            let t = decode_thumbnail(&data, 128).unwrap();
            assert_eq!((t.width, t.height), (128, 64), "{fmt:?}");
            assert_eq!(t.pixels.len(), 128 * 64 * 4);
            let f = decode_view(&data, 16384, Target::Full).unwrap();
            assert_eq!((f.image.width, f.image.height), (800, 400));
            let f = decode_view(&data, 200, Target::Full).unwrap();
            assert_eq!(
                (f.image.width, f.image.height, f.orig_width),
                (200, 100, 800)
            );
        }
    }

    #[test]
    fn arithmetic_coded_jpeg() {
        // 16 x 8, grayscale.
        let data = b"\xff\xd8\xff\xe0\x00\x10\x4a\x46\x49\x46\x00\x01\x01\x00\x00\x01\x00\x01\
              \x00\x00\xff\xdb\x00\x43\x00\x0d\x09\x0a\x0b\x0a\x08\x0d\x0b\x0a\x0b\x0e\
              \x0e\x0d\x0f\x13\x20\x15\x13\x12\x12\x13\x27\x1c\x1e\x17\x20\x2e\x29\x31\
              \x30\x2e\x29\x2d\x2c\x33\x3a\x4a\x3e\x33\x36\x46\x37\x2c\x2d\x40\x57\x41\
              \x46\x4c\x4e\x52\x53\x52\x32\x3e\x5a\x61\x5a\x50\x60\x4a\x51\x52\x4f\xff\
              \xc9\x00\x0b\x08\x00\x08\x00\x10\x01\x01\x11\x00\xff\xcc\x00\x06\x00\x10\
              \x10\x05\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\xff\x00\x95\xb6\xc4\xf9\
              \x79\xbb\x2d\x93\x5b\xc9\x32\xc8\xa2\xd3\x42\x76\xc6\xfc\x40\xff\xd9";
        for (target, size) in [(Target::Full, (16, 8)), (Target::Scale(0.5), (8, 4))] {
            let d = decode_view(data, 16384, target).unwrap();
            assert_eq!((d.image.width, d.image.height), size);
            assert!(d.image.pixels.iter().any(|&p| p != d.image.pixels[0]));
        }
    }

    #[test]
    fn target_sizes() {
        assert_eq!(Target::Full.size(300, 200), (300, 200));
        assert_eq!(Target::Fit(150.0, 150.0).size(300, 200), (150, 100));
        assert_eq!(Target::Fit(150.0, 50.0).size(300, 200), (75, 50));
        assert_eq!(
            Target::Fit(150.0, f32::INFINITY).size(300, 9000),
            (150, 4500)
        );
        assert_eq!(Target::Scale(0.5).size(300, 200), (150, 100));
        assert_eq!(Target::Scale(0.001).size(300, 200), (1, 1));
        // Never enlarged.
        assert_eq!(Target::Scale(2.0).size(300, 200), (300, 200));
        assert_eq!(Target::Fit(900.0, 900.0).size(300, 200), (300, 200));
    }

    #[test]
    fn view_decode_uses_target_size() {
        let img = RgbaImage::from_pixel(801, 403, image::Rgba([90, 90, 90, 255]));
        let jpeg = encode(&img, image::ImageFormat::Jpeg);
        // The same with an EXIF orientation of 6 (rotate by 90 degrees).
        let mut rotated = jpeg[..2].to_vec();
        rotated.extend_from_slice(b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08");
        rotated.extend_from_slice(b"\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
        rotated.extend_from_slice(&jpeg[2..]);
        let png = encode(&img, image::ImageFormat::Png);
        for (data, orig) in [
            (&jpeg, (801, 403)),
            (&png, (801, 403)),
            (&rotated, (403, 801)),
        ] {
            for target in [
                Target::Full,
                Target::Fit(300.0, 250.0),
                Target::Fit(200.0, f32::INFINITY),
                Target::Scale(0.5),
                Target::Scale(0.9),
            ] {
                let d = decode_view(data, 16384, target).unwrap();
                assert_eq!((d.orig_width, d.orig_height), orig);
                let size = target.size(orig.0, orig.1);
                assert_eq!((d.image.width, d.image.height), size, "{target:?}");
                assert_eq!(d.full_res, target == Target::Full);
            }
            // The texture limit wins and is all there is.
            let d = decode_view(data, 400, Target::Scale(0.9)).unwrap();
            assert_eq!(d.image.width.max(d.image.height), 400);
            assert!(d.full_res);
        }
    }

    #[test]
    fn reduced_is_not_full_res() {
        for (w, h, z) in [
            // Half size is 500 x 751, 1 px narrower than needed.
            (1000, 1501, 0.5006),
            // Reduced in height only.
            (200, 3000, 0.999),
        ] {
            let img = RgbaImage::from_pixel(w, h, image::Rgba([90, 90, 90, 255]));
            let target = Target::Scale(z);
            for fmt in [image::ImageFormat::Jpeg, image::ImageFormat::Png] {
                let d = decode_view(&encode(&img, fmt), 16384, target).unwrap();
                assert_eq!((d.image.width, d.image.height), target.size(w, h));
                assert!(!d.full_res, "{w} x {h} {fmt:?}");
            }
        }
    }

    fn gif(frames: &[(u8, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
            for &(shade, ms) in frames {
                let img = RgbaImage::from_pixel(40, 20, image::Rgba([shade, 0, 0, 255]));
                let delay = image::Delay::from_numer_denom_ms(ms, 1);
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, delay))
                    .unwrap();
            }
        }
        out
    }

    #[test]
    fn animated_gif_frames() {
        let d = decode_view(&gif(&[(50, 200), (150, 0), (250, 50)]), 16384, Target::Full).unwrap();
        assert_eq!((d.image.width, d.image.height), (40, 20));
        let ms: Vec<u128> = d.frames.iter().map(|(_, t)| t.as_millis()).collect();
        // A zero delay plays at 100 ms, like in browsers.
        assert_eq!(ms, [200, 100, 50]);
        assert_eq!(d.frames[1].0.pixels[0], 150);
        // Scaled like the still image.
        let d = decode_view(&gif(&[(50, 100), (150, 100)]), 20, Target::Full).unwrap();
        assert_eq!((d.frames[0].0.width, d.frames[0].0.height), (20, 10));
        // A single-frame GIF is a still image.
        assert!(
            decode_view(&gif(&[(50, 100)]), 16384, Target::Full)
                .unwrap()
                .frames
                .is_empty()
        );
    }
}
