//! Smoke tests of the built binary: the headless modes (`--version`,
//! `--bench-scan`, `--bench-thumbs`) on a small generated directory. They
//! exercise startup, scanning, decoding and the thumbnail cache end to end.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_pxlv");

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("pxlv-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// img/: three JPEGs, a PNG, a WebP-named broken file and a text file;
/// img/sub/: one more JPEG.
fn fixture(root: &Path) -> PathBuf {
    let dir = root.join("img");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8, y as u8, 99]));
    for n in ["a.jpg", "b.jpg", "c.jpeg", "d.png", "sub/e.jpg"] {
        img.save(dir.join(n)).unwrap();
    }
    std::fs::write(dir.join("broken.webp"), b"not an image").unwrap();
    std::fs::write(dir.join("notes.txt"), b"hello").unwrap();
    dir
}

fn run(args: &[&str], cache: &Path) -> Output {
    let out = Command::new(BIN)
        .args(args)
        // Never touch the real thumbnail cache.
        .env("XDG_CACHE_HOME", cache)
        .env("XDG_DATA_HOME", cache)
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("stderr: {}", String::from_utf8_lossy(&out.stderr));
    }
    out
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn version() {
    let t = TempDir::new("version");
    let o = run(&["--version"], &t.0);
    assert!(o.status.success());
    assert_eq!(
        stdout(&o).trim(),
        format!("pxlv {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn bad_option_prints_usage() {
    let t = TempDir::new("usage");
    let o = run(&["--no-such-option"], &t.0);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("usage: pxlv"));
}

#[test]
fn bench_scan_counts_images() {
    let t = TempDir::new("scan");
    let dir = fixture(&t.0);
    let dir = dir.to_str().unwrap();
    let o = run(&["--bench-scan", dir], &t.0);
    assert!(o.status.success());
    // Images only (the text file is skipped; broken files still count).
    assert!(
        stdout(&o).starts_with("5 images in 1 dirs"),
        "{}",
        stdout(&o)
    );
    let o = run(&["--bench-scan", dir, "-r", "-d"], &t.0);
    assert!(o.status.success());
    assert!(
        stdout(&o).starts_with("6 images in 2 dirs"),
        "{}",
        stdout(&o)
    );
}

#[test]
fn bench_thumbs_fills_the_cache() {
    let t = TempDir::new("thumbs");
    let dir = fixture(&t.0);
    let cache = t.0.join("cache");
    let o = run(&["--bench-thumbs", dir.to_str().unwrap()], &cache);
    assert!(o.status.success());
    // Four decodable images; the broken one fails without aborting the run.
    assert!(stdout(&o).starts_with("4 thumbnails"), "{}", stdout(&o));
    let pngs = std::fs::read_dir(cache.join("thumbnails/normal"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "png")
        })
        .count();
    assert_eq!(pngs, 4);
    // The failure is recorded too (freedesktop "fail" directory), so the
    // second run doesn't retry it.
    assert!(cache.join("thumbnails/fail").is_dir());
    let o = run(&["--bench-thumbs", dir.to_str().unwrap()], &cache);
    assert!(stdout(&o).starts_with("4 thumbnails"), "{}", stdout(&o));
}
