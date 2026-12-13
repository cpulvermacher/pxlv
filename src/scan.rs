//! Fast directory scanning.
//!
//! Design goals for directories with millions of entries:
//! * Read directories with raw `getdents64` and a large buffer, copying names
//!   straight into one arena — no per-entry heap allocation, and no `stat`
//!   calls when sorting by name (file type comes from `d_type`; only symlinks
//!   and `DT_UNKNOWN` are stat'ed).
//! * When sorting by date, modification times are fetched with `fstatat`
//!   relative to the open directory fd, in parallel.
//! * Store the listing compactly: one shared byte arena plus a small
//!   fixed-size record per file, so 1M files cost ~45 MB.
//! * Sort in parallel. Directories (in recursive mode, and in the folder
//!   tree) use the same order as files, applied hierarchically: siblings are
//!   sorted, then each directory is followed by its subdirectories.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::Mutex;
use rayon::prelude::*;

use crate::natsort::natural_cmp;

/// File extensions (lower-case) that we can decode.
pub const IMAGE_EXTS: &[&[u8]] = &[
    b"jpg", b"jpeg", b"jpe", b"jfif", b"png", b"webp", b"avif", b"gif", b"bmp", b"tif", b"tiff",
];

pub fn is_image_name(name: &[u8]) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let ext = &name[dot + 1..];
    if ext.is_empty() || ext.len() > 4 {
        return false;
    }
    IMAGE_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    /// Modification time.
    Date,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort {
            key: SortKey::Name,
            descending: false,
        }
    }
}

impl Sort {
    /// Compare two items by (mtime, name) according to this sort order.
    /// mtime is ignored for name sorting.
    pub fn cmp(&self, a_mtime: i64, a_name: &[u8], b_mtime: i64, b_name: &[u8]) -> CmpOrdering {
        let o = match self.key {
            SortKey::Name => natural_cmp(a_name, b_name),
            SortKey::Date => a_mtime
                .cmp(&b_mtime)
                .then_with(|| natural_cmp(a_name, b_name)),
        };
        if self.descending { o.reverse() } else { o }
    }
}

/// An open directory file descriptor.
pub struct DirFd(i32);

impl DirFd {
    pub fn open(dir: &Path) -> std::io::Result<DirFd> {
        let cpath = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: plain libc call with a valid, NUL-terminated path.
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(DirFd(fd))
    }

    /// (device, inode) of the directory itself, to detect symlink loops.
    pub fn id(&self) -> Option<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.0, &mut st) } != 0 {
            return None;
        }
        Some((st.st_dev as u64, st.st_ino as u64))
    }

    /// Modification time of the directory itself (ns since the epoch).
    pub fn mtime(&self) -> i64 {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.0, &mut st) } != 0 {
            return 0;
        }
        st.st_mtime * 1_000_000_000 + st.st_mtime_nsec
    }

    /// Modification time of `name` in this directory (following symlinks),
    /// in ns since the epoch, or 0 if it can't be stat'ed.
    pub fn mtime_of(&self, name: &[u8]) -> i64 {
        let Ok(c) = CString::new(name) else { return 0 };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(self.0, c.as_ptr(), &mut st, 0) } != 0 {
            return 0;
        }
        st.st_mtime * 1_000_000_000 + st.st_mtime_nsec
    }

    /// Size of `name` in this directory (following symlinks), or 0 if it
    /// can't be stat'ed.
    pub fn size_of(&self, name: &[u8]) -> u64 {
        let Ok(c) = CString::new(name) else { return 0 };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(self.0, c.as_ptr(), &mut st, 0) } != 0 {
            return 0;
        }
        st.st_size as u64
    }

    fn kind_of(&self, name: &[u8]) -> Kind {
        let Ok(c) = CString::new(name) else {
            return Kind::Other;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(self.0, c.as_ptr(), &mut st, 0) } != 0 {
            return Kind::Other;
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Dir,
            _ => Kind::Other,
        }
    }

    /// Read all entries with `getdents64` (macOS: `readdir`). Calls `f(name, kind)` for each
    /// entry except `.` and `..`. Symlinks and `DT_UNKNOWN` are resolved with
    /// `fstatat` (following links) so that links to images/directories work.
    pub fn read(&self, mut f: impl FnMut(&[u8], Kind)) -> std::io::Result<()> {
        self.read_while(|name, kind| {
            f(name, kind);
            true
        })
    }

    /// Like `read`, but stops as soon as `f` returns false.
    #[cfg(target_os = "linux")]
    pub fn read_while(&self, mut f: impl FnMut(&[u8], Kind) -> bool) -> std::io::Result<()> {
        // 1 MiB buffer: ~25k entries per syscall.
        const BUF: usize = 1 << 20;
        let mut buf: Vec<u64> = vec![0; BUF / 8]; // u64 for alignment
        loop {
            let n = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    self.0,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    BUF,
                )
            };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if n == 0 {
                break;
            }
            let bytes =
                unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n as usize) };
            let mut off = 0usize;
            while off < bytes.len() {
                // struct linux_dirent64 { u64 d_ino; i64 d_off; u16 d_reclen; u8 d_type; char d_name[]; }
                let reclen = u16::from_ne_bytes([bytes[off + 16], bytes[off + 17]]) as usize;
                let d_type = bytes[off + 18];
                let name_ptr = unsafe { bytes.as_ptr().add(off + 19) as *const libc::c_char };
                let name = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
                off += reclen;
                if let Some(kind) = self.classify(name, d_type)
                    && !f(name, kind)
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Like `read`, but stops as soon as `f` returns false. `readdir` on a
    /// duplicate of the fd (`closedir` closes it).
    #[cfg(target_os = "macos")]
    pub fn read_while(&self, mut f: impl FnMut(&[u8], Kind) -> bool) -> std::io::Result<()> {
        // SAFETY: plain libc calls; `dir` owns the duplicated fd.
        unsafe {
            let fd = libc::dup(self.0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let dir = libc::fdopendir(fd);
            if dir.is_null() {
                let e = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(e);
            }
            libc::rewinddir(dir);
            let res = loop {
                *libc::__error() = 0;
                let ent = libc::readdir(dir);
                if ent.is_null() {
                    break match *libc::__error() {
                        0 => Ok(()),
                        e => Err(std::io::Error::from_raw_os_error(e)),
                    };
                }
                let name = CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes();
                if let Some(kind) = self.classify(name, (*ent).d_type)
                    && !f(name, kind)
                {
                    break Ok(());
                }
            };
            libc::closedir(dir);
            res
        }
    }

    /// Kind of a directory entry, `None` for `.` and `..`.
    fn classify(&self, name: &[u8], d_type: u8) -> Option<Kind> {
        if name == b"." || name == b".." {
            return None;
        }
        Some(match d_type {
            libc::DT_REG => Kind::File,
            libc::DT_DIR => Kind::Dir,
            libc::DT_LNK | libc::DT_UNKNOWN => self.kind_of(name),
            _ => Kind::Other,
        })
    }
}

impl Drop for DirFd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// One file in a listing: index into `dirs` plus a slice of the name arena.
#[derive(Clone, Copy)]
struct Entry {
    dir: u32,
    name_off: u32,
    name_len: u32,
    /// ns since the epoch; only valid if `Listing::has_mtime`.
    mtime: i64,
}

/// An immutable, sorted list of image files (possibly spanning many dirs).
pub struct Listing {
    pub root: PathBuf,
    pub recursive: bool,
    pub sort: Sort,
    /// Distinct directories, in display order.
    pub dirs: Arc<Vec<PathBuf>>,
    names: Arc<Vec<u8>>,
    entries: Vec<Entry>,
    has_mtime: bool,
    /// Unique id; changes whenever a new listing is produced.
    pub id: u64,
}

impl Listing {
    pub fn empty(root: PathBuf) -> Self {
        Listing {
            root,
            recursive: false,
            sort: Sort::default(),
            dirs: Arc::default(),
            names: Arc::default(),
            entries: vec![],
            has_mtime: false,
            id: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn name_bytes(&self, i: usize) -> &[u8] {
        let e = self.entries[i];
        &self.names[e.name_off as usize..(e.name_off + e.name_len) as usize]
    }
    pub fn name(&self, i: usize) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.name_bytes(i))
    }
    /// Index of entry `i`'s directory in `dirs` (entries of one directory
    /// are contiguous).
    pub fn dir_index(&self, i: usize) -> usize {
        self.entries[i].dir as usize
    }
    pub fn dir(&self, i: usize) -> &Path {
        &self.dirs[self.entries[i].dir as usize]
    }
    pub fn path(&self, i: usize) -> PathBuf {
        self.dir(i).join(OsStr::from_bytes(self.name_bytes(i)))
    }
    /// Modification time (ns since the epoch), if it was fetched while scanning.
    pub fn mtime(&self, i: usize) -> Option<i64> {
        self.has_mtime.then(|| self.entries[i].mtime)
    }
    /// Find a path (used once after a rescan to keep the selection).
    pub fn find(&self, path: &Path) -> Option<usize> {
        let parent = path.parent()?;
        let name = path.file_name()?.as_bytes();
        let d = self.dirs.iter().position(|d| d == parent)? as u32;
        // Entries of one dir are contiguous, and dirs are numbered in order.
        let start = self.entries.partition_point(|e| e.dir < d);
        let end = self.entries.partition_point(|e| e.dir <= d);
        (start..end).find(|&i| self.name_bytes(i) == name)
    }
    /// A copy of this listing with only the entries for which `keep` is true.
    pub fn retain(&self, id: u64, keep: impl Fn(usize) -> bool) -> Listing {
        let entries = (0..self.entries.len())
            .filter(|&i| keep(i))
            .map(|i| self.entries[i])
            .collect();
        Listing {
            root: self.root.clone(),
            recursive: self.recursive,
            sort: self.sort,
            dirs: self.dirs.clone(),
            names: self.names.clone(),
            entries,
            has_mtime: self.has_mtime,
            id,
        }
    }
}

/// Files found in one directory, before merging.
struct DirChunk {
    path: PathBuf,
    mtime: i64,
    names: Vec<u8>,
    /// (offset into `names`, len, mtime).
    files: Vec<(u32, u32, i64)>,
}

#[derive(Default)]
pub struct Progress {
    pub files: AtomicUsize,
    pub dirs: AtomicUsize,
}

/// Scan `root` (optionally recursively). Returns `None` if cancelled.
pub fn scan(
    root: &Path,
    recursive: bool,
    show_hidden: bool,
    sort: Sort,
    cancel: &AtomicBool,
    progress: &Progress,
    id: u64,
) -> Option<Listing> {
    let chunks: Mutex<Vec<DirChunk>> = Mutex::new(Vec::new());
    if recursive {
        // Directories already scanned, by (device, inode): symlinks to a
        // parent (or two links to one folder) would otherwise recurse
        // forever / list files twice.
        let visited = Mutex::new(HashSet::new());
        let ctx = RecCtx {
            show_hidden,
            sort,
            cancel,
            progress,
            out: &chunks,
            visited: &visited,
        };
        rayon::scope(|s| scan_dir_rec(s, root.to_path_buf(), &ctx));
    } else if let Some(c) = scan_one(root, show_hidden, sort, progress, None, |_| {}) {
        chunks.lock().push(c);
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut chunks = chunks.into_inner();

    // Directory order: hierarchical, with siblings ordered by `sort`.
    // Every directory between `root` and a chunk was scanned itself, so its
    // mtime is known (needed for date sorting).
    let dir_mtime: HashMap<&Path, i64> =
        chunks.iter().map(|c| (c.path.as_path(), c.mtime)).collect();
    // (chunk index, per-path-component (mtime, name) sort key)
    type DirKey<'a> = (usize, Vec<(i64, &'a [u8])>);
    let mut order: Vec<DirKey> = chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.files.is_empty())
        .map(|(i, c)| {
            let rel = c.path.strip_prefix(root).unwrap_or(Path::new(""));
            let mut prefix = root.to_path_buf();
            let key = rel
                .components()
                .map(|comp| {
                    prefix.push(comp);
                    (
                        dir_mtime.get(prefix.as_path()).copied().unwrap_or(0),
                        comp.as_os_str().as_bytes(),
                    )
                })
                .collect();
            (i, key)
        })
        .collect();
    order.par_sort_unstable_by(|(_, a), (_, b)| {
        for (x, y) in a.iter().zip(b) {
            let o = sort.cmp(x.0, x.1, y.0, y.1);
            if o != CmpOrdering::Equal {
                return o;
            }
        }
        a.len().cmp(&b.len()) // parent before children
    });
    let order: Vec<usize> = order.into_iter().map(|(i, _)| i).collect();
    drop(dir_mtime);

    // Files within each directory.
    chunks.par_iter_mut().for_each(|c| {
        let names = &c.names;
        let cmp = |a: &(u32, u32, i64), b: &(u32, u32, i64)| {
            let na = &names[a.0 as usize..(a.0 + a.1) as usize];
            let nb = &names[b.0 as usize..(b.0 + b.1) as usize];
            sort.cmp(a.2, na, b.2, nb)
        };
        if c.files.len() > 4096 {
            c.files.par_sort_unstable_by(cmp);
        } else {
            c.files.sort_unstable_by(cmp);
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    // Merge into a single arena, in directory order.
    let mut chunks: Vec<Option<DirChunk>> = chunks.into_iter().map(Some).collect();
    let total_files: usize = order
        .iter()
        .map(|&i| chunks[i].as_ref().unwrap().files.len())
        .sum();
    let total_bytes: usize = order
        .iter()
        .map(|&i| chunks[i].as_ref().unwrap().names.len())
        .sum();
    let mut names = Vec::with_capacity(total_bytes);
    let mut entries = Vec::with_capacity(total_files);
    let mut dirs = Vec::with_capacity(order.len());
    for (di, &ci) in order.iter().enumerate() {
        let c = chunks[ci].take().unwrap();
        let base = names.len() as u32;
        names.extend_from_slice(&c.names);
        entries.extend(c.files.iter().map(|&(o, l, m)| Entry {
            dir: di as u32,
            name_off: base + o,
            name_len: l,
            mtime: m,
        }));
        dirs.push(c.path);
    }
    Some(Listing {
        root: root.to_path_buf(),
        recursive,
        sort,
        dirs: Arc::new(dirs),
        names: Arc::new(names),
        entries,
        has_mtime: sort.key == SortKey::Date,
        id,
    })
}

/// Scan one directory. With `visited`, a directory seen before (same
/// device and inode, e.g. reached again through a symlink) is skipped.
fn scan_one(
    dir: &Path,
    show_hidden: bool,
    sort: Sort,
    progress: &Progress,
    visited: Option<&Mutex<HashSet<(u64, u64)>>>,
    mut on_subdir: impl FnMut(&[u8]),
) -> Option<DirChunk> {
    let fd = DirFd::open(dir).ok()?;
    if let Some(v) = visited
        && !v.lock().insert(fd.id()?)
    {
        return None;
    }
    progress.dirs.fetch_add(1, Ordering::Relaxed);
    let mut names = Vec::new();
    let mut files: Vec<(u32, u32, i64)> = Vec::new();
    let res = fd.read(|name, kind| {
        if !show_hidden && name.first() == Some(&b'.') {
            return;
        }
        match kind {
            Kind::File if is_image_name(name) => {
                files.push((names.len() as u32, name.len() as u32, 0));
                names.extend_from_slice(name);
                if files.len().is_multiple_of(4096) {
                    progress.files.fetch_add(4096, Ordering::Relaxed);
                }
            }
            Kind::Dir => on_subdir(name),
            _ => {}
        }
    });
    progress
        .files
        .fetch_add(files.len() % 4096, Ordering::Relaxed);
    res.ok()?;
    if sort.key == SortKey::Date {
        let stat =
            |f: &mut (u32, u32, i64)| f.2 = fd.mtime_of(&names[f.0 as usize..(f.0 + f.1) as usize]);
        if files.len() > 1024 {
            files.par_iter_mut().with_min_len(256).for_each(stat);
        } else {
            files.iter_mut().for_each(stat);
        }
    }
    Some(DirChunk {
        path: dir.to_path_buf(),
        mtime: fd.mtime(),
        names,
        files,
    })
}

/// Shared state of a recursive scan.
struct RecCtx<'a> {
    show_hidden: bool,
    sort: Sort,
    cancel: &'a AtomicBool,
    progress: &'a Progress,
    out: &'a Mutex<Vec<DirChunk>>,
    visited: &'a Mutex<HashSet<(u64, u64)>>,
}

fn scan_dir_rec<'s>(s: &rayon::Scope<'s>, dir: PathBuf, ctx: &'s RecCtx<'s>) {
    if ctx.cancel.load(Ordering::Relaxed) {
        return;
    }
    let mut subdirs: Vec<PathBuf> = Vec::new();
    let chunk = scan_one(
        &dir,
        ctx.show_hidden,
        ctx.sort,
        ctx.progress,
        Some(ctx.visited),
        |name| subdirs.push(dir.join(OsStr::from_bytes(name))),
    );
    if let Some(c) = chunk {
        ctx.out.lock().push(c);
    }
    for sd in subdirs {
        s.spawn(move |s| scan_dir_rec(s, sd, ctx));
    }
}

/// Some image directly in `dir` (the first one the directory lists, not the
/// first in sort order: no full scan). Gives up after `limit` entries.
pub fn first_image(dir: &Path, limit: usize) -> Option<PathBuf> {
    let fd = DirFd::open(dir).ok()?;
    let mut found = None;
    let mut seen = 0;
    let _ = fd.read_while(|name, kind| {
        seen += 1;
        if kind == Kind::File && name.first() != Some(&b'.') && is_image_name(name) {
            found = Some(dir.join(std::ffi::OsStr::from_bytes(name)));
            return false;
        }
        seen < limit
    });
    found
}

/// List the subdirectories of `dir` in `sort` order (for the folder tree).
pub fn list_subdirs(dir: &Path, show_hidden: bool, sort: Sort) -> Vec<(String, PathBuf)> {
    let Ok(fd) = DirFd::open(dir) else {
        return vec![];
    };
    let mut found: Vec<(Vec<u8>, i64)> = Vec::new();
    let _ = fd.read(|name, kind| {
        if kind == Kind::Dir && (show_hidden || name.first() != Some(&b'.')) {
            found.push((name.to_vec(), 0));
        }
    });
    if sort.key == SortKey::Date {
        for (name, m) in &mut found {
            *m = fd.mtime_of(name);
        }
    }
    found.sort_by(|a, b| sort.cmp(a.1, &a.0, b.1, &b.0));
    found
        .into_iter()
        .map(|(name, _)| {
            let path = dir.join(OsStr::from_bytes(&name));
            (String::from_utf8_lossy(&name).into_owned(), path)
        })
        .collect()
}

/// A background scan that can be cancelled by dropping/replacing it.
pub struct ScanJob {
    pub cancel: Arc<AtomicBool>,
    pub progress: Arc<Progress>,
    pub rx: crossbeam_channel::Receiver<Listing>,
    pub started: std::time::Instant,
}

impl ScanJob {
    pub fn start(
        root: PathBuf,
        recursive: bool,
        show_hidden: bool,
        sort: Sort,
        id: u64,
        on_done: impl FnOnce() + Send + 'static,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Progress::default());
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (c, p) = (cancel.clone(), progress.clone());
        std::thread::Builder::new()
            .name("scan".into())
            .spawn(move || {
                if let Some(l) = scan(&root, recursive, show_hidden, sort, &c, &p, id) {
                    let _ = tx.send(l);
                    on_done();
                }
            })
            .expect("spawn scan thread");
        ScanJob {
            cancel,
            progress,
            rx,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for ScanJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn ext_filter() {
        assert!(is_image_name(b"a.JPG"));
        assert!(is_image_name(b"x.y.avif"));
        assert!(!is_image_name(b"jpg"));
        assert!(!is_image_name(b"a.txt"));
        assert!(!is_image_name(b"a."));
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pxlv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn recursive_scan_survives_symlink_loops() {
        use std::os::unix::fs::symlink;
        let d = tmpdir("symlink-loops");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("top.jpg"), b"").unwrap();
        std::fs::write(d.join("a/one.jpg"), b"").unwrap();
        std::fs::write(d.join("a/b/two.jpg"), b"").unwrap();
        symlink(&d, d.join("a/b/to_root")).unwrap(); // loop to the root
        symlink("..", d.join("a/b/up")).unwrap(); // loop to the parent
        symlink(".", d.join("a/self")).unwrap(); // loop to itself
        symlink(d.join("a"), d.join("a_again")).unwrap(); // second path
        let p = Progress::default();
        let l = scan(
            &d,
            true,
            false,
            Sort::default(),
            &AtomicBool::new(false),
            &p,
            1,
        )
        .unwrap();
        // Every file exactly once, however many paths lead to it.
        let mut names: Vec<String> = (0..l.len()).map(|i| l.name(i).into_owned()).collect();
        names.sort();
        assert_eq!(names, ["one.jpg", "top.jpg", "two.jpg"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn first_image_skips_non_images() {
        let d = tmpdir("first-image");
        std::fs::create_dir(d.join("sub.jpg")).unwrap(); // a directory
        std::fs::write(d.join("notes.txt"), b"").unwrap();
        std::fs::write(d.join(".hidden.jpg"), b"").unwrap();
        assert_eq!(first_image(&d, 1000), None);
        std::fs::write(d.join("pic.PNG"), b"").unwrap();
        assert_eq!(first_image(&d, 1000), Some(d.join("pic.PNG")));
        // Gives up after `limit` entries (the image may come later).
        assert!(first_image(&d, 1).is_none_or(|p| p == d.join("pic.PNG")));
        assert_eq!(first_image(&d.join("missing"), 1000), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn set_mtime(p: &Path, secs: u64) {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let f = std::fs::File::options().read(true).open(p).unwrap();
        f.set_modified(t).unwrap();
    }

    const NAME: Sort = Sort {
        key: SortKey::Name,
        descending: false,
    };

    #[test]
    fn scan_and_find() {
        let d = tmpdir("scan-test");
        std::fs::create_dir_all(d.join("sub/deeper")).unwrap();
        std::fs::create_dir_all(d.join(".hidden")).unwrap();
        for n in ["img10.jpg", "img2.jpg", "img1.png", "notes.txt"] {
            std::fs::write(d.join(n), b"").unwrap();
        }
        std::fs::write(d.join("sub/a.webp"), b"").unwrap();
        std::fs::write(d.join("sub/deeper/b.avif"), b"").unwrap();
        std::fs::write(d.join(".hidden/c.jpg"), b"").unwrap();
        let cancel = AtomicBool::new(false);
        let p = Progress::default();

        let l = scan(&d, false, false, NAME, &cancel, &p, 1).unwrap();
        let names: Vec<_> = (0..l.len()).map(|i| l.name(i).into_owned()).collect();
        assert_eq!(names, ["img1.png", "img2.jpg", "img10.jpg"]);
        assert_eq!(l.find(&d.join("img10.jpg")), Some(2));
        assert_eq!(l.mtime(0), None);

        let l = scan(&d, true, false, NAME, &cancel, &p, 2).unwrap();
        let paths: Vec<_> = (0..l.len()).map(|i| l.path(i)).collect();
        assert_eq!(
            paths,
            [
                d.join("img1.png"),
                d.join("img2.jpg"),
                d.join("img10.jpg"),
                d.join("sub/a.webp"),
                d.join("sub/deeper/b.avif")
            ]
        );
        assert_eq!(l.find(&d.join("sub/deeper/b.avif")), Some(4));

        let r = l.retain(3, |i| i % 2 == 0);
        assert_eq!(
            (0..r.len()).map(|i| r.path(i)).collect::<Vec<_>>(),
            [
                d.join("img1.png"),
                d.join("img10.jpg"),
                d.join("sub/deeper/b.avif")
            ]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn date_sort_files_and_dirs() {
        let d = tmpdir("date-test");
        // Files: b oldest, c, a newest. Same mtime for x1/x2 -> by name.
        for (n, t) in [
            ("a.jpg", 3000),
            ("b.jpg", 1000),
            ("c.jpg", 2000),
            ("x2.jpg", 500),
            ("x1.jpg", 500),
        ] {
            std::fs::write(d.join(n), b"").unwrap();
            set_mtime(&d.join(n), t);
        }
        // Dirs: "old" older than "new", "new/inner" child of "new".
        for sub in ["new/inner", "old"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
            std::fs::write(d.join(sub).join("f.jpg"), b"").unwrap();
        }
        std::fs::write(d.join("new/f.jpg"), b"").unwrap();
        set_mtime(&d.join("new/inner"), 50);
        set_mtime(&d.join("new"), 200);
        set_mtime(&d.join("old"), 100);
        let cancel = AtomicBool::new(false);
        let p = Progress::default();

        let date = Sort {
            key: SortKey::Date,
            descending: false,
        };
        let l = scan(&d, false, false, date, &cancel, &p, 1).unwrap();
        let names: Vec<_> = (0..l.len()).map(|i| l.name(i).into_owned()).collect();
        assert_eq!(names, ["x1.jpg", "x2.jpg", "b.jpg", "c.jpg", "a.jpg"]);
        assert_eq!(l.mtime(4), Some(3000 * 1_000_000_000));

        let desc = Sort {
            key: SortKey::Date,
            descending: true,
        };
        let l = scan(&d, true, false, desc, &cancel, &p, 2).unwrap();
        let rel: Vec<_> = (0..l.len())
            .map(|i| l.path(i).strip_prefix(&d).unwrap().display().to_string())
            .collect();
        assert_eq!(
            rel,
            [
                "a.jpg",
                "c.jpg",
                "b.jpg",
                "x2.jpg",
                "x1.jpg",
                "new/f.jpg",
                "new/inner/f.jpg",
                "old/f.jpg"
            ]
        );

        let subs: Vec<_> = list_subdirs(&d, false, date)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(subs, ["old", "new"]);
        let subs: Vec<_> = list_subdirs(&d, false, NAME)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(subs, ["new", "old"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
