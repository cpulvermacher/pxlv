//! Freedesktop thumbnail cache
//! (<https://specifications.freedesktop.org/thumbnail-spec/latest/>).
//!
//! Thumbnails live in `$XDG_CACHE_HOME/thumbnails/<flavor>/<md5(uri)>.png`
//! and are shared with GNOME, KDE, file managers, etc. Failed attempts are
//! recorded under `fail/pxlv-<version>/` so broken files aren't retried.
//! On macOS without `$XDG_CACHE_HOME` they go to
//! `~/Library/Caches/pxlv/thumbnails` instead.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};

use crate::decode::{self, Rgba};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Flavor {
    Normal,
    Large,
    XLarge,
    XXLarge,
}

impl Flavor {
    pub const ALL: [Flavor; 4] = [
        Flavor::Normal,
        Flavor::Large,
        Flavor::XLarge,
        Flavor::XXLarge,
    ];
    pub fn size(self) -> u32 {
        match self {
            Flavor::Normal => 128,
            Flavor::Large => 256,
            Flavor::XLarge => 512,
            Flavor::XXLarge => 1024,
        }
    }
    pub fn dir_name(self) -> &'static str {
        match self {
            Flavor::Normal => "normal",
            Flavor::Large => "large",
            Flavor::XLarge => "x-large",
            Flavor::XXLarge => "xx-large",
        }
    }
    /// Smallest flavor that is at least `px` pixels.
    pub fn for_pixels(px: f32) -> Flavor {
        Self::ALL
            .into_iter()
            .find(|f| f.size() as f32 >= px)
            .unwrap_or(Flavor::XXLarge)
    }
}

/// Characters GLib's `g_filename_to_uri` leaves unescaped in the path part.
/// Must match exactly, or our md5 won't match other apps' thumbnails.
fn uri_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!$&'()*+,-./:=@_~".contains(&b)
}

/// `file://` URI for an absolute path, escaped like GLib.
pub fn file_uri(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut s = String::with_capacity(7 + bytes.len() * 2);
    s.push_str("file://");
    for &b in bytes {
        if uri_safe(b) {
            s.push(b as char);
        } else {
            s.push('%');
            s.push(
                char::from_digit((b >> 4) as u32, 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
            s.push(
                char::from_digit((b & 15) as u32, 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
        }
    }
    s
}

fn md5_hex(s: &str) -> String {
    let d = Md5::digest(s.as_bytes());
    let mut out = String::with_capacity(32);
    for b in d {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Read `Thumb::MTime` and `Thumb::Size` (optional) from a thumbnail PNG.
fn png_mtime_size(data: &[u8]) -> Option<(i64, Option<u64>)> {
    let reader = png::Decoder::new(std::io::Cursor::new(data))
        .read_info()
        .ok()?;
    let info = reader.info();
    let get = |k: &str| -> Option<String> {
        info.uncompressed_latin1_text
            .iter()
            .find(|t| t.keyword == k)
            .map(|t| t.text.clone())
            .or_else(|| {
                info.utf8_text
                    .iter()
                    .find(|t| t.keyword == k)
                    .and_then(|t| t.get_text().ok())
            })
    };
    Some((
        get("Thumb::MTime")?.trim().parse().ok()?,
        get("Thumb::Size").and_then(|s| s.trim().parse().ok()),
    ))
}

#[derive(Clone)]
struct CacheDirs {
    base: PathBuf,
    fail_dir: PathBuf,
}

/// The thumbnail cache. Without a cache directory (neither `$XDG_CACHE_HOME`
/// nor a home directory) thumbnails are generated but not stored; there is
/// deliberately no fallback to a shared location like `/tmp`, where other
/// users could plant files or symlinks.
#[derive(Clone)]
pub struct ThumbCache {
    dirs: Option<CacheDirs>,
}

pub enum ThumbOutcome {
    Ok(Rgba),
    Failed,
}

#[cfg(not(target_os = "macos"))]
fn cache_base() -> Option<PathBuf> {
    dirs::cache_dir().map(|c| c.join("thumbnails"))
}

#[cfg(target_os = "macos")]
fn cache_base() -> Option<PathBuf> {
    match std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from) {
        Some(x) if x.is_absolute() => Some(x.join("thumbnails")),
        _ => dirs::cache_dir().map(|c| c.join("pxlv").join("thumbnails")),
    }
}

impl ThumbCache {
    pub fn new() -> Self {
        let dirs = cache_base().map(|base| {
            let fail_dir = base
                .join("fail")
                .join(concat!("pxlv-", env!("CARGO_PKG_VERSION")));
            CacheDirs { base, fail_dir }
        });
        ThumbCache { dirs }
    }

    /// A cache in `base` instead of the shared one (tests).
    #[cfg(test)]
    pub fn with_base(base: PathBuf) -> Self {
        let fail_dir = base.join("fail").join("pxlv-test");
        ThumbCache {
            dirs: Some(CacheDirs { base, fail_dir }),
        }
    }

    #[cfg(test)]
    fn disabled() -> Self {
        ThumbCache { dirs: None }
    }

    fn thumb_path(d: &CacheDirs, flavor: Flavor, hash: &str) -> PathBuf {
        d.base.join(flavor.dir_name()).join(format!("{hash}.png"))
    }

    /// Whether the thumbnail or failure marker `png` was made from the file
    /// as it is now.
    fn is_current(png: &[u8], meta: Option<&fs::Metadata>) -> bool {
        let made = png_mtime_size(png);
        made.zip(meta).is_some_and(|((mtime, size), m)| {
            mtime == m.mtime() && size.is_none_or(|s| s == m.size())
        })
    }

    /// Remove all cached thumbnails (and failure markers) for a deleted file.
    pub fn remove(&self, path: &Path) {
        let Some(d) = &self.dirs else { return };
        let hash = md5_hex(&file_uri(path));
        for f in Flavor::ALL {
            let _ = fs::remove_file(Self::thumb_path(d, f, &hash));
        }
        let _ = fs::remove_file(d.fail_dir.join(format!("{hash}.png")));
    }

    /// Move cached thumbnails along with a moved file. The thumbnail is
    /// re-written with the new `Thumb::URI` (other apps check it); MTime and
    /// Size are kept, since moving preserves them.
    pub fn relocate(&self, old: &Path, new: &Path) {
        let Some(d) = &self.dirs else { return };
        let old_hash = md5_hex(&file_uri(old));
        self.remove(new); // left over from an earlier file of that name
        let new_uri = file_uri(new);
        let new_hash = md5_hex(&new_uri);
        for f in Flavor::ALL {
            let old_path = Self::thumb_path(d, f, &old_hash);
            let Ok(data) = fs::read(&old_path) else {
                continue;
            };
            let _ = fs::remove_file(&old_path);
            let Some((mtime, size)) = png_mtime_size(&data) else {
                continue;
            };
            if let Ok(img) = decode::decode_thumbnail(&data, u32::MAX) {
                let _ = Self::store(
                    &Self::thumb_path(d, f, &new_hash),
                    &new_uri,
                    mtime,
                    size.unwrap_or(0),
                    &img,
                    true,
                );
            }
        }
        let _ = fs::remove_file(d.fail_dir.join(format!("{old_hash}.png")));
    }

    /// Load from cache or generate (and store) a thumbnail for `path`. With
    /// `check`, cached ones are made again if the file changed.
    pub fn get(&self, path: &Path, flavor: Flavor, check: bool) -> ThumbOutcome {
        let abs;
        let path = if path.is_absolute() {
            path
        } else {
            abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            &abs
        };
        // The spec forbids thumbnailing files inside the thumbnail cache.
        let d = match &self.dirs {
            Some(d) if !path.starts_with(&d.base) => d,
            _ => {
                return match decode::read_file(path, &decode::NEVER)
                    .and_then(|data| decode::decode_thumbnail(&data, flavor.size()))
                {
                    Ok(t) => ThumbOutcome::Ok(t),
                    Err(_) => ThumbOutcome::Failed,
                };
            }
        };
        let uri = file_uri(path);
        let hash = md5_hex(&uri);

        // 1. Exact flavor, then any larger flavor (downscaled on load).
        for f in Flavor::ALL
            .into_iter()
            .filter(|f| f.size() >= flavor.size())
        {
            let Ok(data) = fs::read(Self::thumb_path(d, f, &hash)) else {
                continue;
            };
            if check && fs::metadata(path).is_ok_and(|m| !Self::is_current(&data, Some(&m))) {
                self.remove(path);
                break;
            }
            if let Ok(t) = decode::decode_thumbnail(&data, flavor.size()) {
                return ThumbOutcome::Ok(t);
            }
        }
        // 2. Known failure? The file may have been incomplete then.
        let meta = fs::metadata(path).ok();
        let fail_path = d.fail_dir.join(format!("{hash}.png"));
        if fs::read(&fail_path).is_ok_and(|png| Self::is_current(&png, meta.as_ref())) {
            return ThumbOutcome::Failed;
        }
        // 3. Generate.
        let Ok(data) = decode::read_file(path, &decode::NEVER) else {
            return ThumbOutcome::Failed; // may work the next time
        };
        let result = decode::decode_thumbnail(&data, flavor.size());
        let (mtime, size) = meta.map(|m| (m.mtime(), m.size())).unwrap_or((0, 0));
        match result {
            Ok(t) => {
                let _ = Self::store(
                    &Self::thumb_path(d, flavor, &hash),
                    &uri,
                    mtime,
                    size,
                    &t,
                    true,
                );
                ThumbOutcome::Ok(t)
            }
            Err(_) => {
                let empty = Rgba {
                    width: 1,
                    height: 1,
                    pixels: vec![0; 4],
                };
                let _ = Self::store(&fail_path, &uri, mtime, size, &empty, false);
                ThumbOutcome::Failed
            }
        }
    }

    fn store(
        dest: &Path,
        uri: &str,
        mtime: i64,
        size: u64,
        img: &Rgba,
        full_meta: bool,
    ) -> std::io::Result<()> {
        let dir = dest.parent().unwrap();
        if !dir.is_dir() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        // Write to a temp file in the same directory, then rename atomically.
        let tmp = dir.join(format!(
            ".{}.{}.{:?}.tmp",
            dest.file_name().unwrap().to_string_lossy(),
            std::process::id(),
            std::thread::current().id()
        ));
        let res = (|| {
            let file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            let mut w = std::io::BufWriter::new(file);
            {
                let mut enc = png::Encoder::new(&mut w, img.width, img.height);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_compression(png::Compression::Fast);
                let text = |enc: &mut png::Encoder<_>, k: &str, v: String| {
                    enc.add_text_chunk(k.to_string(), v)
                        .map_err(std::io::Error::other)
                };
                text(&mut enc, "Thumb::URI", uri.to_string())?;
                text(&mut enc, "Thumb::MTime", mtime.to_string())?;
                text(&mut enc, "Thumb::Size", size.to_string())?;
                if full_meta {
                    text(
                        &mut enc,
                        "Software",
                        concat!("pxlv ", env!("CARGO_PKG_VERSION")).to_string(),
                    )?;
                }
                let mut pw = enc.write_header().map_err(std::io::Error::other)?;
                pw.write_image_data(&img.pixels)
                    .map_err(std::io::Error::other)?;
                pw.finish().map_err(std::io::Error::other)?;
            }
            w.flush()?;
            fs::rename(&tmp, dest)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_escaping_matches_glib() {
        assert_eq!(
            file_uri(Path::new("/home/a b/ä#x.jpg")),
            "file:///home/a%20b/%C3%A4%23x.jpg"
        );
        assert_eq!(
            file_uri(Path::new("/x/(1)+[2]~;.jpg")),
            "file:///x/(1)+%5B2%5D~%3B.jpg"
        );
        // Example from the thumbnail spec.
        assert_eq!(
            md5_hex("file:///home/jens/photos/me.png"),
            "c6ee772d9e49320e97ec29a7eb5b1697"
        );
    }

    #[test]
    fn uri_escaping_all_bytes_matches_glib() {
        // Reference produced by GLib's g_filename_to_uri() for "/" + bytes 1..=255 (minus '/').
        const GLIB: &str = "file:///%01%02%03%04%05%06%07%08%09%0A%0B%0C%0D%0E%0F%10%11%12%13%14%15%16%17%18%19%1A%1B%1C%1D%1E%1F%20!%22%23$%25&'()*+,-.0123456789:%3B%3C=%3E%3F@ABCDEFGHIJKLMNOPQRSTUVWXYZ%5B%5C%5D%5E_%60abcdefghijklmnopqrstuvwxyz%7B%7C%7D~%7F%80%81%82%83%84%85%86%87%88%89%8A%8B%8C%8D%8E%8F%90%91%92%93%94%95%96%97%98%99%9A%9B%9C%9D%9E%9F%A0%A1%A2%A3%A4%A5%A6%A7%A8%A9%AA%AB%AC%AD%AE%AF%B0%B1%B2%B3%B4%B5%B6%B7%B8%B9%BA%BB%BC%BD%BE%BF%C0%C1%C2%C3%C4%C5%C6%C7%C8%C9%CA%CB%CC%CD%CE%CF%D0%D1%D2%D3%D4%D5%D6%D7%D8%D9%DA%DB%DC%DD%DE%DF%E0%E1%E2%E3%E4%E5%E6%E7%E8%E9%EA%EB%EC%ED%EE%EF%F0%F1%F2%F3%F4%F5%F6%F7%F8%F9%FA%FB%FC%FD%FE%FF";
        let mut name = vec![b'/'];
        name.extend((1u8..=255).filter(|&b| b != b'/'));
        let path = Path::new(std::ffi::OsStr::from_bytes(&name));
        assert_eq!(file_uri(path), GLIB);
    }

    #[test]
    fn generate_and_reload() {
        let base = std::env::temp_dir().join(format!("pxlv-thumb-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let img_path = base.join("pic.png");
        image::RgbaImage::from_pixel(300, 150, image::Rgba([10, 20, 30, 255]))
            .save(&img_path)
            .unwrap();
        let bad_path = base.join("bad.jpg");
        fs::write(&bad_path, b"not a jpeg").unwrap();

        // Without a cache directory: generated, nothing written anywhere.
        let none = ThumbCache::disabled();
        let ThumbOutcome::Ok(t) = none.get(&img_path, Flavor::Normal, false) else {
            panic!()
        };
        assert_eq!((t.width, t.height), (128, 64));
        assert!(matches!(
            none.get(&bad_path, Flavor::Normal, false),
            ThumbOutcome::Failed
        ));
        none.relocate(&img_path, &base.join("x.png"));
        none.remove(&img_path);
        assert_eq!(fs::read_dir(&base).unwrap().count(), 2);

        let cache = ThumbCache::with_base(base.join("cache"));
        let dirs = cache.dirs.clone().unwrap();
        let ThumbOutcome::Ok(t) = cache.get(&img_path, Flavor::Normal, false) else {
            panic!()
        };
        assert_eq!((t.width, t.height), (128, 64));
        let stored = ThumbCache::thumb_path(&dirs, Flavor::Normal, &md5_hex(&file_uri(&img_path)));
        assert!(stored.exists());
        let mode = fs::metadata(&stored).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Stored file carries the spec's metadata.
        let dec = png::Decoder::new(std::io::BufReader::new(fs::File::open(&stored).unwrap()));
        let reader = dec.read_info().unwrap();
        let keys: Vec<_> = reader
            .info()
            .uncompressed_latin1_text
            .iter()
            .map(|t| t.keyword.clone())
            .collect();
        assert!(
            keys.contains(&"Thumb::URI".to_string()) && keys.contains(&"Thumb::MTime".to_string())
        );
        // Second call hits the cache (delete the source to prove it).
        fs::remove_file(&img_path).unwrap();
        assert!(matches!(
            cache.get(&img_path, Flavor::Normal, false),
            ThumbOutcome::Ok(_)
        ));

        // Relocate: thumbnail follows the file with an updated URI.
        let moved = base.join("moved.png");
        cache.relocate(&img_path, &moved);
        assert!(!stored.exists());
        let moved_thumb =
            ThumbCache::thumb_path(&dirs, Flavor::Normal, &md5_hex(&file_uri(&moved)));
        let data = fs::read(&moved_thumb).unwrap();
        let r = png::Decoder::new(std::io::Cursor::new(&data))
            .read_info()
            .unwrap();
        let uri = r
            .info()
            .uncompressed_latin1_text
            .iter()
            .find(|t| t.keyword == "Thumb::URI")
            .unwrap()
            .text
            .clone();
        assert_eq!(uri, file_uri(&moved));
        assert!(png_mtime_size(&data).unwrap().1.is_some_and(|s| s > 0));
        cache.remove(&moved);
        assert!(!moved_thumb.exists());

        assert!(matches!(
            cache.get(&bad_path, Flavor::Normal, false),
            ThumbOutcome::Failed
        ));
        assert!(dirs.fail_dir.read_dir().unwrap().count() == 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn files_in_cache_are_not_cached() {
        let base = std::env::temp_dir().join(format!("pxlv-thumb-self-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cache = ThumbCache::with_base(base.clone());
        let dirs = cache.dirs.clone().unwrap();
        fs::create_dir_all(base.join("normal")).unwrap();
        let img_path = base.join("normal/pic.png");
        image::RgbaImage::from_pixel(300, 150, image::Rgba([10, 20, 30, 255]))
            .save(&img_path)
            .unwrap();
        let bad_path = base.join("normal/bad.png");
        fs::write(&bad_path, b"not a png").unwrap();

        let ThumbOutcome::Ok(t) = cache.get(&img_path, Flavor::Normal, false) else {
            panic!()
        };
        assert_eq!((t.width, t.height), (128, 64));
        assert!(matches!(
            cache.get(&bad_path, Flavor::Normal, false),
            ThumbOutcome::Failed
        ));
        // Neither a thumbnail nor a failure marker was written.
        assert_eq!(fs::read_dir(base.join("normal")).unwrap().count(), 2);
        assert!(!dirs.fail_dir.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn incomplete_file_is_tried_again() {
        let base = std::env::temp_dir().join(format!("pxlv-thumb-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let path = base.join("pic.png");
        image::RgbaImage::new(30, 20).save(&path).unwrap();
        let data = fs::read(&path).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        // The modification time alone may not tell.
        let write = |data: &[u8]| {
            fs::write(&path, data).unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(mtime).unwrap();
        };
        for incomplete in [0, 20] {
            let cache = ThumbCache::with_base(base.join(format!("cache-{incomplete}")));
            let get = || cache.get(&path, Flavor::Normal, false);
            write(&data[..incomplete]);
            assert!(matches!(get(), ThumbOutcome::Failed));
            write(&data);
            assert!(matches!(get(), ThumbOutcome::Ok(_)));
        }
        fs::remove_dir_all(&base).unwrap();
    }
}
