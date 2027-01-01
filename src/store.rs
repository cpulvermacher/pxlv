//! GPU-side caches for thumbnails and full images, fed by background pools.
//!
//! All pixel conversion happens on worker threads; the UI thread only hands
//! finished `ColorImage`s to egui, and limits how many it uploads per frame so
//! scrolling never stutters.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{ColorImage, TextureHandle, TextureOptions};
use lru::LruCache;

use crate::decode::{self, Target};
use crate::pool::{Job, Pool};
use crate::scan::Listing;
use crate::thumbs::{Flavor, ThumbCache, ThumbOutcome};

/// Stable key for an image: hash of its full path.
pub fn key_for(listing: &Listing, i: usize) -> u64 {
    key(listing.dir(i), listing.name_bytes(i))
}

/// The same for a full path.
pub fn key_for_path(path: &Path) -> u64 {
    let dir = path.parent().unwrap_or(Path::new(""));
    key(dir, path.file_name().unwrap_or_default().as_bytes())
}

fn key(dir: &Path, name: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dir.as_os_str().as_bytes().hash(&mut h);
    name.hash(&mut h);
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

struct ThumbMsg {
    key: u64,
    generation: u64,
    flavor: Flavor,
    img: Option<ColorImage>,
}

/// How often each image was forgotten because its file changed. Results of
/// jobs from before that are dropped.
#[derive(Default)]
struct Generations(HashMap<u64, u64>);

impl Generations {
    fn get(&self, key: u64) -> u64 {
        self.0.get(&key).copied().unwrap_or(0)
    }
    fn next(&mut self, key: u64) {
        *self.0.entry(key).or_default() += 1;
    }
}

pub struct ThumbStore {
    pool: Pool<ThumbMsg>,
    cache: Arc<ThumbCache>,
    tex: LruCache<u64, Thumb>,
    failed: HashSet<u64>,
    generations: Generations,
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
            generations: Generations::default(),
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
        while let Some((_, msg)) = self.pool.try_recv() {
            let ThumbMsg {
                key,
                generation,
                flavor,
                img,
            } = msg;
            if flavor != self.flavor || generation != self.generations.get(key) {
                continue;
            }
            match img {
                Some(img) => {
                    let size = img.resolution();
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
    /// Load it again when it is next needed (the file changed).
    pub fn forget(&mut self, key: u64) {
        self.tex.pop(&key);
        self.failed.remove(&key);
        self.generations.next(key);
        self.sig = None;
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
            let generation = self.generations.get(key);
            // Another job than one still running for the old file or size.
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (key, generation, flavor).hash(&mut h);
            let id = h.finish();
            jobs.push((
                id,
                Box::new(move || ThumbMsg {
                    key,
                    generation,
                    flavor,
                    img: match cache.get(&path, flavor) {
                        ThumbOutcome::Ok(img) => Some(to_color_image(img)),
                        ThumbOutcome::Failed => None,
                    },
                }),
            ));
        }
        self.pool.set_jobs(jobs);
    }
}

// ---------------------------------------------------------------- full images

/// A decoded image as textures, largest first: only the size that was needed
/// when it was requested, or the full resolution with a mip pyramid.
/// egui-wgpu does not generate mipmaps, so we build our own levels to avoid
/// aliasing when large photos are shown downscaled.
pub struct Full {
    pub levels: Vec<(TextureHandle, [usize; 2])>,
    /// Level 0 has the highest resolution available.
    full_res: bool,
    /// All levels are there: good for any zoom.
    pub complete: bool,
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

    /// Pick the smallest level that is at least `px_w` wide (physical px, less
    /// up to 1 px of rounding).
    pub fn level_for(&self, px_w: f32) -> &TextureHandle {
        let mut best = &self.levels[0].0;
        for (t, s) in &self.levels {
            if s[0] as f32 + 1.0 > px_w {
                best = t;
            } else {
                break;
            }
        }
        best
    }

    /// Sharp enough for `target`, and not so large that it would alias.
    fn suits(&self, target: Target) -> bool {
        // The long side: the short one can round to the same size.
        let (w, h) = target.size(self.orig[0], self.orig[1]);
        let need = w.max(h) as usize;
        let have = self.levels[0].1[0].max(self.levels[0].1[1]);
        self.complete || ((have >= need || self.full_res) && have <= need * 2)
    }
}

pub enum FullEntry {
    Ready(Full),
    Failed(String),
}

/// A decoded image ready for upload.
struct Decoded {
    levels: Vec<ColorImage>,
    full_res: bool,
    complete: bool,
    orig: [u32; 2],
    /// Animation frames with their durations (seconds).
    frames: Vec<(ColorImage, f64)>,
}

struct FullMsg {
    key: u64,
    generation: u64,
    result: Result<Decoded, String>,
}

/// What the viewer needs from the `FullStore`.
#[derive(Clone, PartialEq)]
pub struct FullRequest {
    /// Images to load, most important (the current one) first.
    pub order: Vec<usize>,
    /// Size they are shown at.
    pub target: Target,
    /// `target` is not changing at the moment (zooming, resizing).
    pub steady: bool,
    /// Load everything for the current image, not only `target`.
    pub complete: bool,
}

pub struct FullStore {
    pool: Pool<FullMsg>,
    entries: LruCache<u64, FullEntry>,
    generations: Generations,
    bytes: usize,
    budget: usize,
    max_tex: u32,
    /// Last request, to skip unchanged ones; `None` after an image arrived.
    last: Option<(u64, FullRequest)>,
    /// Keys of the last request.
    wanted: Vec<u64>,
}

/// Long side of the smallest pyramid level.
const MIN_LEVEL: u32 = 1024;

fn build_pyramid(img: decode::Rgba) -> Vec<ColorImage> {
    let mut levels = Vec::new();
    let (mut w, mut h) = (img.width, img.height);
    let mut cur = image::RgbaImage::from_raw(w, h, img.pixels).unwrap();
    loop {
        levels.push(ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            cur.as_raw(),
        ));
        if w.max(h) <= MIN_LEVEL {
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

fn load(path: &Path, max_tex: u32, target: Target) -> Result<Decoded, String> {
    let data = decode::read_file(path)?;
    let target = match target {
        // Zoomed out: many may be visible, and all their frames are kept.
        Target::Scale(z) if z < 1.0 => target,
        _ if decode::is_gif(&data) => Target::Full,
        _ => target,
    };
    let d = decode::decode_view(&data, max_tex, target)?;
    let small = d.image.width.max(d.image.height) <= MIN_LEVEL;
    let complete = target == Target::Full || (d.full_res && small);
    Ok(Decoded {
        full_res: d.full_res,
        complete,
        orig: [d.orig_width, d.orig_height],
        frames: d
            .frames
            .into_iter()
            .map(|(f, dur)| (to_color_image(f), dur.as_secs_f64()))
            .collect(),
        levels: if complete {
            build_pyramid(d.image)
        } else {
            vec![to_color_image(d.image)]
        },
    })
}

impl FullStore {
    pub fn new(ctx: &egui::Context, max_tex: u32) -> Self {
        let c = ctx.clone();
        FullStore {
            pool: Pool::new("image", 2, 0, move || c.request_repaint()),
            entries: LruCache::unbounded(),
            generations: Generations::default(),
            bytes: 0,
            budget: 1024 << 20,
            max_tex,
            last: None,
            wanted: vec![],
        }
    }

    /// Upload at most one decoded image per frame (they can be large). Images
    /// that are no longer wanted are dropped, so that they don't delay others.
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Some((_, msg)) = self.pool.try_recv() {
            self.last = None;
            if msg.generation == self.generations.get(msg.key) && self.wanted.contains(&msg.key) {
                self.insert(ctx, msg.key, msg.result);
                self.evict();
                break;
            }
        }
        if self.pool.ready() > 0 {
            ctx.request_repaint();
        }
    }

    fn insert(&mut self, ctx: &egui::Context, key: u64, result: Result<Decoded, String>) {
        let old = match self.entries.peek(&key) {
            Some(FullEntry::Ready(f)) => Some(f),
            _ => None,
        };
        let entry = match result {
            Ok(d) => {
                if !d.complete && old.is_some_and(|f| f.complete) {
                    return; // a smaller size that was still in progress
                }
                let mut levels: Vec<_> = d
                    .levels
                    .into_iter()
                    .map(|img| {
                        let size = img.resolution();
                        (ctx.load_texture("image", img, TextureOptions::LINEAR), size)
                    })
                    .collect();
                // Keep the level on screen, so the picture doesn't change.
                if d.complete
                    && let Some(old) = old
                {
                    for (tex, size) in &old.levels {
                        if levels.iter().all(|(_, s)| s[0] != size[0]) {
                            levels.push((tex.clone(), *size));
                        }
                    }
                    levels.sort_by_key(|(_, s)| std::cmp::Reverse(s[0]));
                }
                let mut bytes: usize = levels.iter().map(|(_, s)| s[0] * s[1] * 4).sum();
                let cycle = d.frames.iter().map(|(_, d)| d).sum();
                let frames = d
                    .frames
                    .into_iter()
                    .map(|(img, d)| {
                        bytes += img.resolution()[0] * img.resolution()[1] * 4;
                        (ctx.load_texture("frame", img, TextureOptions::LINEAR), d)
                    })
                    .collect();
                self.bytes += bytes;
                FullEntry::Ready(Full {
                    levels,
                    full_res: d.full_res,
                    complete: d.complete,
                    frames,
                    cycle,
                    orig: d.orig,
                    bytes,
                })
            }
            Err(e) => FullEntry::Failed(e),
        };
        if let Some((_, FullEntry::Ready(f))) = self.entries.push(key, entry) {
            self.bytes -= f.bytes;
        }
    }

    fn evict(&mut self) {
        // Never evict the most recently wanted images.
        while self.bytes > self.budget && self.entries.len() > self.wanted.len().max(1) {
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

    /// Load it again when it is next needed (the file changed).
    pub fn forget(&mut self, key: u64) {
        if let Some(FullEntry::Ready(f)) = self.entries.pop(&key) {
            self.bytes -= f.bytes;
        }
        self.generations.next(key);
        self.last = None;
    }

    #[cfg(test)]
    pub fn wanted(&self) -> usize {
        self.wanted.len()
    }

    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.pool.pending()
    }

    /// Decoded images that were not uploaded yet.
    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.pool.ready()
    }

    /// Load the requested images at the size they are shown at. The current
    /// one is loaded completely if `req.complete`, or if it was loaded for a
    /// size that no longer suits (zoomed in).
    pub fn request(&mut self, listing: &Listing, req: FullRequest) {
        if self
            .last
            .as_ref()
            .is_some_and(|(id, r)| *id == listing.id && *r == req)
        {
            return;
        }
        let keys: Vec<u64> = req.order.iter().map(|&i| key_for(listing, i)).collect();
        // Touch wanted entries in reverse so the first is most recently used.
        for k in keys.iter().rev() {
            self.entries.promote(k);
        }
        let mut jobs = Vec::with_capacity(keys.len());
        let mut complete_later = None;
        for (n, (&i, &key)) in req.order.iter().zip(&keys).enumerate() {
            let current = n == 0;
            match self.entries.peek(&key) {
                None if current || req.steady => jobs.push(self.job(listing, i, key, req.target)),
                Some(FullEntry::Ready(f)) if !f.suits(req.target) => {
                    if current {
                        jobs.push(self.job(listing, i, key, Target::Full));
                    } else if req.steady {
                        jobs.push(self.job(listing, i, key, req.target));
                    }
                }
                Some(FullEntry::Ready(f)) if current && req.complete && !f.complete => {
                    complete_later = Some(self.job(listing, i, key, Target::Full));
                }
                _ => {}
            }
        }
        // After the neighbours, which may be needed any moment.
        jobs.extend(complete_later);
        self.wanted = keys;
        self.last = Some((listing.id, req));
        self.pool.set_jobs(jobs);
    }

    /// Nothing is shown: drop queued images.
    pub fn cancel(&mut self) {
        self.pool.set_jobs([]);
        self.last = None;
        self.wanted.clear();
    }

    /// Pool jobs are keyed by image and target: an image can be needed at
    /// another size while it is still being decoded.
    fn job(&self, listing: &Listing, i: usize, key: u64, target: Target) -> (u64, Job<FullMsg>) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let generation = self.generations.get(key);
        (key, generation).hash(&mut h);
        match target {
            Target::Full => 0u8.hash(&mut h),
            Target::Fit(w, hh) => (1u8, w.to_bits(), hh.to_bits()).hash(&mut h),
            Target::Scale(z) => (2u8, z.to_bits()).hash(&mut h),
        }
        let path = listing.path(i);
        let max_tex = self.max_tex;
        let job: Job<FullMsg> = Box::new(move || FullMsg {
            key,
            generation,
            result: load(&path, max_tex, target),
        });
        (h.finish(), job)
    }
}
