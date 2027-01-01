//! Lazily-loaded folder tree. Children are listed on background threads, and
//! only the visible rows are laid out, so huge directories never block the UI.
//! Each visible row shows a tiny thumbnail of an image in that folder.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};
use egui::{ColorImage, Key, Sense, TextureHandle, TextureOptions, Ui, Vec2};

use crate::decode;
use crate::fileops::DragFiles;
use crate::pool::{Job, Pool};
use crate::scan::{self, Sort};
use crate::thumbs::{Flavor, ThumbCache, ThumbOutcome};

/// Folder thumbnails: a tiny image of some picture directly in each folder,
/// for the visible tree rows only. Found on a low-priority worker (one
/// `getdents` call for most folders, no full scan), from the shared
/// thumbnail cache.
struct DirThumbs {
    pool: Pool<Option<ColorImage>>,
    cache: Arc<ThumbCache>,
    /// Per folder (path hash): its thumbnail, or `None` if it has no image.
    done: HashMap<u64, Option<TextureHandle>>,
    /// Folders requested last frame (skip re-queuing when unchanged).
    sig: Vec<u64>,
    /// Reloaded: cached thumbnails may be outdated.
    check: bool,
}

/// Pixel size the folder thumbnails are scaled to (fits a tree row).
const DIR_THUMB_PX: u32 = 32;
/// Entries read looking for an image before giving up on a folder.
const DIR_THUMB_SCAN_LIMIT: usize = 100_000;

fn path_key(p: &Path) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

impl DirThumbs {
    fn new(ctx: &egui::Context, cache: Arc<ThumbCache>) -> Self {
        let c = ctx.clone();
        DirThumbs {
            pool: Pool::new("dirthumb", 1, 10, move || c.request_repaint()),
            cache,
            done: HashMap::new(),
            sig: vec![],
            check: false,
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Some((key, img)) = self.pool.try_recv() {
            let tex = img.map(|img| ctx.load_texture("dirthumb", img, TextureOptions::LINEAR));
            self.done.insert(key, tex);
        }
        // Bounded memory (tiny textures; a few thousand is ~16 MB).
        if self.done.len() > 4000 {
            self.done.clear();
        }
    }

    fn get(&self, key: u64) -> Option<&TextureHandle> {
        self.done.get(&key).and_then(Option::as_ref)
    }

    /// Request thumbnails for these folders (visible rows), most important
    /// first.
    fn request(&mut self, dirs: Vec<(u64, PathBuf)>) {
        let keys: Vec<u64> = dirs.iter().map(|(k, _)| *k).collect();
        if keys == self.sig {
            return;
        }
        self.sig = keys;
        let check = self.check;
        let jobs: Vec<(u64, Job<Option<ColorImage>>)> = dirs
            .into_iter()
            .filter(|(k, _)| !self.done.contains_key(k))
            .map(|(k, dir)| {
                let cache = self.cache.clone();
                let job: Job<Option<ColorImage>> = Box::new(move || {
                    let img = scan::first_image(&dir, DIR_THUMB_SCAN_LIMIT)?;
                    let ThumbOutcome::Ok(t) = cache.get(&img, Flavor::Normal, check) else {
                        return None;
                    };
                    let t = image::RgbaImage::from_raw(t.width, t.height, t.pixels)?;
                    let t = decode::fit_within(t, DIR_THUMB_PX, DIR_THUMB_PX).ok()?;
                    let size = [t.width() as usize, t.height() as usize];
                    Some(ColorImage::from_rgba_unmultiplied(size, t.as_raw()))
                });
                (k, job)
            })
            .collect();
        self.pool.set_jobs(jobs);
    }

    fn clear(&mut self) {
        self.done.clear();
        self.sig.clear();
    }
}

pub struct TreeOut {
    /// A directory the user clicked on.
    pub clicked: Option<PathBuf>,
    /// Files dropped onto a directory.
    pub dropped: Option<(PathBuf, Arc<DragFiles>)>,
    /// "Rename folder…" chosen in a row's context menu.
    pub rename: Option<PathBuf>,
}

struct Node {
    name: String,
    path: PathBuf,
    children: Option<Vec<usize>>,
    expanded: bool,
    loading: bool,
}

impl Node {
    /// False only once it is known to have none.
    fn has_children(&self) -> bool {
        self.children.as_ref().is_none_or(|c| !c.is_empty())
    }
}

pub struct DirTree {
    nodes: Vec<Node>,
    tx: Sender<(usize, Vec<(String, PathBuf)>)>,
    rx: Receiver<(usize, Vec<(String, PathBuf)>)>,
    /// Flattened visible rows: (node, depth). Rebuilt when `dirty`.
    rows: Vec<(usize, usize)>,
    dirty: bool,
    /// Path we are expanding towards (set by `reveal`).
    reveal: Option<PathBuf>,
    selected: Option<PathBuf>,
    scroll_to_selected: bool,
    /// Directory just clicked in the tree: it is visible, so `reveal` must
    /// not re-centre the view (rows would jump under the pointer).
    clicked: Option<PathBuf>,
    /// Folder the keyboard is on (shown while the tree has the keyboard), and
    /// its row, or that of its closest visible parent.
    cursor: PathBuf,
    cursor_row: usize,
    /// Scroll just enough to show the cursor.
    show_cursor: bool,
    /// Rows that fit in the view.
    page: usize,
    pub show_hidden: bool,
    sort: Sort,
    ctx: egui::Context,
    thumbs: DirThumbs,
}

impl DirTree {
    pub fn new(ctx: egui::Context, thumb_cache: Arc<ThumbCache>) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let root = Node {
            name: "/".into(),
            path: PathBuf::from("/"),
            children: None,
            expanded: false,
            loading: false,
        };
        let mut t = DirTree {
            nodes: vec![root],
            tx,
            rx,
            rows: vec![],
            dirty: true,
            reveal: None,
            selected: None,
            scroll_to_selected: false,
            clicked: None,
            cursor: PathBuf::from("/"),
            cursor_row: 0,
            show_cursor: false,
            page: 1,
            show_hidden: false,
            sort: Sort::default(),
            thumbs: DirThumbs::new(&ctx, thumb_cache),
            ctx,
        };
        t.expand(0);
        t
    }

    fn request_children(&mut self, id: usize, force: bool) {
        let n = &mut self.nodes[id];
        if (n.children.is_some() && !force) || n.loading {
            return;
        }
        n.loading = true;
        let (path, tx, ctx, hidden, sort) = (
            n.path.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            self.show_hidden,
            self.sort,
        );
        rayon::spawn(move || {
            let _ = tx.send((id, scan::list_subdirs(&path, hidden, sort)));
            ctx.request_repaint();
        });
    }

    /// Re-list every loaded directory in a new order (expansion is kept).
    pub fn set_sort(&mut self, sort: Sort) {
        if sort == self.sort {
            return;
        }
        self.sort = sort;
        self.scroll_to_selected = true;
        for id in 0..self.nodes.len() {
            if self.nodes[id].children.is_some() {
                self.request_children(id, true);
            }
        }
    }

    /// Re-list the children of `path` (e.g. after creating a folder in it).
    pub fn refresh(&mut self, path: &Path) {
        if let Some(id) = self
            .nodes
            .iter()
            .position(|n| n.path == path && n.children.is_some())
        {
            self.request_children(id, true);
        }
    }

    fn expand(&mut self, id: usize) {
        self.nodes[id].expanded = true;
        self.request_children(id, false);
        self.dirty = true;
    }

    /// Select `path`, expand the tree down to it and expand it too.
    pub fn reveal(&mut self, path: &Path) {
        self.selected = Some(path.to_path_buf());
        self.reveal = Some(path.to_path_buf());
        self.scroll_to_selected = self.clicked.take().as_deref() != Some(path);
        self.advance_reveal();
        self.set_cursor(path.to_path_buf());
    }

    fn set_cursor(&mut self, path: PathBuf) {
        self.cursor = path;
        self.cursor_row = self.row_of(&self.cursor);
    }

    /// Row of `path`, or of its closest visible parent.
    fn row_of(&self, path: &Path) -> usize {
        let mut id = 0;
        while self.nodes[id].path != path && self.nodes[id].expanded {
            let mut children = self.nodes[id].children.iter().flatten();
            match children.find(|&&c| path.starts_with(&self.nodes[c].path)) {
                Some(&c) => id = c,
                None => break,
            }
        }
        self.rows.iter().position(|r| r.0 == id).unwrap_or(0)
    }

    /// Put the cursor on the open folder.
    pub fn cursor_to_selected(&mut self) {
        if let Some(p) = self.selected.clone() {
            self.set_cursor(p);
            self.show_cursor = true;
        }
    }

    /// Move the cursor, expand or collapse its folder; Enter returns the
    /// folder to open.
    pub fn key(&mut self, key: Key) -> Option<PathBuf> {
        if self.dirty {
            self.rebuild_rows();
        }
        let last = self.rows.len().checked_sub(1)?;
        let row = self.cursor_row;
        let (id, depth) = self.rows[row];
        let node = &self.nodes[id];
        let to = match key {
            Key::ArrowUp => row.saturating_sub(1),
            Key::ArrowDown => row + 1,
            Key::PageUp => row.saturating_sub(self.page),
            Key::PageDown => row + self.page,
            Key::Home => 0,
            Key::End => last,
            Key::ArrowLeft if node.expanded && node.has_children() => {
                self.nodes[id].expanded = false;
                self.dirty = true;
                row
            }
            Key::ArrowLeft => {
                let parent = self.rows[..row].iter().rposition(|r| r.1 < depth);
                parent.unwrap_or(row)
            }
            Key::ArrowRight if !node.expanded => {
                self.expand(id);
                row
            }
            Key::ArrowRight if node.has_children() => row + 1,
            Key::Enter => {
                let path = node.path.clone();
                // Visible already: don't re-centre the view.
                self.clicked = Some(path.clone());
                return Some(path);
            }
            _ => row,
        };
        self.cursor_row = to.min(last);
        self.cursor = self.nodes[self.rows[self.cursor_row].0].path.clone();
        self.show_cursor = true;
        None
    }

    /// The folder above (-1) or below (1) the open one in the tree. `Err`
    /// while subfolders are still being listed.
    pub fn neighbour(&mut self, step: isize) -> Result<Option<PathBuf>, ()> {
        self.poll();
        if self.dirty {
            self.rebuild_rows();
        }
        let Some(selected) = &self.selected else {
            return Ok(None);
        };
        let row = self.row_of(selected);
        let node = &self.nodes[self.rows[row].0];
        if self.reveal.is_some() || node.loading {
            return Err(());
        }
        let to = if step < 0 && node.path != *selected {
            Some(row) // the closest visible parent
        } else {
            row.checked_add_signed(step)
        };
        let path = to
            .and_then(|r| self.rows.get(r))
            .map(|r| self.nodes[r.0].path.clone());
        if path.is_some() {
            self.clicked.clone_from(&path);
            self.show_cursor = true;
        }
        Ok(path)
    }

    fn advance_reveal(&mut self) {
        let Some(target) = self.reveal.clone() else {
            return;
        };
        // Walk from root along loaded children as far as we can.
        let mut id = 0;
        loop {
            if self.nodes[id].path == target {
                self.reveal = None;
                if !self.nodes[id].expanded {
                    self.expand(id);
                }
                self.dirty = true;
                return;
            }
            if !self.nodes[id].expanded {
                self.expand(id);
            }
            let Some(children) = &self.nodes[id].children else {
                return;
            }; // wait for load
            match children
                .iter()
                .find(|&&c| target.starts_with(&self.nodes[c].path))
            {
                Some(&c) => id = c,
                None => {
                    self.reveal = None; // target not in tree (e.g. hidden dir)
                    return;
                }
            }
        }
    }

    /// Find the thumbnail of `dir` again.
    pub fn forget_thumb(&mut self, dir: &Path) {
        self.thumbs.poll(&self.ctx);
        self.thumbs.done.remove(&path_key(dir));
        self.thumbs.sig.clear();
    }

    /// Load all folder thumbnails again (folders have new names).
    pub fn forget_thumbs(&mut self) {
        self.thumbs.clear();
    }

    pub fn reload(&mut self) {
        let root = Node {
            name: "/".into(),
            path: PathBuf::from("/"),
            children: None,
            expanded: false,
            loading: false,
        };
        self.nodes = vec![root];
        self.thumbs.clear();
        self.thumbs.check = true;
        // Results from old requests would refer to stale ids; swap channel.
        let (tx, rx) = crossbeam_channel::unbounded();
        self.tx = tx;
        self.rx = rx;
        self.expand(0);
        if let Some(s) = self.selected.clone() {
            self.reveal(&s);
        }
    }

    fn poll(&mut self) {
        while let Ok((id, kids)) = self.rx.try_recv() {
            // On a re-list, reuse existing nodes (keeps their expansion state).
            let old: HashMap<PathBuf, usize> = self.nodes[id]
                .children
                .iter()
                .flatten()
                .map(|&c| (self.nodes[c].path.clone(), c))
                .collect();
            let mut children = Vec::with_capacity(kids.len());
            for (name, path) in kids {
                match old.get(&path) {
                    Some(&c) => children.push(c),
                    None => {
                        children.push(self.nodes.len());
                        self.nodes.push(Node {
                            name,
                            path,
                            children: None,
                            expanded: false,
                            loading: false,
                        });
                    }
                }
            }
            let n = &mut self.nodes[id];
            n.loading = false;
            n.children = Some(children);
            self.dirty = true;
            self.advance_reveal();
        }
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        let mut stack = vec![(0usize, 0usize)];
        while let Some((id, depth)) = stack.pop() {
            self.rows.push((id, depth));
            let n = &self.nodes[id];
            if let Some(ch) = n.children.as_ref().filter(|_| n.expanded) {
                for &c in ch.iter().rev() {
                    stack.push((c, depth + 1));
                }
            }
        }
        self.dirty = false;
        self.cursor_row = self.row_of(&self.cursor);
    }

    #[cfg(test)]
    pub fn cursor(&self) -> &Path {
        &self.nodes[self.rows[self.cursor_row].0].path
    }

    #[cfg(test)]
    pub fn is_listed(&self) -> bool {
        self.reveal.is_none() && !self.nodes.iter().any(|n| n.loading)
    }

    /// Whether the folder's thumbnail is loaded (tests).
    #[cfg(test)]
    pub fn has_thumb(&self, dir: &Path) -> bool {
        self.thumbs.get(path_key(dir)).is_some()
    }

    /// Draw the tree. `focused`: it has the keyboard (see `key`).
    pub fn ui(&mut self, ui: &mut Ui, focused: bool) -> TreeOut {
        self.poll();
        self.thumbs.poll(ui.ctx());
        if self.dirty {
            self.rebuild_rows();
        }
        let mut want_thumbs = Vec::new();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut clicked = None;
        let mut dropped = None;
        let mut rename = None;
        let mut toggle = None;
        let mut expand = None;
        let mut sa = egui::ScrollArea::both()
            .auto_shrink([false, false])
            .id_salt("dirtree");
        if self.scroll_to_selected && self.reveal.is_none() && !self.nodes.iter().any(|n| n.loading)
        {
            let row = self.selected.as_ref().and_then(|sel| {
                self.rows
                    .iter()
                    .position(|&(id, _)| &self.nodes[id].path == sel)
            });
            if let Some(r) = row {
                let spacing = ui.spacing().item_spacing.y;
                let y = r as f32 * (row_h + spacing) - ui.available_height() / 2.0;
                sa = sa.vertical_scroll_offset(y.max(0.0));
            }
            self.scroll_to_selected = false;
        }
        let pitch = row_h + ui.spacing().item_spacing.y;
        self.page = ((ui.available_height() / pitch) as usize).max(1);
        let show_cursor = std::mem::take(&mut self.show_cursor);
        sa.show_rows(ui, row_h, self.rows.len(), |ui, range| {
            if show_cursor {
                let y = ui.cursor().top() + (self.cursor_row as f32 - range.start as f32) * pitch;
                ui.scroll_to_rect_animation(
                    egui::Rect::from_x_y_ranges(ui.clip_rect().x_range(), y..=y + row_h),
                    None,
                    egui::style::ScrollAnimation::none(),
                );
            }
            let first = range.start;
            for (i, &(id, depth)) in self.rows[range].iter().enumerate() {
                let n = &self.nodes[id];
                let is_sel = self.selected.as_deref() == Some(n.path.as_path());
                let (rect, resp) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width().max(200.0 + depth as f32 * 14.0), row_h),
                    Sense::click(),
                );
                let painter = ui.painter();
                let vis = ui.visuals();
                if resp.dnd_hover_payload::<DragFiles>().is_some() {
                    painter.rect_filled(rect, 2.0, vis.widgets.active.bg_fill);
                    painter.rect_stroke(rect, 2.0, vis.selection.stroke, egui::StrokeKind::Inside);
                } else if is_sel {
                    painter.rect_filled(rect, 2.0, vis.selection.bg_fill);
                } else if resp.hovered() {
                    painter.rect_filled(rect, 2.0, vis.widgets.hovered.bg_fill);
                }
                if focused && first + i == self.cursor_row {
                    let stroke = egui::Stroke::new(2.0_f32, vis.selection.stroke.color);
                    painter.rect_stroke(rect, 2.0, stroke, egui::StrokeKind::Inside);
                }
                let x0 = rect.left() + 4.0 + depth as f32 * 14.0;
                let arrow_rect =
                    egui::Rect::from_min_size(egui::pos2(x0, rect.top()), Vec2::new(14.0, row_h));
                if n.has_children() {
                    let c = arrow_rect.center();
                    let col = if n.loading {
                        vis.weak_text_color()
                    } else {
                        vis.text_color()
                    };
                    let pts = if n.expanded {
                        vec![
                            c + Vec2::new(-4.0, -2.0),
                            c + Vec2::new(4.0, -2.0),
                            c + Vec2::new(0.0, 3.0),
                        ]
                    } else {
                        vec![
                            c + Vec2::new(-2.0, -4.0),
                            c + Vec2::new(3.0, 0.0),
                            c + Vec2::new(-2.0, 4.0),
                        ]
                    };
                    painter.add(egui::Shape::convex_polygon(pts, col, egui::Stroke::NONE));
                }
                let color = if is_sel {
                    vis.selection.stroke.color
                } else {
                    vis.text_color()
                };
                // Tiny folder thumbnail before the name, centred in a fixed
                // slot so names stay aligned (row height unchanged).
                let thumb_h = row_h - 4.0;
                let slot_w = (1.5 * thumb_h).round();
                let key = path_key(&n.path);
                if let Some(tex) = self.thumbs.get(key) {
                    let s = tex.resolution_vec2();
                    let size = s * (thumb_h / s.y).min(slot_w / s.x);
                    let slot = egui::Rect::from_min_size(
                        egui::pos2(x0 + 16.0, rect.top()),
                        Vec2::new(slot_w, row_h),
                    );
                    let r = egui::Rect::from_center_size(slot.center(), size);
                    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                    painter.image(tex.id(), r, uv, egui::Color32::WHITE);
                }
                painter.text(
                    egui::pos2(x0 + 16.0 + slot_w + 4.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    &n.name,
                    egui::TextStyle::Body.resolve(ui.style()),
                    color,
                );
                want_thumbs.push((key, n.path.clone()));
                if let Some(p) = resp.dnd_release_payload::<DragFiles>() {
                    dropped = Some((n.path.clone(), p));
                }
                if n.path.parent().is_some() {
                    resp.context_menu(|ui| {
                        if ui.button("Rename folder…").clicked() {
                            rename = Some(n.path.clone());
                            ui.close();
                        }
                    });
                }
                if resp.clicked() {
                    let on_arrow = resp
                        .interact_pointer_pos()
                        .is_some_and(|p| arrow_rect.contains(p));
                    if on_arrow {
                        // The arrow toggles; the name selects and expands.
                        toggle = Some(id);
                    } else {
                        clicked = Some(n.path.clone());
                        expand = Some(id);
                    }
                }
            }
        });
        self.thumbs.request(want_thumbs);
        if let Some(id) = toggle {
            if self.nodes[id].expanded {
                self.nodes[id].expanded = false;
                self.dirty = true;
            } else {
                self.expand(id);
            }
        }
        if let Some(id) = expand.filter(|&id| !self.nodes[id].expanded) {
            self.expand(id);
        }
        if let Some(p) = &clicked {
            self.selected = Some(p.clone());
            self.clicked = Some(p.clone());
        }
        TreeOut {
            clicked,
            dropped,
            rename,
        }
    }
}
