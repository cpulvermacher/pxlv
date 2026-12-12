//! File sizes of a listing, for the status bar (current file, total).
//!
//! The scan never stats files (names only, from `getdents64`), so sizes are
//! counted separately on background threads: one directory fd per folder
//! and an `fstatat` per name, in parallel chunks. The running total is
//! visible while counting; dropping the job cancels it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::Receiver;
use rayon::prelude::*;

use crate::scan::{DirFd, Listing};

/// Sizes of all files of one listing.
pub struct Sizes {
    pub listing_id: u64,
    /// Per listing index (0 if the file couldn't be stat'ed).
    pub per_file: Vec<u64>,
    pub total: u64,
}

impl Sizes {
    /// The sizes after `Listing::retain(new_id, keep)`, without restating.
    pub fn retain(&self, new_id: u64, keep: impl Fn(usize) -> bool) -> Sizes {
        let per_file: Vec<u64> = self
            .per_file
            .iter()
            .enumerate()
            .filter(|&(i, _)| keep(i))
            .map(|(_, &s)| s)
            .collect();
        Sizes {
            listing_id: new_id,
            total: per_file.iter().sum(),
            per_file,
        }
    }
}

pub struct SizeJob {
    pub listing_id: u64,
    /// Bytes counted so far.
    pub counted: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    pub rx: Receiver<Sizes>,
}

/// Files per parallel chunk (also the cancel / progress granularity).
const CHUNK: usize = 2048;

impl SizeJob {
    pub fn start(listing: Arc<Listing>, notify: impl Fn() + Send + 'static) -> SizeJob {
        let counted = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (c, x, id) = (counted.clone(), cancel.clone(), listing.id);
        std::thread::Builder::new()
            .name("sizes".into())
            .spawn(move || {
                if let Some(per_file) = count(&listing, &c, &x) {
                    let total = per_file.iter().sum();
                    let _ = tx.send(Sizes {
                        listing_id: id,
                        per_file,
                        total,
                    });
                    notify();
                }
            })
            .expect("spawn sizes thread");
        SizeJob {
            listing_id: id,
            counted,
            cancel,
            rx,
        }
    }
}

impl Drop for SizeJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Stat every file of `listing`; `None` if cancelled.
fn count(listing: &Listing, counted: &AtomicU64, cancel: &AtomicBool) -> Option<Vec<u64>> {
    let mut sizes = vec![0u64; listing.len()];
    sizes
        .par_chunks_mut(CHUNK)
        .enumerate()
        .try_for_each(|(c, chunk)| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let start = c * CHUNK;
            // Entries of one directory are contiguous: one fd per run.
            let mut fd: Option<(usize, Option<DirFd>)> = None;
            let mut sum = 0;
            for (k, size) in chunk.iter_mut().enumerate() {
                let i = start + k;
                let d = listing.dir_index(i);
                if fd.as_ref().is_none_or(|(cur, _)| *cur != d) {
                    fd = Some((d, DirFd::open(listing.dir(i)).ok()));
                }
                if let Some((_, Some(dir))) = &fd {
                    *size = dir.size_of(listing.name_bytes(i));
                    sum += *size;
                }
            }
            counted.fetch_add(sum, Ordering::Relaxed);
            Some(())
        })?;
    Some(sizes)
}

/// Format a byte count with binary units ("3.4 MiB").
pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_binary_units() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(1023), "1023 B");
        assert_eq!(fmt_size(1024), "1.0 KiB");
        assert_eq!(fmt_size(3_565_158), "3.4 MiB");
        assert_eq!(fmt_size(4_402_341_478), "4.1 GiB");
    }

    #[test]
    fn retain_drops_removed_files() {
        let s = Sizes {
            listing_id: 1,
            per_file: vec![10, 20, 30],
            total: 60,
        };
        let r = s.retain(2, |i| i != 1);
        assert_eq!((r.listing_id, r.per_file, r.total), (2, vec![10, 30], 40));
    }
}
