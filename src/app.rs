use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use egui::{AtomExt as _, DragAndDrop, Key, Modifiers, Popup, ThemePreference};

use crate::commands::{self, Cmd, Menu};
use crate::fileops::{self, DragFiles, OpJob, OpKind, OpResult};
use crate::grid::{GridState, grid_ui};
use crate::help;
use crate::marks::Marks;
use crate::openwith::{self, Application, Opened, Stamps};
use crate::scan::{Listing, ScanJob, Sort, SortKey};
use crate::scroll::Scroll;
use crate::store::{FullEntry, FullStore, ThumbStore, key_for, key_for_path};
use crate::thumbs::{Flavor, ThumbCache};
use crate::tree::DirTree;
use crate::viewer::{FitMode, Mode, ViewerState, ZoomReq};

#[derive(Clone, Copy)]
enum Sel {
    /// Clear the selection (plain navigation).
    Clear,
    /// Select the range from the anchor (Shift).
    Extend,
    /// Keep the selection unchanged (Ctrl).
    Keep,
}

enum Dialog {
    None,
    /// Move or copy to a folder (same dialog).
    Move {
        items: Vec<(usize, PathBuf)>,
        listing_id: u64,
        copy: bool,
        text: String,
        /// Edited by hand: folder names are completed.
        typed: bool,
        completion: DirCompletion,
        error: Option<String>,
        focus: bool,
    },
    ConfirmDelete {
        items: Vec<(usize, PathBuf)>,
        listing_id: u64,
    },
    OpenWith {
        files: Vec<PathBuf>,
        /// `None` until they are found.
        apps: Option<Vec<Application>>,
        rx: Receiver<Vec<Application>>,
        chosen: Option<usize>,
    },
    /// More files selected than "Open with…" takes.
    OpenWithTooMany,
    Help,
    Settings,
    Rename {
        items: Vec<(usize, PathBuf)>,
        listing_id: u64,
        /// The new name (one file) or name template (several files).
        text: String,
        /// `text` validated: the new path per item, or what's wrong.
        plan: Result<Arc<Vec<PathBuf>>, String>,
        focus: bool,
    },
    RenameDir {
        path: PathBuf,
        text: String,
        error: Option<String>,
        focus: bool,
    },
}

/// New paths for renaming `items` according to `text`: the new file name for
/// a single file, else a template where `{name}` is each file's name without
/// its extension and `{ext}` the extension with its dot. Errors on invalid or duplicate names; for a
/// single file also if the name is taken (batch collisions with other files
/// are reported when renaming, which never overwrites).
fn rename_plan(items: &[(usize, PathBuf)], text: &str) -> Result<Arc<Vec<PathBuf>>, String> {
    if let [(_, src)] = items {
        fileops::check_name(text)?;
        let dst = src.with_file_name(text);
        if dst != *src
            && std::fs::symlink_metadata(&dst).is_ok()
            && !fileops::is_case_change(src, &dst)
        {
            return Err(format!("\"{text}\" already exists"));
        }
        return Ok(Arc::new(vec![dst]));
    }
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for (_, src) in items {
        let dst = src.with_file_name(fileops::apply_template(text, src)?);
        if !seen.insert(dst.clone()) {
            return Err(format!(
                "Several files would be named \"{}\"",
                dst.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
        out.push(dst);
    }
    Ok(Arc::new(out))
}

/// The last undoable file operation (Ctrl+Z).
struct UndoRecord {
    kind: UndoKind,
    /// (original path, current path) of each processed file.
    files: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone, Copy)]
enum UndoKind {
    Move,
    Copy,
    Rename,
    RenameDir,
    Trash,
}

struct Message {
    text: String,
    details: Vec<String>,
    error: bool,
    at: Instant,
}

pub struct App {
    listing: Arc<Listing>,
    scan: Option<ScanJob>,
    next_id: u64,
    dir: PathBuf,
    path_edit: String,
    /// Focus the path field in the next frame that shows the toolbar.
    focus_path: bool,
    /// Why the typed path could not be opened (red, reason as tooltip).
    path_error: Option<String>,
    path_completion: DirCompletion,
    recursive: bool,
    show_hidden: bool,
    selected: usize,
    /// Path to select once the pending scan finishes.
    want_select: Option<PathBuf>,
    /// Paths to mark once the pending scan finishes (instead of carrying the
    /// current marks over by path).
    want_marks: Option<Vec<PathBuf>>,
    tree: DirTree,
    /// The folder tree has the keyboard, not the images (Tab).
    tree_focus: bool,
    /// Go to the previous (-1) or next (1) folder once the tree is listed.
    dir_step: Option<isize>,
    thumbs: ThumbStore,
    full: FullStore,
    grid: GridState,
    viewer: ViewerState,
    scroll: Scroll,
    fullscreen: bool,
    /// Show the info overlay on the image.
    info: bool,
    thumb_pt: f32,
    last_scan: Option<(Duration, usize)>,
    ctx: egui::Context,
    debug: bool,
    frame_times: std::collections::VecDeque<u32>,
    sort: Sort,
    marks: Marks,
    /// Anchor for Shift+click range selection.
    anchor: usize,
    op: Option<OpJob>,
    /// What Ctrl+Z undoes: the last move, trash or rename.
    undo: Option<UndoRecord>,
    dialog: Dialog,
    /// Where "Open with…" looks up applications.
    open_env: openwith::Env,
    opening: Vec<Receiver<Opened>>,
    /// Files opened in other applications, to notice when they change.
    opened: Stamps,
    changed: Option<Receiver<Stamps>>,
    had_focus: bool,
    pointer: PointerRest,
    recent_targets: Vec<PathBuf>,
    /// Recently opened directories, most recent first (path bar dropdown).
    recent_dirs: Vec<PathBuf>,
    /// Touchpad pinch gestures (X11 / Wayland), if available. On macOS
    /// winit reports them itself (egui's `zoom_delta`).
    #[cfg(target_os = "linux")]
    pinch: Option<crate::gestures::Listener>,
    theme: ThemePreference,
    message: Option<Message>,
    /// The window title as last set.
    title: String,
    /// Cached date and size of the current image: (key, date text, size).
    date_cache: Option<(u64, String, Option<u64>)>,
    /// File sizes of the listing (status bar), once counted...
    sizes: Option<crate::sizes::Sizes>,
    /// ...and the background count in progress.
    size_job: Option<crate::sizes::SizeJob>,
}

/// Settings kept across runs (eframe storage, `$XDG_DATA_HOME/pxlv/app.ron`).
/// Window geometry and panel sizes are persisted by eframe itself.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Settings {
    sort_by_date: bool,
    sort_descending: bool,
    recursive: bool,
    show_hidden: bool,
    stream: bool,
    fit_width: bool,
    fit_upscale: bool,
    preview: bool,
    info: bool,
    theme: ThemePreference,
    thumb_pt: f32,
    scroll_speed: f32,
    recent_targets: Vec<PathBuf>,
    recent_dirs: Vec<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            sort_by_date: false,
            sort_descending: false,
            recursive: false,
            show_hidden: false,
            stream: false,
            fit_width: false,
            fit_upscale: false,
            preview: false,
            info: false,
            theme: DEFAULT_THEME,
            thumb_pt: 128.0,
            scroll_speed: 1.0,
            recent_targets: Vec::new(),
            recent_dirs: Vec::new(),
        }
    }
}

/// winit doesn't report the system theme on Linux.
const THEMES: &[(ThemePreference, &str)] = &[
    #[cfg(not(target_os = "linux"))]
    (ThemePreference::System, "System"),
    (ThemePreference::Light, "Light"),
    (ThemePreference::Dark, "Dark"),
];
const DEFAULT_THEME: ThemePreference = if cfg!(target_os = "linux") {
    ThemePreference::Dark
} else {
    ThemePreference::System
};

/// When the mouse pointer was last moved on purpose. egui also counts nudges
/// while turning the wheel, and events without a change of position.
#[derive(Default)]
struct PointerRest {
    pos: egui::Pos2,
    moved: f64,
    scrolled: f64,
}

impl PointerRest {
    /// Seconds since then; call this every frame.
    fn still_for(&mut self, i: &egui::InputState) -> f64 {
        const NUDGE: f32 = 4.0;
        const SCROLLING: f64 = 0.3;
        let wheel = |e: &egui::Event| matches!(e, egui::Event::MouseWheel { .. });
        if i.events.iter().any(wheel) {
            self.scrolled = i.time;
        }
        if let Some(pos) = i.pointer.latest_pos() {
            if i.time - self.scrolled < SCROLLING {
                self.pos = pos;
            } else if pos.distance(self.pos) > NUDGE {
                self.pos = pos;
                self.moved = i.time;
            }
        }
        i.time - self.moved
    }
}

/// Largest thumbnail size that can be set (points).
const MAX_THUMB_PT: f32 = 256.0;

const SETTINGS_KEY: &str = "settings";
/// How many recent directories the path bar dropdown remembers.
const RECENT_DIRS: usize = 15;

impl App {
    fn settings(&self) -> Settings {
        Settings {
            sort_by_date: self.sort.key == SortKey::Date,
            sort_descending: self.sort.descending,
            recursive: self.recursive,
            show_hidden: self.show_hidden,
            stream: self.viewer.mode == Mode::Stream,
            fit_width: self.viewer.fit_width,
            fit_upscale: self.viewer.fit_upscale,
            preview: self.viewer.preview,
            info: self.info,
            theme: self.theme,
            thumb_pt: self.thumb_pt,
            scroll_speed: self.scroll.speed,
            recent_targets: self.recent_targets.clone(),
            recent_dirs: self.recent_dirs.clone(),
        }
    }

    pub fn new(cc: &eframe::CreationContext<'_>, start: PathBuf) -> Self {
        let settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value(s, SETTINGS_KEY))
            .unwrap_or_default();
        let max_tex = cc
            .wgpu_render_state
            .as_ref()
            .map_or(8192, |rs| rs.device.limits().max_texture_dimension_2d);
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut app = Self::build(
            cc.egui_ctx.clone(),
            settings,
            max_tex,
            ThumbCache::new(),
            start,
        );
        #[cfg(target_os = "linux")]
        {
            app.pinch = crate::gestures::start(cc);
        }
        app
    }

    /// The app without a window (`new` adds what needs one); tests drive it
    /// through `frame_ui`.
    fn build(
        ctx: egui::Context,
        settings: Settings,
        max_tex: u32,
        thumb_cache: ThumbCache,
        start: PathBuf,
    ) -> Self {
        ctx.set_theme(settings.theme);
        let thumbs = ThumbStore::new(&ctx, thumb_cache);
        // Listings have absolute paths, so a relative file would not be found.
        let start = std::path::absolute(&start).unwrap_or(start);
        let (dir, select) = if start.is_file() {
            (
                start
                    .parent()
                    .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
                Some(start.clone()),
            )
        } else {
            (start.clone(), None)
        };
        let mut app = App {
            listing: Arc::new(Listing::empty(dir.clone())),
            scan: None,
            next_id: 1,
            dir: dir.clone(),
            path_edit: String::new(),
            focus_path: false,
            path_error: None,
            path_completion: DirCompletion::default(),
            recursive: settings.recursive,
            show_hidden: settings.show_hidden,
            selected: 0,
            want_select: None,
            want_marks: None,
            tree: DirTree::new(ctx.clone(), thumbs.cache()),
            tree_focus: false,
            dir_step: None,
            thumbs,
            full: FullStore::new(&ctx, max_tex),
            grid: GridState::default(),
            viewer: ViewerState::default(),
            scroll: Scroll::new(settings.scroll_speed.clamp(0.25, 4.0)),
            fullscreen: false,
            info: settings.info,
            thumb_pt: settings.thumb_pt.clamp(48.0, MAX_THUMB_PT),
            last_scan: None,
            ctx: ctx.clone(),
            debug: std::env::var_os("PXLV_DEBUG").is_some(),
            frame_times: Default::default(),
            sort: Sort {
                key: if settings.sort_by_date {
                    SortKey::Date
                } else {
                    SortKey::Name
                },
                descending: settings.sort_descending,
            },
            marks: Marks::default(),
            anchor: 0,
            op: None,
            undo: None,
            dialog: Dialog::None,
            open_env: openwith::Env::current(),
            opening: vec![],
            opened: Stamps::new(),
            changed: None,
            had_focus: true,
            pointer: PointerRest::default(),
            // Drop move targets that no longer exist (a few stats, once).
            recent_targets: settings
                .recent_targets
                .into_iter()
                .filter(|d| d.is_dir())
                .collect(),
            recent_dirs: settings
                .recent_dirs
                .into_iter()
                .filter(|d| d.is_dir())
                .collect(),
            #[cfg(target_os = "linux")]
            pinch: None,
            theme: settings.theme,
            message: None,
            title: String::new(),
            date_cache: None,
            sizes: None,
            size_job: None,
        };
        if settings.stream {
            app.viewer.mode = Mode::Stream;
        }
        app.viewer.fit_width = settings.fit_width;
        app.viewer.fit_upscale = settings.fit_upscale;
        app.viewer.preview = settings.preview;
        app.tree.set_sort(app.sort);
        app.tree.show_hidden = app.show_hidden;
        app.navigate(dir, select);
        app
    }

    fn navigate(&mut self, dir: PathBuf, select: Option<PathBuf>) {
        let dir = std::path::absolute(&dir).unwrap_or(dir);
        // Without a trailing slash.
        let dir: PathBuf = dir.components().collect();
        self.path_edit = dir.display().to_string();
        self.path_error = None;
        self.tree.reveal(&dir);
        self.dir = dir;
        self.listing = Arc::new(Listing::empty(self.dir.clone()));
        self.count_sizes();
        self.marks.clear();
        self.thumbs.trust_cache();
        self.selected = 0;
        self.grid.top_row = 0.0;
        self.want_select = select;
        self.start_scan();
    }

    /// Rescan the current directory, keeping the current listing on screen
    /// until the new one is ready and preserving the selection.
    fn rescan(&mut self) {
        if !self.listing.is_empty() {
            self.want_select = Some(self.listing.path(self.selected));
        }
        self.start_scan();
    }

    fn start_scan(&mut self) {
        self.next_id += 1;
        let ctx = self.ctx.clone();
        self.scan = Some(ScanJob::start(
            self.dir.clone(),
            self.recursive,
            self.show_hidden,
            self.sort,
            self.next_id,
            move || ctx.request_repaint(),
        ));
    }

    fn poll_scan(&mut self) {
        let Some(job) = &self.scan else { return };
        let Ok(listing) = job.rx.try_recv() else {
            return;
        };
        self.last_scan = Some((job.started.elapsed(), listing.len()));
        self.scan = None;
        let sel = self
            .want_select
            .take()
            .and_then(|p| listing.find(&p))
            .unwrap_or(0);
        // Marks refer to indices of the old listing; carry them over by path.
        if let Some(paths) = self.want_marks.take() {
            let mut marks = Marks::default();
            for p in paths {
                if let Some(j) = listing.find(&p) {
                    marks.set(j, true);
                }
            }
            self.marks = marks;
        } else if !self.marks.is_empty() {
            let old = &self.listing;
            let mut marks = Marks::default();
            for i in self.marks.iter() {
                if let Some(j) = listing.find(&old.path(i)) {
                    marks.set(j, true);
                }
            }
            self.marks = marks;
        }
        // Remember folders that contain images (with subfolders in
        // recursive mode) for the recent folders dropdown.
        if !listing.is_empty() && listing.root == self.dir {
            let dir = self.dir.clone();
            self.recent_dirs.retain(|d| *d != dir);
            self.recent_dirs.insert(0, dir);
            self.recent_dirs.truncate(RECENT_DIRS);
        }
        self.listing = Arc::new(listing);
        self.date_cache = None;
        self.count_sizes();
        self.select(sel);
        // Shift+navigation extends from the selected file (e.g. one opened
        // from the command line), not from the first one.
        if self.marks.is_empty() {
            self.anchor = self.selected;
        }
    }

    /// Start counting the file sizes of the current listing (background).
    fn count_sizes(&mut self) {
        self.sizes = None;
        self.size_job = None; // cancels a running count
        if !self.listing.is_empty() {
            let ctx = self.ctx.clone();
            self.size_job = Some(crate::sizes::SizeJob::start(
                self.listing.clone(),
                move || ctx.request_repaint(),
            ));
        }
    }

    fn poll_sizes(&mut self) {
        let Some(job) = &self.size_job else { return };
        if let Ok(s) = job.rx.try_recv() {
            if s.listing_id == self.listing.id {
                self.sizes = Some(s);
            }
            self.size_job = None;
        }
    }

    /// How many marked files the file commands act on; 0 means the current
    /// image. Fullscreen hides the marks, so there it is always 0.
    fn target_marks(&self) -> usize {
        if self.fullscreen { 0 } else { self.marks.len() }
    }

    /// Files an operation applies to: the marked ones, else the current one.
    fn targets(&self) -> Vec<(usize, PathBuf)> {
        if self.listing.is_empty() {
            return vec![];
        }
        if self.target_marks() == 0 {
            vec![(self.selected, self.listing.path(self.selected))]
        } else {
            self.marks
                .iter()
                .map(|i| (i, self.listing.path(i)))
                .collect()
        }
    }

    fn start_op(&mut self, kind: OpKind, items: Vec<(usize, PathBuf)>, listing_id: u64) {
        if items.is_empty() {
            return;
        }
        if self.op.is_some() {
            self.message = Some(Message {
                text: "Another file operation is still running".into(),
                details: vec![],
                error: true,
                at: Instant::now(),
            });
            return;
        }
        if let OpKind::Move(dir) | OpKind::Copy(dir) = &kind {
            self.recent_targets.retain(|d| d != dir);
            self.recent_targets.insert(0, dir.clone());
            self.recent_targets.truncate(8);
        }
        let ctx = self.ctx.clone();
        self.op = Some(OpJob::start(
            kind,
            listing_id,
            items,
            self.thumbs.cache(),
            move || ctx.request_repaint(),
        ));
    }

    fn poll_op(&mut self) {
        let Some(job) = &self.op else { return };
        let Ok(res) = job.rx.try_recv() else { return };
        let job = self.op.take().unwrap();
        self.apply_op(job, res);
    }

    /// Remove processed files from the listing (no rescan needed), and report.
    fn apply_op(&mut self, job: OpJob, res: OpResult) {
        // What is loaded for the new names is from earlier files.
        for path in res.new_paths.iter().chain(res.undo.iter().map(|(_, p)| p)) {
            let key = key_for_path(path);
            self.thumbs.forget(key);
            self.full.forget(key);
        }
        let n = res.done.len();
        let files = |n: usize| {
            if n == 1 {
                "1 file".to_string()
            } else {
                format!("{} files", fmt_n(n))
            }
        };
        let dest = |d: &Path| {
            d.file_name().map_or_else(
                || d.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            )
        };
        let mut text = if n == 0 && !res.errors.is_empty() {
            let verb = match &job.kind {
                OpKind::Trash => "move to trash".to_string(),
                OpKind::Delete => "delete".to_string(),
                OpKind::Move(d) => format!("move to {}", dest(d)),
                OpKind::Copy(d) => format!("copy to {}", dest(d)),
                OpKind::Rename(_) | OpKind::RenameDir { undo: false, .. } => "rename".to_string(),
                OpKind::RenameDir { undo: true, .. } => "undo".to_string(),
                OpKind::Restore(_) | OpKind::Untrash(_) | OpKind::UndoCopy => "undo".to_string(),
            };
            format!("Could not {verb}: {}", res.errors[0])
        } else {
            let mut t = match &job.kind {
                OpKind::Trash => format!("Moved {} to trash", files(n)),
                OpKind::Delete => format!("Deleted {}", files(n)),
                OpKind::Move(d) => format!("Moved {} to {}", files(n), dest(d)),
                OpKind::Copy(d) => format!("Copied {} to {}", files(n), dest(d)),
                OpKind::UndoCopy => match n {
                    1 => "Undone: moved the copy to trash".to_string(),
                    n => format!("Undone: moved {} copies to trash", fmt_n(n)),
                },
                OpKind::Rename(_) => format!("Renamed {}", files(n)),
                OpKind::RenameDir { to, undo: false } => format!("Renamed folder to {}", dest(to)),
                OpKind::RenameDir { to, undo: true } => {
                    format!("Undone: renamed back to {}", dest(to))
                }
                OpKind::Restore(_) => format!("Undone: {} back", files(n)),
                OpKind::Untrash(_) => format!("Undone: restored {} from trash", files(n)),
            };
            if !res.errors.is_empty() {
                t.push_str(&format!("; {} failed: {}", res.errors.len(), res.errors[0]));
            }
            t
        };
        if res.errors.len() > 1 {
            text.push_str(&format!(" (+{} more)", res.errors.len() - 1));
        }
        if res.cancelled {
            text.push_str(" (cancelled)");
        }
        self.message = Some(Message {
            text,
            details: res.errors.clone(),
            error: !res.errors.is_empty(),
            at: Instant::now(),
        });

        // Remember what Ctrl+Z can undo. A permanent delete or an undo
        // leaves nothing to undo.
        let undo_kind = match &job.kind {
            OpKind::Move(_) => Some(UndoKind::Move),
            OpKind::Copy(_) => Some(UndoKind::Copy),
            OpKind::Rename(_) => Some(UndoKind::Rename),
            OpKind::RenameDir { undo: false, .. } => Some(UndoKind::RenameDir),
            OpKind::Trash => Some(UndoKind::Trash),
            OpKind::Delete
            | OpKind::Restore(_)
            | OpKind::Untrash(_)
            | OpKind::UndoCopy
            | OpKind::RenameDir { undo: true, .. } => None,
        };
        if n > 0 || undo_kind.is_none() {
            self.undo = undo_kind
                .filter(|_| !res.undo.is_empty())
                .map(|kind| UndoRecord {
                    kind,
                    files: res.undo.clone(),
                });
        }

        if let OpKind::RenameDir { .. } = &job.kind {
            if let Some((from, to)) = res.undo.first() {
                self.dir_renamed(from, to);
            }
            return;
        }

        if matches!(job.kind, OpKind::Restore(_) | OpKind::Untrash(_)) {
            // Files came back (possibly into the view): rescan and select
            // them.
            self.want_select = res.new_paths.first().cloned();
            self.want_marks = Some(res.new_paths.clone()).filter(|p| p.len() > 1);
            if self.want_marks.is_none() {
                self.marks.clear();
            }
            self.start_scan();
            return;
        }

        if let OpKind::Rename(_) = &job.kind {
            // Names and sort positions changed: rescan, keeping the cursor
            // and the marks on the renamed files.
            if job.listing_id == self.listing.id && !self.listing.is_empty() {
                let renamed: std::collections::HashMap<usize, &PathBuf> =
                    res.done.iter().copied().zip(&res.new_paths).collect();
                let path_of = |i: usize| {
                    renamed
                        .get(&i)
                        .map_or_else(|| self.listing.path(i), |p| (*p).clone())
                };
                self.want_select = Some(path_of(self.selected));
                self.want_marks = Some(self.marks.iter().map(path_of).collect());
                self.start_scan();
            } else {
                self.marks.clear();
                self.rescan();
            }
            return;
        }
        let into_view = match &job.kind {
            OpKind::Move(d) | OpKind::Copy(d) => {
                *d == self.dir || (self.recursive && d.starts_with(&self.dir))
            }
            _ => false,
        };
        if let OpKind::Copy(_) = &job.kind {
            // The originals stay; only copies into the view change it.
            if into_view {
                self.rescan();
            }
            return;
        }
        if job.listing_id != self.listing.id || into_view || self.scan.is_some() {
            self.marks.clear();
            self.rescan();
            return;
        }
        if n == 0 {
            return;
        }
        let mut removed = Marks::default();
        for &i in &res.done {
            removed.set(i, true);
        }
        let before_cursor = res.done.iter().filter(|&&i| i < self.selected).count();
        let cursor = self.selected - before_cursor;
        self.next_id += 1;
        self.listing = Arc::new(self.listing.retain(self.next_id, |i| !removed.contains(i)));
        // Adjust the counted sizes instead of counting again.
        match self.sizes.take() {
            Some(s) if s.listing_id == job.listing_id => {
                self.sizes = Some(s.retain(self.next_id, |i| !removed.contains(i)));
            }
            _ => self.count_sizes(),
        }
        // Keep remaining marks (e.g. files that failed), re-indexed.
        if !self.marks.is_empty() {
            let mut marks = Marks::default();
            let mut shift = 0;
            let old_len = self.listing.len() + n;
            for i in 0..old_len {
                if removed.contains(i) {
                    shift += 1;
                } else if self.marks.contains(i) {
                    marks.set(i - shift, true);
                }
            }
            self.marks = marks;
        }
        self.select(cursor);
    }

    /// Move (or copy) dialog for the marked files, else the current one.
    fn open_move_dialog(&mut self, copy: bool) {
        let items = self.targets();
        if items.is_empty() {
            return;
        }
        let text = self
            .recent_targets
            .first()
            .unwrap_or(&self.dir)
            .display()
            .to_string();
        self.dialog = Dialog::Move {
            items,
            listing_id: self.listing.id,
            copy,
            text,
            typed: false,
            completion: DirCompletion::default(),
            error: None,
            focus: true,
        };
    }

    fn open_with_dialog(&mut self) {
        if self.target_marks() > openwith::MAX_FILES {
            self.dialog = Dialog::OpenWithTooMany;
            return;
        }
        let files: Vec<PathBuf> = self.targets().into_iter().map(|(_, p)| p).collect();
        if files.is_empty() {
            return;
        }
        let ctx = self.ctx.clone();
        let samples = openwith::samples(files.iter());
        self.dialog = Dialog::OpenWith {
            files,
            apps: None,
            rx: openwith::find(self.open_env.clone(), samples, move || {
                ctx.request_repaint()
            }),
            chosen: None,
        };
    }

    fn open_with(&mut self, app: Application, files: Vec<PathBuf>) {
        let ctx = self.ctx.clone();
        self.opening
            .push(openwith::open(app, files, move || ctx.request_repaint()));
    }

    fn poll_opened(&mut self) {
        let mut done = vec![];
        self.opening.retain(|rx| match rx.try_recv() {
            Ok(o) => {
                done.push(o);
                false
            }
            Err(e) => e.is_empty(),
        });
        for o in done {
            // Keep older stamps: such a change hasn't been noticed yet.
            for (path, stamp) in o.stamps {
                self.opened.entry(path).or_insert(stamp);
            }
            if let Err(e) = o.result {
                self.message = Some(Message {
                    text: format!("Could not open {}: {e}", o.app),
                    details: vec![],
                    error: true,
                    at: Instant::now(),
                });
            }
        }
    }

    /// Reload files that another application changed, when returning to pxlv.
    fn poll_changed(&mut self, ctx: &egui::Context) {
        // No frames run while the window is hidden, so losing the focus may
        // go unseen: look for the event as well.
        let (focus, gained) = ctx.input(|i| {
            let event = egui::Event::WindowFocused(true);
            (i.focused, i.events.contains(&event))
        });
        if focus && (gained || !self.had_focus) && !self.opened.is_empty() {
            let (ctx, cache) = (ctx.clone(), self.thumbs.cache());
            self.changed = Some(openwith::find_changed(
                self.opened.clone(),
                move |p| cache.remove(p),
                move || ctx.request_repaint(),
            ));
        }
        self.had_focus = focus;
        let Some(changed) = self.changed.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        ctx.request_repaint(); // there may be more
        for path in changed.keys() {
            let key = key_for_path(path);
            self.thumbs.forget(key);
            self.full.forget(key);
            if let Some(dir) = path.parent() {
                self.tree.forget_thumb(dir);
            }
        }
        self.opened.extend(changed);
        self.date_cache = None;
        if self.sort.key == SortKey::Date {
            self.rescan();
        } else {
            self.count_sizes();
        }
    }

    fn open_rename_dialog(&mut self) {
        let items = self.targets();
        let text = match items.as_slice() {
            [] => return,
            [(_, p)] => p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            _ => "{name}{ext}".to_string(),
        };
        let plan = rename_plan(&items, &text);
        self.dialog = Dialog::Rename {
            items,
            listing_id: self.listing.id,
            text,
            plan,
            focus: true,
        };
    }

    fn open_rename_dir_dialog(&mut self, path: PathBuf) {
        let Some(name) = path.file_name() else { return };
        let text = name.to_string_lossy().into_owned();
        self.dialog = Dialog::RenameDir {
            path,
            text,
            error: None,
            focus: true,
        };
    }

    /// Follow a renamed directory: the current folder, the listing (if it
    /// is inside), the tree, and remembered folders.
    fn dir_renamed(&mut self, from: &Path, to: &Path) {
        let map = |p: &Path| match p.strip_prefix(from) {
            Ok(rest) if rest.as_os_str().is_empty() => Some(to.to_path_buf()),
            Ok(rest) => Some(to.join(rest)),
            Err(_) => None,
        };
        for d in self.recent_dirs.iter_mut().chain(&mut self.recent_targets) {
            if let Some(p) = map(d) {
                *d = p;
            }
        }
        self.thumbs.forget_all();
        self.full.forget_all();
        self.tree.forget_thumbs();
        if let Some(parent) = from.parent() {
            self.tree.refresh(parent);
        }
        let inside = self.dir.starts_with(from);
        if inside || (self.recursive && from.starts_with(&self.dir)) {
            if inside {
                self.dir = map(&self.dir).unwrap();
                self.path_edit = self.dir.display().to_string();
                self.tree.reveal(&self.dir);
            }
            if !self.listing.is_empty() {
                let path_of = |i: usize| {
                    let p = self.listing.path(i);
                    map(&p).unwrap_or(p)
                };
                self.want_select = Some(path_of(self.selected));
                self.want_marks = Some(self.marks.iter().map(path_of).collect());
            }
            self.start_scan();
        }
    }

    fn open_delete_dialog(&mut self) {
        let items = self.targets();
        if !items.is_empty() {
            self.dialog = Dialog::ConfirmDelete {
                items,
                listing_id: self.listing.id,
            };
        }
    }

    /// Ctrl+Z: undo the last move, trash or rename.
    fn undo_last(&mut self) {
        if self.op.is_some() {
            self.message = Some(Message {
                text: "Another file operation is still running".into(),
                details: vec![],
                error: true,
                at: Instant::now(),
            });
            return;
        }
        let Some(rec) = self.undo.take() else {
            self.message = Some(Message {
                text: "Nothing to undo".into(),
                details: vec![],
                error: false,
                at: Instant::now(),
            });
            return;
        };
        // Indices are positions in `rec.files`, not listing indices: the
        // listing is rescanned afterwards.
        let (kind, items) = match rec.kind {
            UndoKind::Move | UndoKind::Rename => (
                OpKind::Restore(Arc::new(rec.files.iter().map(|(o, _)| o.clone()).collect())),
                rec.files.into_iter().map(|(_, c)| c).enumerate().collect(),
            ),
            UndoKind::RenameDir => {
                let (orig, cur) = rec.files.into_iter().next().unwrap();
                (
                    OpKind::RenameDir {
                        to: orig,
                        undo: true,
                    },
                    vec![(0, cur)],
                )
            }
            UndoKind::Trash => (
                OpKind::Untrash(Arc::new(rec.files.iter().map(|(o, _)| o.clone()).collect())),
                rec.files.into_iter().map(|(_, c)| c).enumerate().collect(),
            ),
            // The originals are untouched; the copies go to the trash.
            UndoKind::Copy => (
                OpKind::UndoCopy,
                rec.files.into_iter().map(|(_, c)| c).enumerate().collect(),
            ),
        };
        self.start_op(kind, items, 0);
    }

    fn trash_targets(&mut self) {
        let items = self.targets();
        let id = self.listing.id;
        self.start_op(OpKind::Trash, items, id);
    }

    fn set_sort(&mut self, sort: Sort) {
        if sort != self.sort {
            self.sort = sort;
            self.tree.set_sort(sort);
            self.rescan();
        }
    }

    /// Resolve the text typed into the path field or the move dialog to an
    /// absolute path.
    fn resolve_target(&self, text: &str) -> PathBuf {
        let t = text.trim();
        let p = if t == "~" {
            dirs::home_dir().unwrap_or_default()
        } else if let Some(rest) = t.strip_prefix("~/") {
            dirs::home_dir().unwrap_or_default().join(rest)
        } else {
            PathBuf::from(t)
        };
        let p = if p.is_absolute() { p } else { self.dir.join(p) };
        // Normalize "..", "." lexically.
        let mut out = PathBuf::new();
        for c in p.components() {
            match c {
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::CurDir => {}
                c => out.push(c),
            }
        }
        out
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        match std::mem::replace(&mut self.dialog, Dialog::None) {
            Dialog::None => {}
            Dialog::Move {
                items,
                listing_id,
                copy,
                mut text,
                mut typed,
                mut completion,
                mut error,
                focus,
            } => {
                let target = self.resolve_target(&text);
                let exists = target.is_dir();
                let can_create =
                    !exists && !target.exists() && target.parent().is_some_and(Path::is_dir);
                let mut confirm = false;
                let mut close = false;
                let modal = dialog(ctx, "move_dialog").show(ctx, |ui| {
                    ui.set_width(520.0);
                    let n = items.len();
                    let verb = if copy { "Copy" } else { "Move" };
                    ui.heading(if n == 1 {
                        format!(
                            "{verb} {}",
                            items[0].1.file_name().unwrap_or_default().to_string_lossy()
                        )
                    } else {
                        format!("{verb} {} files", fmt_n(n))
                    });
                    ui.add_space(10.0);
                    ui.label("Destination folder:");
                    let id = ui.make_persistent_id("target");
                    let edit = egui::TextEdit::singleline(&mut text).desired_width(f32::INFINITY);
                    let (out, changed) = self.folder_edit(ui, id, edit, typed, &mut completion);
                    let te = out.response.response;
                    if focus {
                        te.request_focus();
                    }
                    if changed {
                        typed = true;
                        error = None;
                        ui.ctx().request_repaint();
                    }
                    if te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        confirm = true;
                    }
                    if !exists && !can_create {
                        ui.colored_label(ui.visuals().warn_fg_color, "Folder does not exist");
                    } else if can_create {
                        ui.weak("Folder will be created");
                    }
                    if let Some(e) = &error {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    if !self.recent_targets.is_empty() {
                        ui.add_space(10.0);
                        ui.label("Recent:");
                        for d in &self.recent_targets {
                            let r = ui.selectable_label(false, d.display().to_string());
                            if r.clicked() {
                                text = d.display().to_string();
                                typed = false;
                            }
                            if r.double_clicked() {
                                confirm = true;
                            }
                        }
                    }
                    dialog_buttons(ui, |ui| {
                        let label = match (can_create, copy) {
                            (true, false) => "Create folder and move",
                            (true, true) => "Create folder and copy",
                            (false, false) => "Move",
                            (false, true) => "Copy",
                        };
                        if ui
                            .add_enabled(exists || can_create, egui::Button::new(label))
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
                if modal.should_close() {
                    close = true;
                }
                if close {
                    return;
                }
                if confirm {
                    let target = self.resolve_target(&text);
                    if !target.is_dir() {
                        if let Err(e) = std::fs::create_dir(&target) {
                            error = Some(format!("Cannot create {}: {e}", target.display()));
                        } else if let Some(parent) = target.parent() {
                            self.tree.refresh(parent);
                        }
                    }
                    if target.is_dir() {
                        let kind = if copy {
                            OpKind::Copy(target)
                        } else {
                            OpKind::Move(target)
                        };
                        self.start_op(kind, items, listing_id);
                        return;
                    }
                }
                self.dialog = Dialog::Move {
                    items,
                    listing_id,
                    copy,
                    text,
                    typed,
                    completion,
                    error,
                    focus: false,
                };
            }
            Dialog::ConfirmDelete { items, listing_id } => {
                let mut confirm = false;
                let mut close = false;
                let modal = dialog(ctx, "delete_dialog").show(ctx, |ui| {
                    ui.set_width(420.0);
                    let n = items.len();
                    ui.heading("Delete permanently?");
                    ui.add_space(10.0);
                    if n == 1 {
                        ui.label(items[0].1.display().to_string());
                    } else {
                        ui.label(format!("{} files", fmt_n(n)));
                    }
                    ui.label("This cannot be undone. (Use Delete without Shift to move to trash.)");
                    dialog_buttons(ui, |ui| {
                        let del = egui::Button::new(
                            egui::RichText::new("Delete").color(ui.visuals().error_fg_color),
                        );
                        if ui.add(del).clicked() {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
                if confirm {
                    self.start_op(OpKind::Delete, items, listing_id);
                } else if !close && !modal.should_close() {
                    self.dialog = Dialog::ConfirmDelete { items, listing_id };
                }
            }
            Dialog::OpenWith {
                files,
                mut apps,
                rx,
                mut chosen,
            } => {
                let searching = apps.is_none();
                if searching {
                    apps = rx.try_recv().ok();
                }
                let n = files.len();
                let mut close = false;
                let modal = dialog(ctx, "open_with_dialog").show(ctx, |ui| {
                    ui.set_width(420.0);
                    let what = if n == 1 {
                        files[0].file_name().unwrap_or_default().to_string_lossy()
                    } else {
                        format!("{n} files").into()
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("Open {what} with")).heading(),
                        )
                        .truncate(),
                    );
                    ui.add_space(10.0);
                    // Keys count even before the applications are listed.
                    const DIGITS: [Key; 9] = [
                        Key::Num1,
                        Key::Num2,
                        Key::Num3,
                        Key::Num4,
                        Key::Num5,
                        Key::Num6,
                        Key::Num7,
                        Key::Num8,
                        Key::Num9,
                    ];
                    for (i, k) in DIGITS.into_iter().enumerate() {
                        if ui.input_mut(|inp| inp.consume_key(Modifiers::NONE, k)) {
                            chosen = Some(i);
                        }
                    }
                    if searching && ui.input(|i| i.key_pressed(Key::Enter)) {
                        chosen = Some(0);
                    }
                    match &apps {
                        None => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Looking for applications…");
                            });
                        }
                        Some(apps) if apps.is_empty() => {
                            ui.label("No application found for these files");
                        }
                        Some(apps) => {
                            let max_h = (ctx.content_rect().height() - 210.0).max(100.0);
                            egui::ScrollArea::vertical()
                                .max_height(max_h)
                                .show(ui, |ui| {
                                    for (i, app) in apps.iter().enumerate() {
                                        let r = app_row(ui, i, app);
                                        if searching && i == 0 {
                                            r.request_focus();
                                        }
                                        if r.gained_focus() {
                                            r.scroll_to_me(None);
                                        }
                                        if r.clicked() {
                                            chosen = Some(i);
                                        }
                                    }
                                });
                        }
                    }
                    dialog_buttons(ui, |ui| close = ui.button("Cancel").clicked());
                });
                if close || modal.should_close() {
                    return;
                }
                if let (Some(i), Some(list)) = (chosen, &mut apps) {
                    if i >= list.len() {
                        chosen = None;
                    } else {
                        self.open_with(list.swap_remove(i), files);
                        return;
                    }
                }
                self.dialog = Dialog::OpenWith {
                    files,
                    apps,
                    rx,
                    chosen,
                };
            }
            Dialog::OpenWithTooMany => {
                let mut close = false;
                let modal = dialog(ctx, "open_with_many_dialog").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading("Too many files selected");
                    ui.add_space(10.0);
                    ui.label(format!(
                        "Open with… takes at most {} files; {} are selected.",
                        openwith::MAX_FILES,
                        fmt_n(self.marks.len())
                    ));
                    dialog_buttons(ui, |ui| close = ui.button("Close").clicked());
                });
                if !close && !modal.should_close() {
                    self.dialog = Dialog::OpenWithTooMany;
                }
            }
            Dialog::Help => {
                let mut close = false;
                let modal = dialog(ctx, "help_dialog").show(ctx, |ui| {
                    ui.set_width(700.0);
                    // Sides, not a right-to-left layout in a horizontal row:
                    // that grows the auto-sized modal a bit every frame.
                    egui::Sides::new().show(
                        ui,
                        |ui| ui.heading("Keyboard shortcuts"),
                        |ui| ui.weak(concat!("pxlv ", env!("CARGO_PKG_VERSION"))),
                    );
                    ui.add_space(10.0);
                    // Full height from the first frame (an auto-shrinking
                    // scroll area grows a few points per frame).
                    let max_h = (ctx.content_rect().height() - 190.0).max(100.0);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .max_height(max_h)
                        .min_scrolled_height(max_h)
                        .show(ui, help::ui);
                    dialog_buttons(ui, |ui| close = ui.button("Close").clicked());
                });
                // Esc / click outside (should_close), or the opening key again.
                close |= modal.should_close()
                    || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Questionmark));
                if !close {
                    self.dialog = Dialog::Help;
                }
            }
            Dialog::Settings => {
                let mut close = false;
                let modal = dialog(ctx, "settings_dialog").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading("Settings");
                    ui.add_space(10.0);
                    egui::Grid::new("settings")
                        .num_columns(2)
                        .spacing([24.0, 14.0])
                        .show(ui, |ui| {
                            ui.label("Theme");
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 16.0;
                                for &(theme, name) in THEMES {
                                    if ui.radio_value(&mut self.theme, theme, name).changed() {
                                        ctx.set_theme(theme);
                                    }
                                }
                            });
                            ui.end_row();
                            ui.label("Thumbnail size");
                            ui.add(
                                egui::Slider::new(&mut self.thumb_pt, 48.0..=MAX_THUMB_PT)
                                    .step_by(8.0)
                                    .suffix(" pt"),
                            );
                            ui.end_row();
                            ui.label("Scroll speed");
                            ui.add(
                                egui::Slider::new(&mut self.scroll.speed, 0.25..=4.0)
                                    .logarithmic(true)
                                    .step_by(0.05)
                                    .custom_formatter(|v, _| format!("{:.0} %", v * 100.0))
                                    .custom_parser(|s| {
                                        let s = s.trim().trim_end_matches('%').trim();
                                        s.parse::<f64>().ok().map(|p| p / 100.0)
                                    }),
                            )
                            .on_hover_text("Stream mode, thumbnails and folder tree");
                            ui.end_row();
                            ui.label("Preview");
                            ui.checkbox(
                                &mut self.viewer.preview,
                                "Show the thumbnail while an image loads",
                            )
                            .on_hover_text(
                                "Off: keep the previous image on screen until the \
                                 next one is decoded",
                            );
                            ui.end_row();
                        });
                    dialog_buttons(ui, |ui| close = ui.button("Close").clicked());
                });
                // Esc / click outside, or the opening shortcut again.
                close |= modal.should_close()
                    || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Comma));
                if !close {
                    self.dialog = Dialog::Settings;
                }
            }
            Dialog::Rename {
                items,
                listing_id,
                mut text,
                mut plan,
                focus,
            } => {
                let single = items.len() == 1;
                let mut confirm = false;
                let mut close = false;
                let modal = dialog(ctx, "rename_dialog").show(ctx, |ui| {
                    ui.set_width(520.0);
                    ui.heading(if single {
                        "Rename".to_string()
                    } else {
                        format!("Rename {} files", fmt_n(items.len()))
                    });
                    ui.add_space(10.0);
                    if !single {
                        ui.label(
                            "New name. {name} is each file's current name without the \
                             extension, {ext} its extension (e.g. \".jpg\").",
                        );
                    }
                    let out = egui::TextEdit::singleline(&mut text)
                        .desired_width(f32::INFINITY)
                        .show(ui);
                    if focus {
                        out.response.request_focus();
                        // Preselect the name without the extension: the stem
                        // (one file) or the template up to "{ext}".
                        let end = if single {
                            Path::new(&text)
                                .file_stem()
                                .map_or(0, |s| s.to_string_lossy().chars().count())
                        } else {
                            let head = text.find("{ext}").map_or(text.as_str(), |i| &text[..i]);
                            head.chars().count()
                        };
                        let mut state = out.state.clone();
                        state
                            .cursor
                            .set_char_range(Some(egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(end),
                            )));
                        state.store(ui.ctx(), out.response.id);
                    }
                    if out.response.changed() {
                        plan = rename_plan(&items, &text);
                    }
                    if out.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        confirm = true;
                    }
                    let name = |p: &Path| {
                        p.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned()
                    };
                    match &plan {
                        Err(e) => {
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        }
                        Ok(targets) if !single => {
                            ui.add_space(4.0);
                            for ((_, src), dst) in items.iter().zip(targets.iter()).take(5) {
                                ui.weak(format!("{}  →  {}", name(src), name(dst)));
                            }
                            if items.len() > 5 {
                                ui.weak("…");
                            }
                        }
                        Ok(_) => {}
                    }
                    dialog_buttons(ui, |ui| {
                        if ui
                            .add_enabled(plan.is_ok(), egui::Button::new("Rename"))
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
                if close || modal.should_close() {
                    return;
                }
                if confirm && let Ok(targets) = &plan {
                    self.start_op(OpKind::Rename(targets.clone()), items, listing_id);
                    return;
                }
                self.dialog = Dialog::Rename {
                    items,
                    listing_id,
                    text,
                    plan,
                    focus: false,
                };
            }
            Dialog::RenameDir {
                path,
                mut text,
                mut error,
                focus,
            } => {
                let mut confirm = false;
                let mut close = false;
                let modal = dialog(ctx, "rename_dir_dialog").show(ctx, |ui| {
                    ui.set_width(520.0);
                    ui.heading("Rename folder");
                    ui.add_space(10.0);
                    let out = egui::TextEdit::singleline(&mut text)
                        .desired_width(f32::INFINITY)
                        .show(ui);
                    if focus {
                        out.response.request_focus();
                        let mut state = out.state.clone();
                        state
                            .cursor
                            .set_char_range(Some(egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(text.chars().count()),
                            )));
                        state.store(ui.ctx(), out.response.id);
                    }
                    if out.response.changed() {
                        error = fileops::check_name(&text).err();
                    }
                    if out.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        confirm = true;
                    }
                    if let Some(e) = &error {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    dialog_buttons(ui, |ui| {
                        if ui
                            .add_enabled(error.is_none(), egui::Button::new("Rename"))
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
                if close || modal.should_close() {
                    return;
                }
                if confirm && error.is_none() {
                    let to = path.with_file_name(&text);
                    if to == path {
                        return;
                    }
                    self.start_op(OpKind::RenameDir { to, undo: false }, vec![(0, path)], 0);
                    return;
                }
                self.dialog = Dialog::RenameDir {
                    path,
                    text,
                    error,
                    focus: false,
                };
            }
        }
    }

    fn grid_click(&mut self, i: usize, mods: Modifiers) {
        if mods.command || mods.ctrl {
            if self.marks.is_empty() && i != self.selected {
                self.marks.set(self.selected, true);
            }
            self.marks.toggle(i);
            self.anchor = i;
        } else if mods.shift {
            self.marks.clear();
            self.marks.set_range(self.anchor, i);
        } else {
            self.marks.clear();
            self.anchor = i;
        }
        self.select(i);
    }

    /// Right-click menu of the grid: the Edit menu's file commands plus
    /// "Clear selection".
    fn context_menu(&mut self, ui: &mut egui::Ui) {
        let mut run = self.menu_entries(ui, Menu::Edit, true);
        if !self.marks.is_empty() {
            ui.separator();
            let key = commands::get(Cmd::Escape).direct_text().unwrap();
            if ui
                .add(egui::Button::new("Clear selection").shortcut_text(key))
                .clicked()
            {
                run = Some(Cmd::Escape);
            }
        }
        if let Some(cmd) = run {
            self.run(ui.ctx(), cmd);
            ui.close();
        }
    }

    /// The entries of `menu`; returns the clicked one. In a `context` menu,
    /// without folder commands and with the whole key sequence ("E M")
    /// instead of the key inside the menu.
    fn menu_entries(&self, ui: &mut egui::Ui, menu: Menu, context: bool) -> Option<Cmd> {
        let mut run = None;
        let entries = || {
            let all = menu.commands().iter();
            all.filter(|c| !context || c.cmd != Cmd::RenameDir)
        };
        let key_text = |c: &commands::Command| match (context, c.menu_key) {
            (true, _) => c.sequence_text(menu).unwrap_or_default(),
            (false, Some(k)) => commands::shortcut_text(k),
            (false, None) => String::new(),
        };
        let row_h = ui.text_style_height(&egui::TextStyle::Button);
        let chars = entries().map(|c| key_text(c).len()).max().unwrap_or(0);
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let key_w = ui.fonts_mut(|f| f.glyph_width(&font, 'M')) * chars as f32 + 4.0;
        let checks = entries().any(|c| self.checked(c.cmd).is_some());
        for c in entries() {
            let label = self.command_label(c);
            let mut atoms = egui::Atoms::default();
            if checks {
                let on = self.checked(c.cmd) == Some(true);
                atoms.push_right(
                    egui::RichText::new(if on { "✔" } else { "" })
                        .atom_size(egui::vec2(14.0, row_h)),
                );
            }
            atoms.push_right(
                egui::RichText::new(key_text(c))
                    .monospace()
                    .strong()
                    .atom_size(egui::vec2(key_w, row_h))
                    .atom_align(egui::Align2::LEFT_CENTER),
            );
            atoms.push_right(egui::Atom::from(label.clone()));
            let button =
                egui::Button::new(atoms).shortcut_text(c.direct_text().unwrap_or_default());
            let enabled = self.enabled(c.cmd);
            let r = ui.add_enabled(enabled, button);
            r.widget_info(|| match self.checked(c.cmd) {
                Some(on) => egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, &label),
                None => egui::WidgetInfo::labeled(egui::Role::Button, enabled, &label),
            });
            if r.clicked() {
                run = Some(c.cmd);
                ui.close(); // Enter doesn't close popups by itself
                // Not for the dialog this may open.
                ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
            }
        }
        run
    }

    /// The menu text, with the number of files if several are selected.
    fn command_label(&self, c: &commands::Command) -> String {
        if self.target_marks() > 1 {
            let n = fmt_n(self.target_marks());
            match c.cmd {
                Cmd::OpenWith => return format!("Open {n} files with…"),
                Cmd::MoveTo => return format!("Move {n} files to folder…"),
                Cmd::CopyTo => return format!("Copy {n} files to folder…"),
                Cmd::Rename => return format!("Rename {n} files…"),
                Cmd::Trash => return format!("Move {n} files to trash"),
                Cmd::Delete => return format!("Delete {n} files permanently…"),
                _ => {}
            }
        }
        c.label.to_string()
    }

    fn enabled(&self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::OpenWith | Cmd::MoveTo | Cmd::CopyTo | Cmd::Rename | Cmd::Trash | Cmd::Delete => {
                !self.listing.is_empty()
            }
            Cmd::Undo => self.undo.is_some() && self.op.is_none(),
            Cmd::RenameDir | Cmd::Parent => self.dir.parent().is_some(),
            Cmd::RecentDirs => self.recent_dirs.iter().any(|d| *d != self.dir),
            _ => true,
        }
    }

    /// State of commands that switch something on and off.
    fn checked(&self, cmd: Cmd) -> Option<bool> {
        Some(match cmd {
            Cmd::Stream => self.viewer.mode == Mode::Stream,
            Cmd::Recursive => self.recursive,
            Cmd::Hidden => self.show_hidden,
            Cmd::Info => self.info,
            Cmd::Fullscreen => self.fullscreen,
            Cmd::SortName => self.sort.key == SortKey::Name,
            Cmd::SortDate => self.sort.key == SortKey::Date,
            Cmd::SortAsc => !self.sort.descending,
            Cmd::SortDesc => self.sort.descending,
            _ => return None,
        })
    }

    fn run(&mut self, ctx: &egui::Context, cmd: Cmd) {
        match cmd {
            Cmd::OpenWith => self.open_with_dialog(),
            Cmd::MoveTo => self.open_move_dialog(false),
            Cmd::CopyTo => self.open_move_dialog(true),
            Cmd::Rename => self.open_rename_dialog(),
            Cmd::RenameDir => self.open_rename_dir_dialog(self.dir.clone()),
            Cmd::Trash => self.trash_targets(),
            Cmd::Delete => self.open_delete_dialog(),
            Cmd::Undo => self.undo_last(),
            Cmd::Stream => self.toggle_stream(),
            Cmd::Recursive => {
                self.recursive = !self.recursive;
                self.rescan();
            }
            Cmd::Hidden => {
                self.show_hidden = !self.show_hidden;
                self.tree.show_hidden = self.show_hidden;
                self.tree.reload();
                self.rescan();
            }
            Cmd::Info => self.info = !self.info,
            Cmd::Fullscreen => self.set_fullscreen(ctx, !self.fullscreen),
            Cmd::SortName | Cmd::SortDate => {
                let key = if cmd == Cmd::SortDate {
                    SortKey::Date
                } else {
                    SortKey::Name
                };
                self.set_sort(Sort { key, ..self.sort });
            }
            Cmd::SortAsc | Cmd::SortDesc => self.set_sort(Sort {
                descending: cmd == Cmd::SortDesc,
                ..self.sort
            }),
            Cmd::Parent => {
                if let Some(p) = self.dir.parent().map(Path::to_path_buf) {
                    self.navigate(p, None);
                }
            }
            Cmd::PrevDir => self.dir_step = Some(-1),
            Cmd::NextDir => self.dir_step = Some(1),
            // The next two live in the toolbar, which fullscreen hides.
            Cmd::RecentDirs => {
                if self.enabled(cmd) {
                    self.leave_fullscreen(ctx);
                    Popup::open_id(ctx, recent_popup_id());
                }
            }
            Cmd::EditPath => {
                self.leave_fullscreen(ctx);
                self.focus_path = true;
            }
            Cmd::Rescan => {
                self.thumbs.refresh();
                self.full.refresh();
                self.rescan();
                self.tree.reload();
            }
            Cmd::Fit => self.viewer.toggle_fit(),
            Cmd::FitWidth => self.viewer.toggle_fit_width(),
            Cmd::ZoomActual => self.viewer.zoom_request = Some(ZoomReq::Actual),
            Cmd::ZoomIn => self.viewer.zoom_request = Some(ZoomReq::In),
            Cmd::ZoomOut => self.viewer.zoom_request = Some(ZoomReq::Out),
            Cmd::ToggleMark => {
                if !self.listing.is_empty() {
                    self.marks.toggle(self.selected);
                }
            }
            Cmd::SelectAll => self.marks.select_all(self.listing.len()),
            Cmd::Escape => {
                if self.fullscreen {
                    self.leave_fullscreen(ctx);
                } else {
                    self.marks.clear();
                }
            }
            Cmd::Help => self.dialog = Dialog::Help,
            Cmd::Settings => self.dialog = Dialog::Settings,
            // A normal close, so eframe still saves the settings.
            Cmd::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn poll_dir_step(&mut self) {
        let Some(step) = self.dir_step else { return };
        let Ok(dir) = self.tree.neighbour(step) else {
            return;
        };
        self.dir_step = None;
        if let Some(dir) = dir {
            self.navigate(dir, None);
        }
    }

    /// Tab switches between the images and the folder tree; egui would move
    /// the focus through all widgets.
    fn handle_tab(&mut self, ctx: &egui::Context) {
        // In the path field, Tab completes what was typed.
        if ctx.text_edit_focused() && Path::new(&self.path_edit) != self.dir {
            return;
        }
        // `consume_key` ignores extra Shift.
        if !ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) {
            return;
        }
        ctx.memory_mut(|m| {
            m.move_focus(egui::FocusDirection::None);
            m.stop_text_input();
        });
        self.tree_focus = !self.tree_focus && !self.fullscreen;
        if self.tree_focus {
            self.tree.cursor_to_selected();
        }
    }

    /// Keys while the folder tree has the keyboard.
    fn handle_tree_keys(&mut self, ctx: &egui::Context) {
        let mut open = None;
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = e
                else {
                    return true;
                };
                match key {
                    Key::Escape if self.tree_focus => self.tree_focus = false,
                    _ if !self.tree_focus || modifiers.alt => return true,
                    Key::ArrowUp
                    | Key::ArrowDown
                    | Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Home
                    | Key::End
                    | Key::Enter => {
                        if modifiers.is_none() {
                            open = self.tree.key(*key).or(open.take());
                        }
                    }
                    // Would act on the image, not on the folder.
                    Key::Delete => {}
                    _ => return true,
                }
                false
            });
        });
        if let Some(dir) = open.filter(|d| *d != self.dir) {
            self.navigate(dir, None);
        }
    }

    /// Menu letters (also with Alt) and the key after them. Takes the events
    /// in order, so both keys may arrive in the same frame. Returns whether
    /// the keyboard belonged to a menu in this frame.
    fn handle_menu_keys(&mut self, ctx: &egui::Context) -> bool {
        let was_open = Menu::ALL
            .into_iter()
            .find(|m| Popup::is_id_open(ctx, m.popup_id()));
        let mut open = was_open;
        let mut run = None;
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = e
                else {
                    return true;
                };
                if run.is_some() {
                    return true;
                }
                let Some(menu) = open else {
                    let menu = Menu::ALL.into_iter().find(|m| m.key() == *key);
                    let plain = modifiers.is_none() || modifiers.matches_exact(Modifiers::ALT);
                    if menu.is_none() || *repeat || !plain {
                        return true;
                    }
                    open = menu;
                    return false;
                };
                // egui moves through the entries with these.
                if matches!(
                    key,
                    Key::ArrowUp
                        | Key::ArrowDown
                        | Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::Tab
                        | Key::Enter
                        | Key::Space
                ) && !modifiers.any()
                {
                    return true;
                }
                if !*repeat && !is_modifier(*key) {
                    run = commands::in_menu(menu, *modifiers, *key);
                    open = None;
                }
                false
            });
        });
        if open != was_open {
            match (open, was_open) {
                (Some(m), _) => Popup::open_id(ctx, m.popup_id()),
                (None, Some(m)) => Popup::close_id(ctx, m.popup_id()),
                (None, None) => {}
            }
        }
        if let Some(cmd) = run {
            self.run(ctx, cmd);
        }
        was_open.is_some() || open.is_some() || run.is_some()
    }

    fn select(&mut self, i: usize) {
        if self.listing.is_empty() {
            self.selected = 0;
            return;
        }
        let i = i.min(self.listing.len() - 1);
        self.selected = i;
        self.grid.ensure_visible = Some(i);
        self.viewer.on_external_select(i);
    }

    /// Move the cursor (keyboard navigation) and update the selection.
    fn move_cursor(&mut self, to: usize, sel: Sel) {
        if self.listing.is_empty() {
            return;
        }
        let to = to.min(self.listing.len() - 1);
        match sel {
            Sel::Clear => {
                self.marks.clear();
                self.anchor = to;
            }
            Sel::Extend => {
                self.marks.clear();
                self.marks.set_range(self.anchor, to);
            }
            Sel::Keep => {}
        }
        self.select(to);
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let pressed_cmd = |c: &commands::Command, extra_mods: bool| {
            c.direct.iter().any(|&(m, k)| {
                (m.shift || m.alt) == extra_mods && ctx.input_mut(|i| i.consume_key(m, k))
            })
        };
        // Quit works everywhere, even in dialogs and text fields.
        if pressed_cmd(commands::get(Cmd::Quit), false) {
            self.run(ctx, Cmd::Quit);
            return;
        }
        if !matches!(self.dialog, Dialog::None) {
            return;
        }
        let menu_open = Menu::ALL
            .iter()
            .any(|m| Popup::is_id_open(ctx, m.popup_id()));
        if !Popup::is_any_open(ctx) {
            self.handle_tab(ctx);
        }
        if !menu_open && (ctx.egui_wants_keyboard_input() || Popup::is_any_open(ctx)) {
            return;
        }
        if self.handle_menu_keys(ctx) {
            return;
        }
        self.handle_tree_keys(ctx);
        // Most specific modifiers first: egui's consume_key ignores extra
        // Shift/Alt, so a NONE pattern would also eat Shift+key.
        for extra_mods in [true, false] {
            for c in commands::all() {
                if pressed_cmd(c, extra_mods) {
                    self.run(ctx, c.cmd);
                    if !matches!(self.dialog, Dialog::None) {
                        return;
                    }
                }
            }
        }
        // F1 / F2: previous / next image (both modes).
        if !self.listing.is_empty() {
            let n = self.listing.len();
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2)) {
                self.move_cursor((self.selected + 1).min(n - 1), Sel::Clear);
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1)) {
                self.move_cursor(self.selected.saturating_sub(1), Sel::Clear);
            }
        }
        let stream = self.viewer.mode == Mode::Stream;
        let cols = self.grid.cols.max(1) as i64;
        let page = (cols * 4).max(1);
        let shift = |k: Key| ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, k));
        let pressed = |k: Key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));

        // Cursor movement. Plain keys clear the selection, Shift extends it
        // from the anchor, Ctrl moves the cursor and keeps it.
        if !self.listing.is_empty() {
            let n = self.listing.len() as i64;
            let cur = self.selected as i64;
            let rel = |d: i64| (cur + d).clamp(0, n - 1) as usize;
            let mut keys = vec![
                (Key::ArrowRight, rel(1)),
                (Key::ArrowLeft, rel(-1)),
                (Key::Home, 0),
                (Key::End, (n - 1) as usize),
            ];
            if !stream {
                keys.extend([
                    (Key::ArrowDown, rel(cols)),
                    (Key::ArrowUp, rel(-cols)),
                    (Key::PageDown, rel(page)),
                    (Key::PageUp, rel(-page)),
                ]);
            }
            for (key, to) in keys {
                for (mods, sel) in [
                    (Modifiers::SHIFT, Sel::Extend),
                    (Modifiers::COMMAND, Sel::Keep),
                    (Modifiers::NONE, Sel::Clear),
                ] {
                    if ctx.input_mut(|i| i.consume_key(mods, key)) {
                        self.move_cursor(to, sel);
                    }
                }
            }
        }
        if stream {
            // Image-by-image stepping through the stream.
            if shift(Key::Space) || pressed(Key::PageUp) || pressed(Key::Backspace) {
                self.viewer.pending_step -= 1;
                self.marks.clear();
            }
            if pressed(Key::Space) || pressed(Key::PageDown) {
                self.viewer.pending_step += 1;
                self.marks.clear();
            }
            if pressed(Key::ArrowDown) {
                self.viewer.pending_scroll += 80.0;
            }
            if pressed(Key::ArrowUp) {
                self.viewer.pending_scroll -= 80.0;
            }
        } else if !self.listing.is_empty() {
            let back = shift(Key::Space) || pressed(Key::Backspace);
            let fwd = pressed(Key::Space);
            let n = self.listing.len();
            if self.viewer.fit_width {
                // The viewer pages through tall images before moving on.
                self.viewer.pending_step += fwd as i32 - back as i32;
                if fwd || back {
                    self.marks.clear();
                }
            } else {
                if back {
                    self.move_cursor(self.selected.saturating_sub(1), Sel::Clear);
                }
                if fwd {
                    self.move_cursor((self.selected + 1).min(n - 1), Sel::Clear);
                }
            }
        }
    }

    fn toggle_stream(&mut self) {
        self.viewer.mode = if self.viewer.mode == Mode::Stream {
            Mode::Single
        } else {
            Mode::Stream
        };
        self.viewer.on_external_select(self.selected);
    }

    /// "file – folder – pxlv"; the folder is the one containing the file.
    fn update_title(&mut self, ctx: &egui::Context) {
        let folder = |dir: &Path| match dir.file_name() {
            Some(name) => name.to_string_lossy().into_owned(),
            None => dir.display().to_string(),
        };
        let title = if self.listing.is_empty() {
            format!("{} – pxlv", folder(&self.dir))
        } else {
            let i = self.selected;
            let dir = folder(self.listing.dir(i));
            format!("{} – {dir} – pxlv", self.listing.name(i))
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    /// In fullscreen, hide the mouse pointer once it has been still.
    fn hide_pointer(&mut self, ctx: &egui::Context) {
        const AFTER: f64 = 1.0;
        let still = ctx.input(|i| self.pointer.still_for(i));
        if !self.fullscreen || !matches!(self.dialog, Dialog::None) || Popup::is_any_open(ctx) {
            return;
        }
        if still >= AFTER {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        } else {
            ctx.request_repaint_after(Duration::from_secs_f64(AFTER - still));
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        self.tree_focus = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    fn leave_fullscreen(&mut self, ctx: &egui::Context) {
        if self.fullscreen {
            self.set_fullscreen(ctx, false);
        }
    }

    /// The menu bar; in fullscreen (`bar` unset) only the open menu, in the
    /// corner of the screen.
    fn menus(&mut self, ui: &mut egui::Ui, bar: bool) {
        let mut run = None;
        for menu in Menu::ALL {
            let popup = if bar {
                let mut title = egui::text::LayoutJob::default();
                let font = egui::TextStyle::Button.resolve(ui.style());
                let format = egui::TextFormat::simple(font, egui::Color32::PLACEHOLDER);
                let (letter, rest) = menu.title().split_at(1);
                title.append(
                    letter,
                    0.0,
                    egui::TextFormat {
                        underline: egui::Stroke::new(1.0, ui.visuals().text_color()),
                        ..format.clone()
                    },
                );
                title.append(rest, 0.0, format);
                let button = ui.add(egui::Button::new(title).frame_when_inactive(false));
                Popup::menu(&button)
            } else {
                Popup::new(
                    menu.popup_id(),
                    ui.ctx().clone(),
                    ui.max_rect().min + egui::vec2(8.0, 8.0),
                    ui.layer_id(),
                )
                .kind(egui::PopupKind::Menu)
                .layout(egui::Layout::top_down_justified(egui::Align::Min))
                .style(egui::containers::menu::menu_style)
                .open_memory(None)
            };
            popup.id(menu.popup_id()).show(|ui| {
                run = run.or(self.menu_entries(ui, menu, false));
            });
        }
        if let Some(cmd) = run {
            self.run(ui.ctx(), cmd);
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        // In a narrow panel the menus are cut off, not the fit mode. Their
        // keys still open them.
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.fit_box(ui);
                let rect = ui.available_rect_before_wrap();
                let mut menus = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                menus.shrink_clip_rect(rect);
                self.menus(&mut menus, true);
            });
        });
        ui.horizontal(|ui| {
            if ui.button("Up").on_hover_text(hint(Cmd::Parent)).clicked() {
                self.run(ui.ctx(), Cmd::Parent);
            }
            let r = self.path_field(ui);
            // Recent directories: a ▾ button whose list drops down below the
            // path field, at least as wide as the field.
            let mut go = None;
            let button = ui
                .add_enabled(self.recent_dirs.len() > 1, egui::Button::new("▾"))
                .on_hover_text(format!(
                    "Recent folders ({})",
                    commands::get(Cmd::RecentDirs)
                        .sequence_text(Menu::Go)
                        .unwrap()
                ));
            let field = r.rect.union(button.rect);
            let width = field.width().max(480.0);
            Popup::menu(&button)
                .id(recent_popup_id())
                .anchor(egui::PopupAnchor::ParentRect(field))
                .align(egui::RectAlign::BOTTOM_START)
                .width(width)
                .show(|ui| {
                    ui.set_min_width(width);
                    ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                        let home = dirs::home_dir();
                        for d in self.recent_dirs.iter().filter(|d| **d != self.dir) {
                            // Shorten the home directory to "~".
                            let label = match home.as_deref().and_then(|h| d.strip_prefix(h).ok()) {
                                Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
                                Some(rest) => format!("~/{}", rest.display()),
                                None => d.display().to_string(),
                            };
                            if ui
                                .add(egui::Button::new(label).truncate())
                                .on_hover_text(d.display().to_string())
                                .clicked()
                            {
                                go = Some(d.clone());
                                ui.close();
                            }
                        }
                    });
                });
            if let Some(d) = go {
                if d.is_dir() {
                    self.navigate(d, None);
                } else {
                    self.recent_dirs.retain(|x| *x != d);
                    self.message = Some(Message {
                        text: format!("{} no longer exists", d.display()),
                        details: vec![],
                        error: true,
                        at: Instant::now(),
                    });
                }
            }
        });
    }

    /// The path, editable, with a list of matching folders while typing.
    fn path_field(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let id = ui.make_persistent_id("path");
        let mut text = std::mem::take(&mut self.path_edit);
        let typing = ui.memory(|m| m.has_focus(id)) && Path::new(&text) != self.dir;
        let color = self
            .path_error
            .as_ref()
            .map(|_| ui.visuals().error_fg_color);
        let edit = egui::TextEdit::singleline(&mut text)
            .hint_text("Folder or image path")
            .desired_width(ui.available_width() - 32.0)
            .text_color_opt(color);
        let mut completion = std::mem::take(&mut self.path_completion);
        let (out, changed) = self.folder_edit(ui, id, edit, typing, &mut completion);
        self.path_completion = completion;
        self.path_edit = text;
        let mut r = out.response.response;
        if std::mem::take(&mut self.focus_path) {
            r.request_focus();
            let mut state = out.state;
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(self.path_edit.chars().count()),
                )));
            state.store(ui.ctx(), r.id);
        }
        if changed {
            self.path_error = None;
        }
        if r.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Enter)) {
                self.open_typed_path();
                if self.path_error.is_some() {
                    r.request_focus();
                }
            } else if self.path_error.take().is_some() {
                self.path_edit = self.dir.display().to_string();
            }
        }
        if let Some(e) = &self.path_error {
            r = r.on_hover_text(e);
        }
        r
    }

    /// Shows `edit` with a list of matching folders while `typing`. Also
    /// returns whether the text changed, by typing or by completion.
    fn folder_edit(
        &self,
        ui: &mut egui::Ui,
        id: egui::Id,
        edit: egui::TextEdit<'_>,
        typing: bool,
        completion: &mut DirCompletion,
    ) -> (egui::text_edit::TextEditOutput, bool) {
        if !typing {
            *completion = DirCompletion::default();
        }
        completion.picked |=
            ui.input(|i| i.key_pressed(Key::ArrowDown) || i.key_pressed(Key::ArrowUp));
        let mut accept_keys = vec![Key::Tab];
        if completion.picked {
            accept_keys.push(Key::Enter);
        }
        let out = egui::CompletionPopup::new(id)
            .word_boundary(|c| c == '/')
            .align(egui::RectAlign::BOTTOM_START)
            .accept_keys(accept_keys)
            .show(
                ui,
                edit.lock_focus(typing), // Tab completes
                |q| {
                    if typing {
                        self.complete_dir(q, &mut completion.dirs)
                    } else {
                        vec![]
                    }
                },
            );
        let changed = out.text_edit.response.response.changed() || out.accepted.is_some();
        if changed {
            completion.picked = false;
        }
        (out.text_edit, changed)
    }

    /// Folders that start with the name being typed. They are listed on a
    /// thread, once per parent folder.
    fn complete_dir(
        &self,
        q: &egui::CompletionQuery<'_>,
        listed: &mut Option<PathDirs>,
    ) -> Vec<egui::Suggestion> {
        let head: String = q.text.chars().take(q.word_range.start.0).collect();
        let parent = self.resolve_target(&head);
        if listed.as_ref().is_none_or(|d| d.parent != parent) {
            *listed = Some(PathDirs::list(parent, self.sort, self.ctx.clone()));
        }
        let dirs = listed.as_mut().unwrap();
        if let Ok(names) = dirs.rx.try_recv() {
            dirs.names = names;
        }
        let hidden = self.show_hidden || q.word.starts_with('.');
        dirs.names
            .iter()
            .filter(|n| n.starts_with(q.word) && (hidden || !n.starts_with('.')))
            .take(100)
            .map(|n| egui::Suggestion::new(format!("{n}/")).content(n.clone()))
            .collect()
    }

    /// Go to the folder or image typed into the path field.
    fn open_typed_path(&mut self) {
        if self.path_edit.trim().is_empty() {
            self.path_edit = self.dir.display().to_string();
            return;
        }
        let p = self.resolve_target(&self.path_edit);
        match std::fs::metadata(&p) {
            Ok(m) if m.is_dir() => self.navigate(p, None),
            Ok(_) => {
                let d = p.parent().unwrap_or(Path::new("/")).to_path_buf();
                self.navigate(d, Some(p));
            }
            Err(e) => {
                self.path_error = Some(match e.kind() {
                    std::io::ErrorKind::NotFound => "No such file or folder".to_string(),
                    _ => format!("Cannot open: {e}"),
                });
            }
        }
    }

    /// Zoom / fit: shows the current state, also lets you pick one.
    fn fit_box(&mut self, ui: &mut egui::Ui) {
        let current = self.viewer.fit_mode();
        let text = match self.viewer.manual_zoom_pct() {
            Some(p) => format!("{p:.0} %"),
            None => current.label().to_string(),
        };
        let manual = self.viewer.manual_zoom_pct().is_some();
        egui::ComboBox::from_id_salt("fit")
            .selected_text(text)
            .width(96.0)
            .show_ui(ui, |ui| {
                let key = |cmd| commands::get(cmd).direct_text().unwrap();
                for m in FitMode::ALL {
                    let cmd = if m == FitMode::Width {
                        Cmd::FitWidth
                    } else {
                        Cmd::Fit
                    };
                    let button = egui::Button::selectable(!manual && m == current, m.label())
                        .shortcut_text(key(cmd));
                    if ui.add(button).clicked() {
                        self.viewer.set_fit_mode(m);
                    }
                }
                if ui
                    .add(
                        egui::Button::selectable(false, "100 %")
                            .shortcut_text(key(Cmd::ZoomActual)),
                    )
                    .clicked()
                {
                    self.viewer.zoom_request = Some(ZoomReq::Actual);
                }
            })
            .response
            .on_hover_text(commands::localize("Zoom (+/- or Ctrl+wheel)"));
    }

    /// Settings that change what is listed or how, if not the default.
    fn status_modes(&self, ui: &mut egui::Ui) {
        let modes = [
            (self.recursive, "Recursive"),
            (self.viewer.mode == Mode::Stream, "Stream"),
            (self.sort.key == SortKey::Date, "By date"),
            (self.sort.descending, "Descending"),
        ];
        let on: Vec<&str> = modes.iter().filter(|m| m.0).map(|m| m.1).collect();
        if !on.is_empty() {
            ui.separator();
            ui.add(egui::Label::new(on.join(" · ")).truncate());
        }
    }

    /// Modification date and size of the current image (one stat per change).
    fn current_meta(&mut self) -> (String, Option<u64>) {
        let i = self.selected;
        let key = key_for(&self.listing, i);
        if self.date_cache.as_ref().is_none_or(|(k, ..)| *k != key) {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(self.listing.path(i)).ok();
            let mtime = self.listing.mtime(i).or_else(|| {
                let m = meta.as_ref()?;
                Some(m.mtime() * 1_000_000_000 + m.mtime_nsec())
            });
            self.date_cache = Some((
                key,
                mtime.map(fmt_time).unwrap_or_default(),
                meta.map(|m| m.len()),
            ));
        }
        self.date_cache
            .as_ref()
            .map(|(_, date, size)| (date.clone(), *size))
            .unwrap_or_default()
    }

    /// Name and details of the current image, in the corner of `area`.
    fn info_overlay(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        if self.listing.is_empty() {
            return;
        }
        let (date, size) = self.current_meta();
        let l = &self.listing;
        let i = self.selected;
        let name = if l.recursive {
            l.path(i)
                .strip_prefix(&l.root)
                .map_or_else(|_| l.path(i), Path::to_path_buf)
                .display()
                .to_string()
        } else {
            l.name(i).into_owned()
        };
        let mut details = Vec::new();
        if let Some(FullEntry::Ready(f)) = self.full.peek(key_for(l, i)) {
            details.push(format!("{}×{}", f.orig[0], f.orig[1]));
        }
        details.extend(size.map(crate::sizes::fmt_size));
        details.extend(Some(date).filter(|d| !d.is_empty()));

        let (margin, padding) = (10.0, egui::vec2(10.0, 6.0));
        let galley = ui.painter().layout(
            format!("{name}\n{}", details.join("  ·  ")),
            egui::FontId::proportional(14.0),
            egui::Color32::WHITE,
            (area.width() - 2.0 * (margin + padding.x)).max(50.0),
        );
        let text = egui::Align2::LEFT_BOTTOM
            .align_size_within_rect(galley.size(), area.shrink(margin).shrink2(padding));
        ui.painter().rect_filled(
            text.expand2(padding),
            6.0,
            egui::Color32::from_black_alpha(150),
        );
        // Not selectable, so clicks and drags still reach the image.
        ui.put(text, egui::Label::new(galley).selectable(false));
    }

    /// Running operation or last message, then a line about the folder.
    fn status(&mut self, ui: &mut egui::Ui) {
        if let Some(job) = &self.op {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!(
                    "{}… {} / {}",
                    job.kind.verb(),
                    fmt_n(job.progress.load(Ordering::Relaxed)),
                    fmt_n(job.total)
                ));
                if ui.small_button("Cancel").clicked() {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            });
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        } else if let Some(m) = &self.message {
            let ttl = if m.error { 30 } else { 8 };
            if m.at.elapsed() < Duration::from_secs(ttl) {
                let mut rt = egui::RichText::new(&m.text);
                if m.error {
                    rt = rt.color(ui.visuals().warn_fg_color);
                }
                let r = ui.add(egui::Label::new(rt).wrap());
                if !m.details.is_empty() {
                    r.on_hover_ui(|ui| {
                        for d in m.details.iter().take(30) {
                            ui.label(d);
                        }
                        if m.details.len() > 30 {
                            ui.label(format!("… and {} more", m.details.len() - 30));
                        }
                    });
                }
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
        }
        ui.horizontal(|ui| {
            if let Some(job) = &self.scan {
                ui.spinner();
                let text = format!(
                    "Scanning… {} images in {} folders",
                    fmt_n(job.progress.files.load(Ordering::Relaxed)),
                    fmt_n(job.progress.dirs.load(Ordering::Relaxed))
                );
                ui.add(egui::Label::new(text).truncate());
                return;
            }
            if !self.marks.is_empty() {
                ui.strong(format!("{} selected", fmt_n(self.marks.len())));
                ui.separator();
            }
            let l = &self.listing;
            let text = if l.is_empty() {
                "No images".to_string()
            } else {
                // Total size of the listed images; "…" while counting.
                let total = match (&self.sizes, &self.size_job) {
                    (Some(s), _) if s.listing_id == l.id => {
                        format!(" ({} total)", crate::sizes::fmt_size(s.total))
                    }
                    (_, Some(j)) if j.listing_id == l.id => {
                        ui.ctx().request_repaint_after(Duration::from_millis(200));
                        let c = j.counted.load(Ordering::Relaxed);
                        format!(" ({}… total)", crate::sizes::fmt_size(c))
                    }
                    _ => String::new(),
                };
                format!("{} / {}{total}", fmt_n(self.selected + 1), fmt_n(l.len()))
            };
            ui.add(egui::Label::new(text).truncate());
            self.status_modes(ui);
        });
        if self.debug {
            self.status_debug(ui);
        }
    }

    fn status_debug(&self, ui: &mut egui::Ui) {
        let mut parts = Vec::new();
        if !self.frame_times.is_empty() {
            let max = self.frame_times.iter().max().unwrap();
            let avg = self.frame_times.iter().map(|&x| x as u64).sum::<u64>()
                / self.frame_times.len() as u64;
            parts.push(format!("ui: avg {avg} µs, max {max} µs"));
        }
        if let Some((d, n)) = self.last_scan {
            let ms = d.as_secs_f64() * 1000.0;
            parts.push(format!("listed {} in {ms:.0} ms", fmt_n(n)));
        }
        parts.push(format!("thumbnails: {} queued", self.thumbs.pending()));
        ui.weak(parts.join(" · "));
    }
}

/// State of the folder completion of a text field.
#[derive(Default)]
struct DirCompletion {
    dirs: Option<PathDirs>,
    /// The arrow keys were used in the list: Enter accepts.
    picked: bool,
}

/// The folders in `parent`, for completing a typed path.
struct PathDirs {
    parent: PathBuf,
    names: Vec<String>,
    rx: crossbeam_channel::Receiver<Vec<String>>,
}

impl PathDirs {
    fn list(parent: PathBuf, sort: Sort, ctx: egui::Context) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let dir = parent.clone();
        std::thread::spawn(move || {
            let names = crate::scan::list_subdirs(&dir, true, sort)
                .into_iter()
                // Names that aren't UTF-8 can't be typed.
                .filter(|(_, path)| path.file_name().is_some_and(|n| n.to_str().is_some()))
                .map(|(name, _)| name)
                .collect();
            let _ = tx.send(names);
            ctx.request_repaint();
        });
        PathDirs {
            parent,
            names: vec![],
            rx,
        }
    }
}

/// A row of the "Open with…" list.
fn app_row(ui: &mut egui::Ui, i: usize, app: &Application) -> egui::Response {
    let key = if i < 9 {
        format!("{}", i + 1)
    } else {
        String::new()
    };
    let row_h = ui.text_style_height(&egui::TextStyle::Button);
    let key = egui::RichText::new(key)
        .monospace()
        .strong()
        .atom_size(egui::vec2(14.0, row_h));
    let mut button = egui::Button::new((key, app.name.as_str()))
        .frame_when_inactive(false)
        .truncate()
        .min_size(egui::vec2(ui.available_width(), 0.0));
    if app.default {
        button = button.shortcut_text("default");
    }
    let r = ui.add(button);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &app.name));
    r
}

fn recent_popup_id() -> egui::Id {
    egui::Id::unique("recent_dirs")
}

/// Tooltip text, e.g. "Parent folder (Alt+Left)".
fn hint(cmd: Cmd) -> String {
    let c = commands::get(cmd);
    match c.direct_text() {
        Some(key) => format!("{} ({key})", c.label),
        None => c.label.to_string(),
    }
}

fn is_modifier(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::SuperLeft
            | Key::SuperRight
            | Key::CapsLock
    )
}

/// Format ns-since-epoch as local "YYYY-MM-DD HH:MM:SS".
fn fmt_time(ns: i64) -> String {
    let t: libc::time_t = ns.div_euclid(1_000_000_000);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes into our tm.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// A modal dialog with room around its content.
fn dialog(ctx: &egui::Context, id: &str) -> egui::Modal {
    egui::Modal::new(egui::Id::unique(id))
        .frame(egui::Frame::popup(&ctx.global_style()).inner_margin(20))
}

/// The bottom row of a dialog, filled from the right: primary button first.
fn dialog_buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(16.0);
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
        egui::Sides::new().show(ui, |_| {}, add);
    });
}

fn fmt_n(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl eframe::App for App {
    #[cfg(target_os = "linux")]
    fn on_exit(&mut self) {
        self.pinch = None; // before winit closes the display
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, SETTINGS_KEY, &self.settings());
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let t0 = std::time::Instant::now();
        self.frame_ui(ui);
        if self.debug {
            let us = t0.elapsed().as_micros();
            self.frame_times.push_back(us as u32);
            if self.frame_times.len() > 120 {
                self.frame_times.pop_front();
            }
        }
    }
}

impl App {
    fn frame_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll_scan();
        self.poll_sizes();
        self.poll_op();
        self.poll_opened();
        self.poll_changed(&ctx);
        self.thumbs.poll(&ctx);
        self.full.poll(&ctx);
        let ppp = ctx.pixels_per_point();
        #[cfg(target_os = "linux")]
        if let Some(p) = &self.pinch {
            self.viewer.pinch = p.pinch.take(ppp);
        }
        self.scroll.update(&ctx, self.viewer.pinch.is_some());
        self.grid.touchpad = self.scroll.touchpad;
        self.handle_keys(&ctx);
        self.poll_dir_step();
        self.viewer.ignore_clicks = Popup::is_any_open(&ctx);
        self.thumbs
            .set_flavor(Flavor::for_pixels(self.thumb_pt * ppp));

        let listing = self.listing.clone();
        let mut grid_order = Vec::new();
        let mut grid_visible = (0, 0);
        if !self.fullscreen {
            egui::Panel::left("side")
                .resizable(true)
                .default_size(380.0)
                .size_range(160.0..=2000.0)
                .show(ui, |ui| {
                    egui::Panel::top("toolbar").show(ui, |ui| {
                        ui.add_space(2.0);
                        self.toolbar(ui);
                        ui.add_space(2.0);
                    });
                    egui::Panel::bottom("status").show(ui, |ui| self.status(ui));
                    egui::Panel::top("tree")
                        .resizable(true)
                        .default_size(260.0)
                        .size_range(60.0..=4000.0)
                        .show(ui, |ui| {
                            // Clicking elsewhere takes the keyboard back.
                            let rect = ui.max_rect();
                            self.tree_focus &= !ui.input(|i| {
                                i.pointer.any_pressed()
                                    && i.pointer.interact_pos().is_some_and(|p| !rect.contains(p))
                            });
                            let out = self.tree.ui(ui, self.tree_focus);
                            if let Some(dir) = out.clicked.filter(|d| *d != self.dir) {
                                self.navigate(dir, None);
                            }
                            if let Some(dir) = out.rename {
                                self.open_rename_dir_dialog(dir);
                            }
                            if let Some((dir, files)) =
                                out.dropped.filter(|(_, f)| f.listing_id == self.listing.id)
                            {
                                self.start_op(
                                    OpKind::Move(dir),
                                    files.items.clone(),
                                    files.listing_id,
                                );
                            }
                        });
                    let sel = (!listing.is_empty()).then_some(self.selected);
                    let out = grid_ui(
                        ui,
                        &mut self.grid,
                        &listing,
                        sel,
                        &self.marks,
                        self.thumb_pt,
                        &mut self.thumbs,
                    );
                    let mods = ui.input(|i| i.modifiers);
                    if let Some(i) = out.clicked {
                        self.grid_click(i, mods);
                    }
                    if let Some(i) = out.secondary_clicked.filter(|&i| !self.marks.contains(i)) {
                        self.grid_click(i, Modifiers::NONE);
                    }
                    if let Some(i) = out.drag_from {
                        let items = if self.marks.contains(i) {
                            self.targets()
                        } else {
                            vec![(i, listing.path(i))]
                        };
                        DragAndDrop::set_payload(
                            &ctx,
                            DragFiles {
                                listing_id: listing.id,
                                items,
                            },
                        );
                    }
                    if !listing.is_empty() {
                        out.response.context_menu(|ui| self.context_menu(ui));
                    }
                    if let Some(i) = out.double_clicked {
                        self.select(i);
                        self.set_fullscreen(&ctx, true);
                    }
                    grid_order = out.order;
                    grid_visible = out.visible;
                });
        }
        let mut wanted = None;
        egui::CentralPanel::no_frame().show(ui, |ui| {
            if self.fullscreen {
                self.menus(ui, false);
            }
            let area = ui.available_rect_before_wrap();
            let sel = (!listing.is_empty()).then_some(self.selected);
            let out = self
                .viewer
                .ui(ui, &listing, sel, &mut self.full, &mut self.thumbs);
            if let Some(i) = out.select {
                self.selected = i;
                if self.marks.is_empty() {
                    self.anchor = i;
                }
                self.grid.ensure_visible = Some(i);
            }
            wanted = out.wanted;
            if self.info {
                self.info_overlay(ui, area);
            }
        });

        // Thumbnails: grid first; in fullscreen, those near the current image
        // (used as instant previews while the full image decodes).
        if !listing.is_empty() && (self.fullscreen || grid_order.is_empty()) {
            let s = self.selected;
            let lo = s.saturating_sub(8);
            let hi = (s + 16).min(listing.len());
            grid_order = (s..hi).chain((lo..s).rev()).collect();
            grid_visible = (lo, hi);
        }
        self.thumbs.request(&listing, &grid_order, grid_visible);
        match wanted {
            Some(req) => self.full.request(&listing, req),
            None => self.full.cancel(),
        }
        if self.scan.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // Drag feedback next to the pointer.
        if let (Some(p), Some(pos)) = (
            DragAndDrop::payload::<DragFiles>(&ctx),
            ctx.pointer_hover_pos(),
        ) {
            let n = p.items.len();
            let text = if n == 1 {
                "Move 1 file".to_string()
            } else {
                format!("Move {} files", fmt_n(n))
            };
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                egui::Id::unique("dnd"),
            ));
            let galley = painter.layout_no_wrap(
                text,
                egui::FontId::proportional(13.0),
                egui::Color32::WHITE,
            );
            let rect =
                egui::Rect::from_min_size(pos + egui::vec2(14.0, 10.0), galley.size()).expand(5.0);
            painter.rect_filled(rect, 4.0, ctx.global_style().visuals.selection.bg_fill);
            painter.galley(
                rect.min + egui::vec2(5.0, 5.0),
                galley,
                egui::Color32::WHITE,
            );
        }
        self.dialogs(&ctx);
        self.hide_pointer(&ctx);
        self.update_title(&ctx);
    }
}

#[cfg(test)]
mod tests;
