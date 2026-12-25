//! "Open with…": the applications registered for a file type, and starting
//! them. Linux reads `.desktop` files and `mimeapps.list` itself (`linux.rs`),
//! macOS asks `NSWorkspace` (`macos.rs`).

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crossbeam_channel::Receiver;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(all(test, target_os = "linux"))]
pub use linux::tests::Apps as AppsFixture;
pub use platform::{Env, Launcher};

#[derive(Clone, Debug)]
pub struct Application {
    pub name: String,
    /// The default for the (first) file type.
    pub default: bool,
    pub launcher: Launcher,
}

/// MIME type of a listed image, by extension, followed by its aliases.
pub fn mime_types(path: &Path) -> &'static [&'static str] {
    let ext = path.extension().unwrap_or_default().as_bytes();
    match ext.to_ascii_lowercase().as_slice() {
        b"jpg" | b"jpeg" | b"jpe" | b"jfif" => &["image/jpeg", "image/jpg", "image/pjpeg"],
        b"png" => &["image/png", "image/x-png"],
        b"webp" => &["image/webp"],
        b"avif" => &["image/avif", "image/avif-sequence"],
        b"gif" => &["image/gif"],
        b"bmp" => &[
            "image/bmp",
            "image/x-bmp",
            "image/x-MS-bmp",
            "image/x-ms-bmp",
        ],
        b"tif" | b"tiff" => &["image/tiff"],
        _ => &[],
    }
}

/// One file of each type among `paths`.
pub fn samples<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let mut seen: Vec<&[&str]> = vec![];
    let mut out = vec![];
    for p in paths {
        let t = mime_types(p);
        if !seen.contains(&t) {
            seen.push(t);
            out.push(p.clone());
        }
    }
    out
}

/// Look up the applications that open all of `samples`, the default first.
pub fn find(
    env: Env,
    samples: Vec<PathBuf>,
    notify: impl FnOnce() + Send + 'static,
) -> Receiver<Vec<Application>> {
    in_background(move || platform::applications(&env, &samples), notify)
}

/// Modification time (ns) and size.
type Stamp = (i64, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.size()))
}

pub type Stamps = HashMap<PathBuf, Stamp>;

pub struct Opened {
    pub app: String,
    pub result: Result<(), String>,
    /// The files as they were before the application started.
    pub stamps: Stamps,
}

pub fn open(
    app: Application,
    files: Vec<PathBuf>,
    notify: impl FnOnce() + Send + 'static,
) -> Receiver<Opened> {
    let run = move || Opened {
        stamps: files
            .iter()
            .filter_map(|p| Some((p.clone(), stamp(p)?)))
            .collect(),
        result: app.launcher.open(&files),
        app: app.name,
    };
    in_background(run, notify)
}

/// Those of `stamps` whose files changed, with their new stamps. `changed` is
/// called for each on the background thread.
pub fn find_changed(
    stamps: Stamps,
    changed: impl Fn(&Path) + Send + 'static,
    notify: impl FnOnce() + Send + 'static,
) -> Receiver<Stamps> {
    let run = move || {
        let mut out = Stamps::new();
        for (path, old) in stamps {
            if let Some(new) = stamp(&path).filter(|s| *s != old) {
                changed(&path);
                out.insert(path, new);
            }
        }
        out
    };
    in_background(run, notify)
}

fn in_background<T: Send + 'static>(
    run: impl FnOnce() -> T + Send + 'static,
    notify: impl FnOnce() + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("openwith".into())
        .spawn(move || {
            let _ = tx.send(run());
            notify();
        })
        .expect("spawn openwith thread");
    rx
}
