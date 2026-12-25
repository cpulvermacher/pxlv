//! "Open with…": the applications registered for a file type, and starting
//! them. Linux reads `.desktop` files and `mimeapps.list` itself (`linux.rs`),
//! macOS asks `NSWorkspace` (`macos.rs`).

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Files remembered to notice changes.
pub const MAX_WATCHED: usize = 10_000;

pub type Stamps = HashMap<PathBuf, Stamp>;

pub struct Opened {
    pub app: String,
    pub result: Result<(), String>,
    /// The files it was started with, as they were before.
    pub stamps: Stamps,
}

pub fn open(
    app: Application,
    files: Vec<PathBuf>,
    notify: impl FnOnce() + Send + 'static,
) -> Receiver<Opened> {
    let run = move || {
        let watched = &files[..files.len().min(MAX_WATCHED)];
        let stamps: Vec<_> = watched.iter().map(|p| (p, stamp(p))).collect();
        let (opened, result) = app.launcher.open(&files);
        Opened {
            stamps: stamps
                .into_iter()
                .take(opened)
                .filter_map(|(p, s)| Some((p.clone(), s?)))
                .collect(),
            result,
            app: app.name,
        }
    };
    in_background(run, notify)
}

/// Not modified within the last second (or in the future).
fn settled(stamp: Stamp) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    !(0..1_000_000_000).contains(&(now - stamp.0))
}

/// Sends those of `stamps` whose files changed, with their new stamps, once
/// they are completely written. `changed` is called for each before that, on
/// the background thread. Stops when the receiver is dropped.
pub fn find_changed(
    stamps: Arc<Stamps>,
    changed: impl Fn(&Path) + Send + 'static,
    notify: impl Fn() + Send + 'static,
) -> Receiver<Stamps> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let check = move || {
        let mut writing: Vec<(&PathBuf, Option<Stamp>)> = stamps
            .iter()
            .filter(|(p, old)| stamp(p).is_some_and(|s| s != **old))
            .map(|(p, _)| (p, None))
            .collect();
        let start = Instant::now();
        while !writing.is_empty() && start.elapsed() < Duration::from_secs(60) {
            let mut done = Stamps::new();
            writing.retain_mut(|(path, last)| {
                let now = stamp(path);
                match now {
                    Some(s) if settled(s) || *last == now => {
                        changed(path);
                        done.insert(path.to_path_buf(), s);
                        false
                    }
                    _ => {
                        *last = now;
                        true
                    }
                }
            });
            if !done.is_empty() {
                if tx.send(done).is_err() {
                    return;
                }
                notify();
            }
            if !writing.is_empty() {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    };
    std::thread::Builder::new()
        .name("openwith".into())
        .spawn(check)
        .expect("spawn openwith thread");
    rx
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_reported_once_written() {
        let path = std::env::temp_dir().join(format!("pxlv-changed-{}", std::process::id()));
        std::fs::write(&path, b"old").unwrap();
        let old = Stamps::from([(path.clone(), stamp(&path).unwrap())]);
        let check = |s: &Stamps| find_changed(Arc::new(s.clone()), |_| {}, || {});
        assert!(check(&old).recv().is_err());

        let mut size = 3;
        let rx = check(&Stamps::from([(path.clone(), (0, 0))]));
        for _ in 0..15 {
            size += 1;
            std::fs::write(&path, vec![0; size]).unwrap();
            assert!(rx.try_recv().is_err());
            std::thread::sleep(Duration::from_millis(100));
        }
        let new = rx.recv().unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(new[&path].1, size as u64);
    }
}
