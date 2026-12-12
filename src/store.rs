//! GPU-side caches for thumbnails and full images, fed by background pools.
//!
//! All pixel conversion happens on worker threads; the UI thread only hands
//! finished `ColorImage`s to egui, and limits how many it uploads per frame so
//! scrolling never stutters.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{ColorImage, TextureHandle, TextureOptions};
use lru::LruCache;

use crate::decode;
use crate::pool::{Job, Pool};
use crate::scan::Listing;
use crate::thumbs::{Flavor, ThumbCache, ThumbOutcome};

/// Stable key for an image: hash of its full path.
pub fn key_for(listing: &Listing, i: usize) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    listing.dir(i).as_os_str().as_bytes().hash(&mut h);
    listing.name_bytes(i).hash(&mut h);
    h.finish()
}

fn to_color_image(img: decode::Rgba) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.pixels)
}

// ---------------------------------------------------------------- thumbnails

pub struct Thumb {
    pub tex: TextureHandle,
    pub size: [usize; 2],
}

type ThumbMsg = (Flavor, Option<ColorImage>);

pub struct ThumbStore {
    pool: Pool<ThumbMsg>,
    cache: Arc<ThumbCache>,
    tex: LruCache<u64, Thumb>,
    failed: HashSet<u64>,
    pub flavor: Flavor,
    sig: Option<(u64, usize, usize, Flavor)>,
}

impl ThumbStore {
    pub fn new(ctx: &egui::Context, cache: ThumbCache) -> Self {
        let threads = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .saturating_sub(1)
            .max(1);
        let c = ctx.clone();
        ThumbStore {
            pool: Pool::new("thumb", threads, 10, move || c.request_repaint()),
            cache: Arc::new(cache),
            tex: LruCache::new(NonZeroUsize::new(3000).unwrap()),
            failed: HashSet::new(),
            flavor: Flavor::Normal,
            sig: None,
        }
    }

    pub fn cache(&self) -> Arc<ThumbCache> {
        self.cache.clone()
    }

    pub fn set_flavor(&mut self, f: Flavor) {
        if f != self.flavor {
            self.flavor = f;
            self.tex.clear();
            self.failed.clear();
            self.sig = None;
        }
    }

    /// Upload finished thumbnails, within a small per-frame time budget.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let t0 = Instant::now();
        while let Ok((key, (flavor, img))) = self.pool.rx.try_recv() {
            if flavor != self.flavor {
                continue;
            }
            match img {
                Some(img) => {
                    let size = img.size;
                    let tex = ctx.load_texture("thumb", img, TextureOptions::LINEAR);
                    self.tex.put(key, Thumb { tex, size });
                }
                None => {
                    self.failed.insert(key);
                }
            }
            if t0.elapsed() > Duration::from_millis(4) {
                ctx.request_repaint();
                break;
            }
        }
    }

    pub fn get(&mut self, key: u64) -> Option<&Thumb> {
        self.tex.get(&key)
    }
    pub fn peek(&self, key: u64) -> Option<&Thumb> {
        self.tex.peek(&key)
    }
    pub fn is_failed(&self, key: u64) -> bool {
        self.failed.contains(&key)
    }
    pub fn pending(&self) -> usize {
        self.pool.pending()
    }

    /// Request thumbnails for `order` (indices into `listing`, most important
    /// first). Only re-queues when the visible window actually changed.
    pub fn request(&mut self, listing: &Arc<Listing>, order: &[usize], sig_range: (usize, usize)) {
        let sig = (listing.id, sig_range.0, sig_range.1, self.flavor);
        if self.sig == Some(sig) {
            return;
        }
        self.sig = Some(sig);
        // Make sure the cache can hold everything we ask for.
        if order.len() * 2 > self.tex.cap().get() {
            self.tex.resize(NonZeroUsize::new(order.len() * 2).unwrap());
        }
        let flavor = self.flavor;
        let mut jobs: Vec<(u64, Job<ThumbMsg>)> = Vec::with_capacity(order.len());
        for &i in order {
            let key = key_for(listing, i);
            if self.tex.contains(&key) || self.failed.contains(&key) {
                // Touch so prefetched items aren't evicted before visible ones.
                self.tex.promote(&key);
                continue;
            }
            let path: PathBuf = listing.path(i);
            let cache = self.cache.clone();
            jobs.push((
                key,
                Box::new(move || match cache.get(&path, flavor) {
                    ThumbOutcome::Ok(img) => (flavor, Some(to_color_image(img))),
                    ThumbOutcome::Failed => (flavor, None),
                }),
            ));
        }
        self.pool.set_jobs(jobs);
    }
}

// ---------------------------------------------------------------- full images

/// A decoded image as a pyramid of textures (level 0 = full resolution).
/// egui-wgpu does not generate mipmaps, so we build our own levels to avoid
/// aliasing when large photos are shown downscaled.
pub struct Full {
    pub levels: Vec<(TextureHandle, [usize; 2])>,
    /// Animated GIF: one texture per frame with its duration (no pyramid).
    frames: Vec<(TextureHandle, f64)>,
    /// Sum of the frame durations (seconds).
    cycle: f64,
    pub orig: [u32; 2],
    bytes: usize,
}

impl Full {
    /// Animation frame to show at time `t` (seconds) and the time until the
    /// next one; `None` for still images.
    pub fn frame_at(&self, t: f64) -> Option<(&TextureHandle, f64)> {
        if self.frames.is_empty() || self.cycle <= 0.0 {
            return None;
        }
        let mut pos = t.rem_euclid(self.cycle);
        for (tex, d) in &self.frames {
            if pos < *d {
                return Some((tex, d - pos));
            }
            pos -= d;
        }
        let (tex, d) = self.frames.last()?;
        Some((tex, *d))
    }

    /// Pick the smallest level that is at least `px_w` wide (physical px).
    pub fn level_for(&self, px_w: f32) -> &TextureHandle {
        let mut best = &self.levels[0].0;
        for (t, s) in &self.levels {
            if s[0] as f32 >= px_w {
                best = t;
            } else {
                break;
            }
        }
        best
    }
}

pub enum FullEntry {
    Ready(Full),
    Failed(String),
}

/// A decoded image ready for upload: pyramid levels, original size, and
/// animation frames with their durations (seconds).
type Decoded = (Vec<ColorImage>, [u32; 2], Vec<(ColorImage, f64)>);

struct FullMsg {
    result: Result<Decoded, String>,
}

pub struct FullStore {
    pool: Pool<FullMsg>,
    entries: LruCache<u64, FullEntry>,
    bytes: usize,
    budget: usize,
    max_tex: u32,
    sig: Vec<u64>,
}

fn build_pyramid(img: decode::Rgba) -> Vec<ColorImage> {
    let mut levels = Vec::new();
    let (mut w, mut h) = (img.width, img.height);
    let mut cur = image::RgbaImage::from_raw(w, h, img.pixels).unwrap();
    loop {
        levels.push(ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            cur.as_raw(),
        ));
        if w.max(h) <= 1024 {
            break;
        }
        let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
        cur = match decode::fit_within(cur, nw, nh) {
            Ok(c) => c,
            Err(_) => break,
        };
        (w, h) = cur.dimensions();
    }
    levels
}

impl FullStore {
    pub fn new(ctx: &egui::Context, max_tex: u32) -> Self {
        let c = ctx.clone();
        FullStore {
            pool: Pool::new("image", 2, 0, move || c.request_repaint()),
            entries: LruCache::unbounded(),
            bytes: 0,
            budget: 1024 << 20,
            max_tex,
            sig: vec![],
        }
    }

    /// Upload at most one decoded image per frame (they can be large).
    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Ok((key, msg)) = self.pool.rx.try_recv() {
            let entry = match msg.result {
                Ok((imgs, orig, anim)) => {
                    let mut bytes = 0;
                    let levels = imgs
                        .into_iter()
                        .map(|img| {
                            let size = img.size;
                            bytes += size[0] * size[1] * 4;
                            (ctx.load_texture("image", img, TextureOptions::LINEAR), size)
                        })
                        .collect();
                    let cycle = anim.iter().map(|(_, d)| d).sum();
                    let frames = anim
                        .into_iter()
                        .map(|(img, d)| {
                            bytes += img.size[0] * img.size[1] * 4;
                            (ctx.load_texture("frame", img, TextureOptions::LINEAR), d)
                        })
                        .collect();
                    self.bytes += bytes;
                    FullEntry::Ready(Full {
                        levels,
                        frames,
                        cycle,
                        orig,
                        bytes,
                    })
                }
                Err(e) => FullEntry::Failed(e),
            };
            if let Some((_, FullEntry::Ready(f))) = self.entries.push(key, entry) {
                self.bytes -= f.bytes;
            }
            self.evict();
            if !self.pool.rx.is_empty() {
                ctx.request_repaint();
            }
        }
    }

    fn evict(&mut self) {
        // Never evict the most recently wanted images.
        while self.bytes > self.budget && self.entries.len() > self.sig.len().max(1) {
            match self.entries.pop_lru() {
                Some((_, FullEntry::Ready(f))) => self.bytes -= f.bytes,
                Some(_) => {}
                None => break,
            }
        }
    }

    pub fn get(&mut self, key: u64) -> Option<&FullEntry> {
        self.entries.get(&key)
    }
    pub fn peek(&self, key: u64) -> Option<&FullEntry> {
        self.entries.peek(&key)
    }

    /// Request full images (most important first).
    pub fn request(&mut self, listing: &Listing, order: &[usize]) {
        let keys: Vec<u64> = order.iter().map(|&i| key_for(listing, i)).collect();
        if keys == self.sig {
            return;
        }
        // Touch wanted entries in reverse so the first is most recently used.
        for k in keys.iter().rev() {
            self.entries.promote(k);
        }
        let max_tex = self.max_tex;
        let jobs: Vec<(u64, Job<FullMsg>)> = order
            .iter()
            .zip(&keys)
            .filter(|(_, k)| !self.entries.contains(k))
            .map(|(&i, &k)| {
                let path = listing.path(i);
                let job: Job<FullMsg> = Box::new(move || {
                    let result = decode::read_file(&path)
                        .and_then(|d| decode::decode_full(&d, max_tex))
                        .map(|d| {
                            let orig = [d.orig_width, d.orig_height];
                            let frames = d
                                .frames
                                .into_iter()
                                .map(|(f, dur)| {
                                    let img = ColorImage::from_rgba_unmultiplied(
                                        [f.width as usize, f.height as usize],
                                        &f.pixels,
                                    );
                                    (img, dur.as_secs_f64())
                                })
                                .collect();
                            (build_pyramid(d.image), orig, frames)
                        });
                    FullMsg { result }
                });
                (k, job)
            })
            .collect();
        self.sig = keys;
        self.pool.set_jobs(jobs);
    }
}
