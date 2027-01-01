//! File operations: move to trash, delete permanently, move or copy to a
//! directory, rename, and undoing the last move, copy, trash or rename.
//!
//! Operations run on a background thread and report which entries were
//! processed, so the UI can update the listing without rescanning.
//! Moves never overwrite an existing file: same-filesystem moves use
//! `renameat2(RENAME_NOREPLACE)` (macOS: `renameatx_np(RENAME_EXCL)`);
//! cross-filesystem moves copy (preserving permissions and timestamps, so date
//! sorting is unaffected), fsync, and only then delete the source. Thumbnails in the shared cache are moved along or
//! removed.

use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crossbeam_channel::Receiver;

use crate::thumbs::ThumbCache;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpKind {
    Trash,
    Delete,
    Move(PathBuf),
    /// Copy into a directory, keeping names. Never overwrites; permissions
    /// and timestamps are preserved (date sorting).
    Copy(PathBuf),
    /// Undo of a copy: move the copies to the trash.
    UndoCopy,
    /// New path for each item, in item order. Renames stay in the same
    /// directory and never overwrite; when a new name is another item's
    /// current name (swaps, shifted numbering), that item goes through a
    /// temporary name first.
    Rename(Arc<Vec<PathBuf>>),
    /// Undo of a move or rename: put each item back at the given path (in
    /// item order). Never overwrites.
    Restore(Arc<Vec<PathBuf>>),
    /// Undo of a trash: put each item back at the given original path (in
    /// item order). Never overwrites.
    Untrash(Arc<Vec<PathBuf>>),
    /// Rename a directory (the single item) to this path in the same parent.
    /// Never overwrites. `undo` marks the undo of an earlier directory rename.
    RenameDir {
        to: PathBuf,
        undo: bool,
    },
}

impl OpKind {
    pub fn verb(&self) -> &'static str {
        match self {
            OpKind::Trash => "Moving to trash",
            OpKind::Delete => "Deleting",
            OpKind::Move(_) => "Moving",
            OpKind::Copy(_) => "Copying",
            OpKind::Rename(_) | OpKind::RenameDir { undo: false, .. } => "Renaming",
            OpKind::RenameDir { undo: true, .. } => "Undoing",
            OpKind::Restore(_) | OpKind::Untrash(_) | OpKind::UndoCopy => "Undoing",
        }
    }
}

/// Files being dragged from the grid (drag-and-drop payload).
pub struct DragFiles {
    pub listing_id: u64,
    pub items: Vec<(usize, PathBuf)>,
}

pub struct OpResult {
    /// Listing indices that were processed successfully.
    pub done: Vec<usize>,
    /// Rename and undo: the new path of each `done` entry.
    pub new_paths: Vec<PathBuf>,
    /// Move, copy, rename, trash: (original path, current path) of each
    /// processed file, for undo (copy: the copy). Trashed files keep their
    /// original path here.
    pub undo: Vec<(PathBuf, PathBuf)>,
    pub errors: Vec<String>,
    pub cancelled: bool,
}

pub struct OpJob {
    pub kind: OpKind,
    pub listing_id: u64,
    pub total: usize,
    pub progress: Arc<AtomicUsize>,
    pub cancel: Arc<AtomicBool>,
    pub rx: Receiver<OpResult>,
}

impl OpJob {
    pub fn start(
        kind: OpKind,
        listing_id: u64,
        items: Vec<(usize, PathBuf)>,
        thumbs: Arc<ThumbCache>,
        notify: impl Fn() + Send + 'static,
    ) -> OpJob {
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let total = items.len();
        let (k, p, c) = (kind.clone(), progress.clone(), cancel.clone());
        std::thread::Builder::new()
            .name("fileop".into())
            .spawn(move || {
                let r = run(&k, items, &thumbs, &p, &c);
                let _ = tx.send(r);
                notify();
            })
            .expect("spawn fileop thread");
        OpJob {
            kind,
            listing_id,
            total,
            progress,
            cancel,
            rx,
        }
    }
}

fn run(
    kind: &OpKind,
    items: Vec<(usize, PathBuf)>,
    thumbs: &ThumbCache,
    progress: &AtomicUsize,
    cancel: &AtomicBool,
) -> OpResult {
    let mut res = OpResult {
        done: Vec::with_capacity(items.len()),
        new_paths: Vec::new(),
        undo: Vec::new(),
        errors: Vec::new(),
        cancelled: false,
    };
    match kind {
        OpKind::Rename(targets) => {
            rename_all(&items, targets, thumbs, progress, cancel, &mut res);
            return res;
        }
        // Undoing a rename: back to the old names in the same directory, with
        // the same handling of swapped names.
        OpKind::Restore(targets)
            if items
                .iter()
                .zip(targets.iter())
                .all(|((_, p), t)| p.parent() == t.parent()) =>
        {
            rename_all(&items, targets, thumbs, progress, cancel, &mut res);
            return res;
        }
        OpKind::Untrash(targets) => {
            untrash_all(&items, targets, progress, cancel, &mut res);
            return res;
        }
        OpKind::RenameDir { to, .. } => {
            for (i, from) in &items {
                match rename_dir(from, to) {
                    Ok(()) => {
                        res.done.push(*i);
                        res.new_paths.push(to.clone());
                        res.undo.push((from.clone(), to.clone()));
                    }
                    Err(e) => res.errors.push(format!("{}: {e}", file_name(from))),
                }
                progress.fetch_add(1, Ordering::Relaxed);
            }
            return res;
        }
        _ => {}
    }
    for (k, (i, path)) in items.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        let r = match kind {
            OpKind::Trash | OpKind::UndoCopy => trash_file(&path).map(|trashed| {
                thumbs.remove(&path);
                res.undo.push((path.clone(), trashed));
            }),
            OpKind::Copy(dir) => copy_file(&path, dir)
                .map_err(|e| e.to_string())
                .map(|dest| {
                    thumbs.remove(&dest); // left over from an earlier file
                    res.undo.push((path.clone(), dest));
                }),
            OpKind::Delete => fs::remove_file(&path)
                .map_err(|e| e.to_string())
                .map(|()| thumbs.remove(&path)),
            OpKind::Move(dir) => move_file(&path, dir)
                .map_err(|e| e.to_string())
                .map(|dest| {
                    thumbs.relocate(&path, &dest);
                    res.undo.push((path.clone(), dest));
                }),
            // Undoing a move: back into the original directory.
            OpKind::Restore(targets) => {
                let target = &targets[k];
                match target.parent() {
                    Some(dir) if target.file_name() == path.file_name() => move_file(&path, dir)
                        .map_err(|e| e.to_string())
                        .map(|dest| {
                            thumbs.relocate(&path, &dest);
                            res.new_paths.push(dest);
                        }),
                    _ => Err(format!("cannot move back to {}", target.display())),
                }
            }
            OpKind::Rename(_) | OpKind::Untrash(_) | OpKind::RenameDir { .. } => unreachable!(),
        };
        match r {
            Ok(()) => res.done.push(i),
            Err(e) => res.errors.push(format!("{}: {e}", file_name(&path))),
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }
    res
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

#[cfg(target_os = "linux")]
fn trash_file(path: &Path) -> Result<PathBuf, String> {
    trash::delete(path)
        .map(|()| path.to_path_buf())
        .map_err(|e| e.to_string())
}

/// Returns where the file ended up in the trash.
#[cfg(target_os = "macos")]
fn trash_file(path: &Path) -> Result<PathBuf, String> {
    use objc2_foundation::{NSFileManager, NSURL};
    use std::os::unix::ffi::OsStringExt;
    use std::ptr::NonNull;
    let c = cstr(path).map_err(|e| e.to_string())?;
    // SAFETY: valid NUL-terminated path.
    let url = unsafe {
        NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
            NonNull::new(c.as_ptr().cast_mut()).unwrap(),
            false,
            None,
        )
    };
    let mut out = None;
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, Some(&mut out))
        .map_err(|e| e.localizedDescription().to_string())?;
    let out = out.ok_or("no path in trash")?;
    // SAFETY: NUL-terminated, valid as long as `out`.
    let bytes = unsafe { CStr::from_ptr(out.fileSystemRepresentation().as_ptr()) };
    Ok(PathBuf::from(std::ffi::OsString::from_vec(
        bytes.to_bytes().to_vec(),
    )))
}

/// Restore `targets[k]` from the trash: the most recently trashed file that
/// came from there. Never overwrites.
#[cfg(target_os = "linux")]
fn untrash_all(
    items: &[(usize, PathBuf)],
    targets: &[PathBuf],
    progress: &AtomicUsize,
    cancel: &AtomicBool,
    res: &mut OpResult,
) {
    use std::collections::HashMap;
    let trashed = match trash::os_limited::list() {
        Ok(t) => t,
        Err(e) => {
            res.errors.push(format!("cannot read the trash: {e}"));
            return;
        }
    };
    let wanted: HashMap<&Path, usize> = targets
        .iter()
        .enumerate()
        .map(|(k, p)| (p.as_path(), k))
        .collect();
    let mut found: Vec<Option<trash::TrashItem>> = vec![None; items.len()];
    for t in trashed {
        let orig = t.original_path();
        if let Some(&k) = wanted.get(orig.as_path())
            && found[k]
                .as_ref()
                .is_none_or(|f| f.time_deleted <= t.time_deleted)
        {
            found[k] = Some(t);
        }
    }
    for (((i, _), path), t) in items.iter().zip(targets).zip(found) {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        let r = match t {
            None => Err("no longer in the trash".to_string()),
            Some(t) => trash::os_limited::restore_all([t]).map_err(|e| match e {
                trash::Error::RestoreCollision { .. } => "already exists".to_string(),
                e => e.to_string(),
            }),
        };
        match r {
            Ok(()) => {
                res.done.push(*i);
                res.new_paths.push(path.clone());
            }
            Err(e) => res.errors.push(format!("{}: {e}", file_name(path))),
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }
}

/// Move each trashed file (`items[k].1`) back to `targets[k]`. Never
/// overwrites.
#[cfg(target_os = "macos")]
fn untrash_all(
    items: &[(usize, PathBuf)],
    targets: &[PathBuf],
    progress: &AtomicUsize,
    cancel: &AtomicBool,
    res: &mut OpResult,
) {
    for ((i, trashed), path) in items.iter().zip(targets) {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        match rename_noreplace(trashed, path) {
            Ok(()) => {
                res.done.push(*i);
                res.new_paths.push(path.clone());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => res
                .errors
                .push(format!("{}: no longer in the trash", file_name(path))),
            Err(e) => res.errors.push(format!("{}: {e}", file_name(path))),
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }
}

/// Rename `items[k].1` to `targets[k]` (same directory). See `OpKind::Rename`.
fn rename_all(
    items: &[(usize, PathBuf)],
    targets: &[PathBuf],
    thumbs: &ThumbCache,
    progress: &AtomicUsize,
    cancel: &AtomicBool,
    res: &mut OpResult,
) {
    use std::collections::HashSet;
    let sources: HashSet<&Path> = items.iter().map(|(_, p)| p.as_path()).collect();
    // Phase 1: move items whose new name is still taken by another item out
    // of the way.
    let mut from: Vec<Option<PathBuf>> = Vec::with_capacity(items.len());
    for (k, ((_, src), dst)) in items.iter().zip(targets).enumerate() {
        if dst != src && sources.contains(dst.as_path()) {
            let tmp = src.with_file_name(format!(".pxlv-rename-{}-{k}.tmp", std::process::id()));
            match rename_noreplace(src, &tmp) {
                Ok(()) => {
                    thumbs.relocate(src, &tmp);
                    from.push(Some(tmp));
                }
                Err(e) => {
                    res.errors.push(format!("{}: {e}", file_name(src)));
                    from.push(None);
                }
            }
        } else {
            from.push(Some(src.clone()));
        }
    }
    // Phase 2: final names. Direct renames first: they free the names the
    // temporarily renamed items are waiting for.
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&k| from[k].as_ref().is_some_and(|f| *f != items[k].1));
    for k in order {
        let ((i, src), dst) = (&items[k], &targets[k]);
        let Some(from) = from[k].clone() else {
            progress.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let cancelled = cancel.load(Ordering::Relaxed);
        res.cancelled |= cancelled;
        let r = if cancelled {
            Err(io::Error::other("cancelled"))
        } else if from == *dst {
            Ok(()) // name unchanged
        } else {
            rename_noreplace(&from, dst)
        };
        match r {
            Ok(()) => {
                if src != dst {
                    thumbs.relocate(&from, dst);
                    res.undo.push((src.clone(), dst.clone()));
                }
                res.done.push(*i);
                res.new_paths.push(dst.clone());
            }
            Err(e) => {
                // Put a temporarily renamed file back.
                if from != *src {
                    if rename_noreplace(&from, src).is_err() {
                        res.errors.push(format!(
                            "{}: {e}; left as {}",
                            file_name(src),
                            file_name(&from)
                        ));
                        progress.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    thumbs.relocate(&from, src);
                }
                if !cancelled {
                    res.errors.push(format!("{}: {e}", file_name(src)));
                }
            }
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }
}

/// Raw `renameat` that fails with `EEXIST` instead of replacing `new`.
fn renameat_excl(fd: i32, old: &CStr, new: &CStr) -> i32 {
    // SAFETY: NUL-terminated names; `fd` is a directory fd or `AT_FDCWD`.
    #[cfg(target_os = "linux")]
    let r = unsafe { libc::renameat2(fd, old.as_ptr(), fd, new.as_ptr(), libc::RENAME_NOREPLACE) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let r = unsafe { libc::renameatx_np(fd, old.as_ptr(), fd, new.as_ptr(), libc::RENAME_EXCL) };
    r
}

/// Raw `rename` that fails with `EEXIST` instead of replacing `to`.
fn rename_excl(from: &Path, to: &Path) -> io::Result<i32> {
    Ok(renameat_excl(libc::AT_FDCWD, &cstr(from)?, &cstr(to)?))
}

/// `rename(from, to)` that fails instead of replacing an existing `to`.
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let err = match rename_excl(from, to)? {
        0 => return Ok(()),
        _ => io::Error::last_os_error(),
    };
    match err.raw_os_error() {
        Some(libc::EEXIST) if is_case_change(from, to) => fs::rename(from, to),
        Some(libc::EEXIST) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists",
        )),
        // Filesystem without RENAME_NOREPLACE support (some FUSE/NFS).
        Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {
            if fs::symlink_metadata(to).is_ok() && !is_case_change(from, to) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "already exists",
                ));
            }
            fs::rename(from, to)
        }
        _ => Err(err),
    }
}

/// Whether `to` names the same file as `from` with a name differing only in
/// case (case-insensitive filesystems, e.g. the macOS default), so renaming
/// changes just the case. Distinct case-variant hard links on a
/// case-sensitive filesystem are not told apart.
pub fn is_case_change(from: &Path, to: &Path) -> bool {
    let (Some(a), Some(b)) = (from.file_name(), to.file_name()) else {
        return false;
    };
    if from.parent() != to.parent() || !names_differ_in_case(a, b) {
        return false;
    }
    match (fs::symlink_metadata(from), fs::symlink_metadata(to)) {
        (Ok(x), Ok(y)) => (x.dev(), x.ino()) == (y.dev(), y.ino()),
        _ => false,
    }
}

fn names_differ_in_case(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => a != b && a.to_lowercase() == b.to_lowercase(),
        _ => a != b && a.as_bytes().eq_ignore_ascii_case(b.as_bytes()),
    }
}

/// Rename `from` to `to` within the same parent, relative to one handle on
/// the parent so both names resolve in the same directory. Never overwrites.
fn rename_dir(from: &Path, to: &Path) -> io::Result<()> {
    let (Some(parent), Some(old), Some(new)) = (from.parent(), from.file_name(), to.file_name())
    else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    if to.parent() != Some(parent) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    #[cfg(target_os = "macos")]
    let flags = libc::O_DIRECTORY;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(parent)?;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&dir);
    let (old, new) = (cstr(Path::new(old))?, cstr(Path::new(new))?);
    if renameat_excl(fd, &old, &new) == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    // SAFETY: valid fd and NUL-terminated name; `st` is written by fstatat.
    let stat_at = |name: &CStr| unsafe {
        let mut st = std::mem::zeroed::<libc::stat>();
        (libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0)
            .then_some((st.st_dev, st.st_ino))
    };
    let case_change = || {
        names_differ_in_case(from.file_name().unwrap(), to.file_name().unwrap())
            && stat_at(&old).is_some()
            && stat_at(&old) == stat_at(&new)
    };
    let plain_rename = || {
        // SAFETY: as above.
        if unsafe { libc::renameat(fd, old.as_ptr(), fd, new.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    match err.raw_os_error() {
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) if case_change() => plain_rename(),
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists",
        )),
        // Filesystem without RENAME_NOREPLACE support (some FUSE/NFS). A plain
        // rename can only replace an empty directory, not a file.
        Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {
            if stat_at(&new).is_some() && !case_change() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "already exists",
                ));
            }
            plain_rename()
        }
        _ => Err(err),
    }
}

/// New file name for `path` from a batch-rename `template`: `{name}` is the
/// current name without its extension, `{ext}` the extension including the
/// dot (empty if there is none).
pub fn apply_template(template: &str, path: &Path) -> Result<String, String> {
    let utf8 = |s: &std::ffi::OsStr| {
        s.to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{}: name is not valid UTF-8", file_name(path)))
    };
    let stem = path.file_stem().map(utf8).transpose()?.unwrap_or_default();
    let ext = match path.extension() {
        Some(e) => format!(".{}", utf8(e)?),
        None => String::new(),
    };
    let name = template.replace("{name}", &stem).replace("{ext}", &ext);
    check_name(&name)?;
    Ok(name)
}

/// Whether `name` is usable as a file name.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name == "." || name == ".." {
        Err("Name is empty".into())
    } else if name.contains('/') || name.contains('\0') {
        Err("Name must not contain \"/\"".into())
    } else {
        Ok(())
    }
}

fn cstr(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

/// Move `src` into directory `dir`, keeping its name. Never overwrites.
/// Returns the destination path.
pub fn move_file(src: &Path, dir: &Path) -> io::Result<PathBuf> {
    let name = src
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let dest = dir.join(name);
    if dest == src {
        return Err(io::Error::other("source and destination are the same"));
    }
    let err = match rename_excl(src, &dest)? {
        0 => return Ok(dest),
        _ => io::Error::last_os_error(),
    };
    match err.raw_os_error() {
        Some(libc::EEXIST) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists in destination",
        )),
        Some(libc::EXDEV) => copy_then_remove(src, &dest).map(|()| dest),
        // Filesystem without RENAME_NOREPLACE support (some FUSE/NFS).
        Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {
            if fs::symlink_metadata(&dest).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "already exists in destination",
                ));
            }
            match fs::rename(src, &dest) {
                Ok(()) => Ok(dest),
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                    copy_then_remove(src, &dest).map(|()| dest)
                }
                Err(e) => Err(e),
            }
        }
        _ => Err(err),
    }
}

/// Copy `src` into directory `dir`, keeping its name. Never overwrites.
/// Returns the destination path.
pub fn copy_file(src: &Path, dir: &Path) -> io::Result<PathBuf> {
    let name = src
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let dest = dir.join(name);
    if dest == src {
        return Err(io::Error::other("source and destination are the same"));
    }
    copy_to(src, &dest)?;
    Ok(dest)
}

fn copy_then_remove(src: &Path, dest: &Path) -> io::Result<()> {
    copy_to(src, dest)?;
    fs::remove_file(src)
}

/// Copy `src` to the new file `dest` (never overwrites), with permissions and
/// timestamps, fsynced, and checked to be complete.
fn copy_to(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::metadata(src)?;
    let mut input = fs::File::open(src)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true) // never overwrite
        .mode(meta.permissions().mode() & 0o7777)
        .open(dest)
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => {
                io::Error::new(e.kind(), "already exists in destination")
            }
            _ => e,
        })?;
    // `dest` is ours from here on: remove it on errors.
    let res = (|| {
        io::copy(&mut input, &mut out)?;
        out.set_times(
            fs::FileTimes::new()
                .set_accessed(meta.accessed()?)
                .set_modified(meta.modified()?),
        )?;
        out.sync_all()
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(dest);
        return Err(e);
    }
    // Paranoia: make sure we copied everything (before a move deletes the
    // source).
    if fs::metadata(dest)?.size() != meta.size() {
        let _ = fs::remove_file(dest);
        return Err(io::Error::other("copy is incomplete"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_never_overwrites() {
        let d = std::env::temp_dir().join(format!("pxlv-move-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("dst")).unwrap();
        fs::write(d.join("a.jpg"), b"aaa").unwrap();
        fs::write(d.join("b.jpg"), b"new").unwrap();
        fs::write(d.join("dst/b.jpg"), b"old").unwrap();

        assert_eq!(
            move_file(&d.join("a.jpg"), &d.join("dst")).unwrap(),
            d.join("dst/a.jpg")
        );
        assert!(!d.join("a.jpg").exists());
        assert_eq!(fs::read(d.join("dst/a.jpg")).unwrap(), b"aaa");

        let e = move_file(&d.join("b.jpg"), &d.join("dst")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(d.join("dst/b.jpg")).unwrap(), b"old");
        assert!(d.join("b.jpg").exists());

        assert!(move_file(&d.join("dst/a.jpg"), &d.join("dst")).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_dir_never_overwrites() {
        let d = std::env::temp_dir().join(format!("pxlv-renamedir-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("a/x")).unwrap();
        fs::create_dir_all(d.join("empty")).unwrap();
        fs::write(d.join("file"), b"keep").unwrap();

        for taken in ["empty", "file"] {
            let e = rename_dir(&d.join("a"), &d.join(taken)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        }
        assert!(d.join("empty").is_dir());
        assert_eq!(fs::read(d.join("file")).unwrap(), b"keep");
        assert!(rename_dir(&d.join("a"), &d.join("empty/b")).is_err());

        rename_dir(&d.join("a"), &d.join("b")).unwrap();
        assert!(d.join("b/x").is_dir() && !d.join("a").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn failed_copy_keeps_existing_file() {
        let d = std::env::temp_dir().join(format!("pxlv-failcopy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("dst")).unwrap();
        fs::write(d.join("dst/a.jpg"), b"old").unwrap();
        // Can be stat'ed but not opened, also by root.
        let _socket = std::os::unix::net::UnixListener::bind(d.join("a.jpg")).unwrap();

        assert!(copy_file(&d.join("a.jpg"), &d.join("dst")).is_err());
        assert_eq!(fs::read(d.join("dst/a.jpg")).unwrap(), b"old");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_never_overwrites_and_keeps_mtime() {
        let d = std::env::temp_dir().join(format!("pxlv-copyfile-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("dst")).unwrap();
        fs::write(d.join("a.jpg"), b"aaa").unwrap();
        fs::write(d.join("b.jpg"), b"new").unwrap();
        fs::write(d.join("dst/b.jpg"), b"old").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(d.join("a.jpg"))
            .unwrap()
            .set_modified(old)
            .unwrap();

        let dest = copy_file(&d.join("a.jpg"), &d.join("dst")).unwrap();
        assert_eq!(dest, d.join("dst/a.jpg"));
        assert_eq!(fs::read(&dest).unwrap(), b"aaa");
        assert!(d.join("a.jpg").exists());
        assert_eq!(fs::metadata(&dest).unwrap().modified().unwrap(), old);

        let e = copy_file(&d.join("b.jpg"), &d.join("dst")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(d.join("dst/b.jpg")).unwrap(), b"old");
        assert!(copy_file(&d.join("a.jpg"), &d).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn case_only_renames() {
        let d = std::env::temp_dir().join(format!("pxlv-case-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("dir")).unwrap();
        fs::write(d.join("a.jpg"), b"a").unwrap();
        let names = || {
            let mut v: Vec<String> = fs::read_dir(&d)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };

        rename_noreplace(&d.join("a.jpg"), &d.join("A.jpg")).unwrap();
        rename_dir(&d.join("dir"), &d.join("Dir")).unwrap();
        assert_eq!(names(), ["A.jpg", "Dir"]);

        // A different file whose name differs only in case (case-sensitive
        // filesystems) is never replaced.
        if fs::File::create_new(d.join("a.jpg")).is_ok() {
            let e = rename_noreplace(&d.join("a.jpg"), &d.join("A.jpg")).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(d.join("A.jpg")).unwrap(), b"a");
        }
        let _ = fs::remove_dir_all(&d);
    }

    fn rename(items: &[PathBuf], targets: &[PathBuf]) -> OpResult {
        let items: Vec<(usize, PathBuf)> = items.iter().cloned().enumerate().collect();
        let mut res = OpResult {
            done: vec![],
            new_paths: vec![],
            undo: vec![],
            errors: vec![],
            cancelled: false,
        };
        let thumbs = ThumbCache::with_base(std::env::temp_dir().join("pxlv-rename-thumbs"));
        rename_all(
            &items,
            targets,
            &thumbs,
            &AtomicUsize::new(0),
            &AtomicBool::new(false),
            &mut res,
        );
        res
    }

    #[test]
    fn rename_swaps_shifts_and_never_overwrites() {
        let d = std::env::temp_dir().join(format!("pxlv-rename-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = |n: &str| d.join(n);
        for (n, c) in [
            ("a", "A"),
            ("b", "B"),
            ("1", "one"),
            ("2", "two"),
            ("x", "X"),
            ("keep", "K"),
        ] {
            fs::write(p(n), c).unwrap();
        }
        // Swap a <-> b, shift 1 -> 2 -> 3, and x -> keep (taken by a file
        // outside the batch: must fail and leave both untouched).
        let res = rename(
            &[p("a"), p("b"), p("1"), p("2"), p("x")],
            &[p("b"), p("a"), p("2"), p("3"), p("keep")],
        );
        let mut done = res.done.clone();
        done.sort();
        assert_eq!(done, vec![0, 1, 2, 3]);
        assert_eq!(res.errors.len(), 1, "{:?}", res.errors);
        assert_eq!(fs::read_to_string(p("a")).unwrap(), "B");
        assert_eq!(fs::read_to_string(p("b")).unwrap(), "A");
        assert_eq!(fs::read_to_string(p("2")).unwrap(), "one");
        assert_eq!(fs::read_to_string(p("3")).unwrap(), "two");
        assert!(!p("1").exists());
        assert_eq!(fs::read_to_string(p("x")).unwrap(), "X");
        assert_eq!(fs::read_to_string(p("keep")).unwrap(), "K");
        // No temporary files left behind.
        assert_eq!(fs::read_dir(&d).unwrap().count(), 6);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_template() {
        let t = |tpl, f| apply_template(tpl, Path::new(f));
        assert_eq!(t("{name}{ext}", "/d/img.jpg").unwrap(), "img.jpg");
        assert_eq!(t("x_{name}_y{ext}", "/d/img.jpg").unwrap(), "x_img_y.jpg");
        assert_eq!(t("{name}.jpeg", "/d/img.jpg").unwrap(), "img.jpeg");
        assert_eq!(
            t("{name}{name}{ext}", "/d/a.tar.gz").unwrap(),
            "a.tara.tar.gz"
        );
        assert_eq!(t("{name}{ext}", "/d/noext").unwrap(), "noext");
        assert_eq!(t("{name}", "/d/img.jpg").unwrap(), "img");
        assert!(t("", "/d/noext").is_err());
        assert!(t("a/{name}", "/d/img.jpg").is_err());
        let bad = std::ffi::OsStr::from_bytes(b"/d/bad\xff.jpg");
        assert!(apply_template("{name}{ext}", Path::new(bad)).is_err());
        assert!(check_name("..").is_err());
        assert!(check_name(" ok ").is_ok());
    }

    #[test]
    fn cross_device_copy_preserves_mtime() {
        let d = std::env::temp_dir().join(format!("pxlv-copy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let src = d.join("s.jpg");
        fs::write(&src, b"hello").unwrap();
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(t)
            .unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap();

        copy_then_remove(&src, &d.join("t.jpg")).unwrap();
        let m = fs::metadata(d.join("t.jpg")).unwrap();
        assert_eq!(m.modified().unwrap(), t);
        assert_eq!(m.permissions().mode() & 0o777, 0o640);
        assert!(!src.exists());

        fs::write(&src, b"x").unwrap();
        assert!(copy_then_remove(&src, &d.join("t.jpg")).is_err());
        assert_eq!(fs::read(d.join("t.jpg")).unwrap(), b"hello");
        assert!(src.exists());
        let _ = fs::remove_dir_all(&d);
    }
}
