//! Main image area: either a single image (fit / zoom / pan) or a vertical
//! stream of images that you scroll through, advancing image by image.

use egui::{Align2, Color32, Event, FontId, Pos2, Rect, Sense, Ui, Vec2, pos2, vec2};

use crate::decode::Target;
use crate::scan::Listing;
use crate::store::{FullEntry, FullRequest, FullStore, ThumbStore, key_for};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Single,
    Stream,
}

pub struct ViewerState {
    pub mode: Mode,
    /// `None` = fit to window; `Some(z)` = physical pixels per image pixel.
    pub zoom: Option<f32>,
    /// Offset of the image from the centre of the view (stream: only `x`).
    pub pan: Vec2,
    /// Scale images to the full view width instead of fitting them in the
    /// view (both modes). Tall images are then scrolled through.
    pub fit_width: bool,
    /// Automatic fit also enlarges images smaller than the view (`Z`);
    /// otherwise it stops at 100 %.
    pub fit_upscale: bool,
    /// Show the thumbnail, scaled up, until the full image is decoded. When
    /// off, single mode keeps showing the previous image instead.
    pub preview: bool,
    /// Single mode: last fully decoded image shown (kept on screen while the
    /// next one decodes when `preview` is off).
    held: Option<u64>,
    /// Single mode: image (key) on screen, also if it failed to load.
    on_screen: Option<u64>,
    /// Stream: index of the current image, which the others are laid out
    /// around...
    pub anchor: usize,
    /// ...and how far (points) its top edge is above the view's top edge
    /// (negative: below).
    pub offset: f32,
    /// Clicks don't change the image (they close a menu).
    pub ignore_clicks: bool,
    /// Requested stream navigation (+1 = forward, -1 = back), consumed in `ui`.
    pub pending_step: i32,
    /// Requested scroll in points (keyboard), consumed in `ui`.
    pub pending_scroll: f32,
    pub zoom_request: Option<ZoomReq>,
    /// Touchpad pinch this frame: scale factor and finger position (points).
    pub pinch: Option<(f32, Option<Pos2>)>,
    wheel_acc: f32,
    last_selected: Option<usize>,
    /// Where to put the image when it is (re)shown (single: if it is tall,
    /// stream: if it fits in the view).
    align: Option<Edge>,
    /// Stream: anchor index, its height when last laid out and whether it was
    /// loaded, to keep the position when its height changes (fit-width toggle,
    /// resize, loading).
    anchor_h: Option<(usize, f32, bool)>,
    /// Size images are needed at, and since when (seconds).
    target: Option<(Target, f64)>,
    /// Current image (key) if it is decoded, and since when it is shown.
    shown: Option<(u64, f64)>,
}

/// How images are scaled when not zoomed manually.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FitMode {
    /// Fit in the view, never above 100 %.
    Window,
    /// Fit in the view, enlarging small images.
    WindowEnlarge,
    /// Full view width (tall images scroll).
    Width,
}

impl FitMode {
    pub const ALL: [FitMode; 3] = [FitMode::Window, FitMode::WindowEnlarge, FitMode::Width];

    pub fn label(self) -> &'static str {
        match self {
            FitMode::Window => "Fit",
            FitMode::WindowEnlarge => "Fit, enlarge",
            FitMode::Width => "Fit width",
        }
    }
}

#[derive(Clone, Copy)]
enum Edge {
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
pub enum ZoomReq {
    Actual,
    In,
    Out,
}

impl ZoomReq {
    fn apply(self, z: f32) -> f32 {
        match self {
            ZoomReq::Actual => 1.0,
            ZoomReq::In => clamp_zoom(z * 1.25),
            ZoomReq::Out => clamp_zoom(z / 1.25),
        }
    }
}

fn clamp_zoom(z: f32) -> f32 {
    z.clamp(0.01, 64.0)
}

pub struct ViewerOut {
    /// Viewer moved the current image (wheel or click / right click in single
    /// mode, scroll in stream).
    pub select: Option<usize>,
    /// Full images to load.
    pub wanted: Option<FullRequest>,
}

const GAP: f32 = 6.0;
/// Once an image was shown this long (seconds), load it completely (full
/// resolution and all zoom levels).
const COMPLETE_AFTER: f64 = 0.5;
/// Zooming or resizing is over after this long (seconds) without a change.
const STEADY_AFTER: f64 = 0.2;
/// Stream: the image at this fraction of the view height is the current one.
const PROBE: f32 = 1.0 / 3.0;

impl Default for ViewerState {
    fn default() -> Self {
        ViewerState {
            mode: Mode::Single,
            zoom: None,
            pan: Vec2::ZERO,
            fit_width: false,
            fit_upscale: false,
            preview: false,
            held: None,
            on_screen: None,
            anchor: 0,
            offset: 0.0,
            ignore_clicks: false,
            pending_step: 0,
            pending_scroll: 0.0,
            zoom_request: None,
            pinch: None,
            wheel_acc: 0.0,
            last_selected: None,
            anchor_h: None,
            target: None,
            shown: None,
            align: Some(Edge::Top),
        }
    }
}

/// Known pixel dimensions of image `i`: from the decoded image, else the
/// thumbnail's aspect ratio (scaled to a nominal size), else unknown.
fn dims(listing: &Listing, i: usize, full: &FullStore, thumbs: &ThumbStore) -> Option<Vec2> {
    let k = key_for(listing, i);
    if let Some(FullEntry::Ready(f)) = full.peek(k) {
        return Some(vec2(f.orig[0] as f32, f.orig[1] as f32));
    }
    thumbs.peek(k).map(|t| {
        let a = t.size[0] as f32 / t.size[1].max(1) as f32;
        vec2(10000.0 * a, 10000.0) // aspect only; "large" so fit logic scales down
    })
}

/// Pixel dimensions of image `i` if it is fully decoded.
fn full_dims(listing: &Listing, i: usize, full: &FullStore) -> Option<Vec2> {
    match full.peek(key_for(listing, i)) {
        Some(FullEntry::Ready(f)) => Some(vec2(f.orig[0] as f32, f.orig[1] as f32)),
        _ => None,
    }
}

impl ViewerState {
    /// Called when the selection changes from outside the viewer.
    pub fn on_external_select(&mut self, i: usize) {
        self.anchor = i;
        self.offset = 0.0;
        self.pan = Vec2::ZERO;
        self.align = Some(Edge::Top);
        self.last_selected = Some(i);
    }

    /// `Z`: from a manual zoom, back to the automatic fit;
    /// otherwise toggle whether the automatic fit enlarges small images.
    pub fn toggle_fit(&mut self) {
        if self.zoom.is_some() {
            self.zoom = None;
            self.fit_upscale = false;
        } else {
            self.fit_upscale = !self.fit_upscale;
        }
        self.pan = Vec2::ZERO;
        self.align = Some(Edge::Top);
    }

    /// Whether image `key` is what the user sees, not the previous one while it
    /// loads (stream mode never shows another image in its place).
    pub fn shows(&self, key: u64) -> bool {
        self.mode == Mode::Stream || self.on_screen == Some(key)
    }

    pub fn fit_mode(&self) -> FitMode {
        if self.fit_width {
            FitMode::Width
        } else if self.fit_upscale {
            FitMode::WindowEnlarge
        } else {
            FitMode::Window
        }
    }

    pub fn set_fit_mode(&mut self, m: FitMode) {
        self.fit_width = m == FitMode::Width;
        if m != FitMode::Width {
            self.fit_upscale = m == FitMode::WindowEnlarge;
        }
        self.zoom = None;
        self.pan = Vec2::ZERO;
        self.align = Some(Edge::Top);
    }

    /// Manual zoom in percent, `None` when fitting.
    pub fn manual_zoom_pct(&self) -> Option<f32> {
        self.zoom.map(|z| z * 100.0)
    }

    /// Largest automatic-fit scale: 100 % unless `fit_upscale`.
    fn fit_cap(&self) -> f32 {
        if self.fit_upscale { f32::INFINITY } else { 1.0 }
    }

    /// `W`. Also drops any manual zoom so the new fit applies right away.
    pub fn toggle_fit_width(&mut self) {
        self.fit_width = !self.fit_width;
        self.zoom = None;
        self.pan = Vec2::ZERO;
        self.align = Some(Edge::Top);
    }

    /// Size (points) of image `i` in the stream.
    fn stream_item_size(
        &self,
        listing: &Listing,
        i: usize,
        full: &FullStore,
        thumbs: &ThumbStore,
        view: Vec2,
        ppp: f32,
    ) -> Vec2 {
        if let Some(z) = self.zoom
            && let Some(d) = full_dims(listing, i, full)
        {
            return d * z / ppp;
        }
        // Not loaded yet: the fitted size, also when zoomed.
        let Some(d) = dims(listing, i, full, thumbs) else {
            return if self.fit_width {
                vec2(view.x, view.x * 0.66)
            } else {
                vec2(view.x, view.y - GAP)
            };
        };
        let nat = d / ppp;
        let s = if self.fit_width {
            view.x / nat.x
        } else {
            (view.x / nat.x)
                .min((view.y - GAP) / nat.y)
                .min(self.fit_cap())
        };
        nat * s
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        listing: &Listing,
        selected: Option<usize>,
        full: &mut FullStore,
        thumbs: &mut ThumbStore,
    ) -> ViewerOut {
        let rect = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(rect, Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, Color32::from_gray(18));
        let mut out = ViewerOut {
            select: None,
            wanted: None,
        };
        let Some(sel) = selected.filter(|&s| s < listing.len()) else {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No images",
                FontId::proportional(18.0),
                Color32::GRAY,
            );
            return out;
        };
        if self.last_selected != Some(sel) {
            // Selection changed by someone else.
            self.on_external_select(sel);
        }
        let ppp = ui.ctx().pixels_per_point();
        let hovered = ui.rect_contains_pointer(rect);
        let order = match self.mode {
            Mode::Single => self.single(
                ui, &resp, rect, listing, sel, full, thumbs, ppp, hovered, &mut out,
            ),
            Mode::Stream => self.stream(
                ui, &resp, rect, listing, sel, full, thumbs, ppp, hovered, &mut out,
            ),
        };
        out.wanted = Some(self.full_request(ui, order, listing, full, rect.size() * ppp, ppp));
        // Single mode: a click (not a drag) advances to the next image, a
        // right click goes back.
        if self.mode == Mode::Single && out.select.is_none() && !self.ignore_clicks {
            if resp.clicked() {
                self.change_image(1, sel, listing.len(), &mut out);
            } else if resp.secondary_clicked() {
                self.change_image(-1, sel, listing.len(), &mut out);
            }
        }
        if let Some(s) = out.select {
            self.last_selected = Some(s);
        } else {
            self.last_selected = Some(sel);
        }
        out
    }

    /// Request the images in `order` (current first) for a view of `view`
    /// physical pixels.
    fn full_request(
        &mut self,
        ui: &Ui,
        order: Vec<usize>,
        listing: &Listing,
        full: &FullStore,
        view: Vec2,
        ppp: f32,
    ) -> FullRequest {
        let target = match (self.mode, self.zoom) {
            (_, Some(z)) => Target::Scale(z),
            _ if self.fit_width => Target::Fit(view.x, f32::INFINITY),
            (Mode::Single, None) => Target::Fit(view.x, view.y),
            (Mode::Stream, None) => Target::Fit(view.x, view.y - GAP * ppp),
        };
        let now = ui.input(|i| i.time);
        // Whether `delay` has passed; makes sure there is a frame when it has.
        let passed = |since: f64, delay: f64| {
            let left = since + delay - now;
            if left > 0.0 {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs_f64(left));
            }
            left <= 0.0
        };
        let since = match self.target {
            Some((t, since)) if t == target => since,
            _ => now,
        };
        self.target = Some((target, since));
        let steady = passed(since, STEADY_AFTER);

        let key = order.first().map(|&i| key_for(listing, i));
        let current = key.and_then(|k| match full.peek(k) {
            Some(FullEntry::Ready(f)) => Some((k, f.complete)),
            _ => None,
        });
        self.shown = current.map(|(k, _)| match self.shown {
            Some((shown, since)) if shown == k => (k, since),
            _ => (k, now),
        });
        let complete = match (current, self.shown) {
            (Some((_, false)), Some((_, since))) => passed(since, COMPLETE_AFTER),
            _ => false,
        };
        FullRequest {
            order,
            target,
            steady,
            complete,
        }
    }

    /// Returns the images to load, most important first.
    #[allow(clippy::too_many_arguments)]
    fn single(
        &mut self,
        ui: &mut Ui,
        resp: &egui::Response,
        view: Rect,
        listing: &Listing,
        sel: usize,
        full: &mut FullStore,
        thumbs: &mut ThumbStore,
        ppp: f32,
        hovered: bool,
        out: &mut ViewerOut,
    ) -> Vec<usize> {
        let n = listing.len();
        let wanted = [
            Some(sel),
            sel.checked_add(1).filter(|&i| i < n),
            sel.checked_sub(1),
            sel.checked_add(2).filter(|&i| i < n),
        ]
        .into_iter()
        .flatten()
        .collect();

        // Plain wheel: previous/next image (or scroll a tall fit-width image).
        // Ctrl+wheel / pinch: zoom.
        let wheel = ui.input(|i| {
            let mut w = 0.0;
            for e in &i.events {
                if let Event::MouseWheel {
                    delta,
                    modifiers,
                    unit,
                    ..
                } = e
                    && !modifiers.ctrl
                    && !modifiers.command
                {
                    w += match unit {
                        egui::MouseWheelUnit::Point => delta.y / 50.0,
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Page => delta.y * 3.0,
                    };
                }
            }
            w
        });
        let wheel = if hovered { wheel } else { 0.0 };
        let step = i64::from(std::mem::take(&mut self.pending_step));

        let key = key_for(listing, sel);
        let d = if self.preview {
            dims(listing, sel, full, thumbs)
        } else {
            full_dims(listing, sel, full)
        };
        let Some(d) = d else {
            // Nothing to scroll yet: wheel / Space go straight to the
            // neighbouring image.
            let steps = wheel_steps(&mut self.wheel_acc, wheel) + step;
            self.change_image(steps, sel, n, out);
            self.on_screen = None;
            if let Some(FullEntry::Failed(e)) = full.peek(key) {
                self.on_screen = Some(key);
                painter_msg(
                    ui,
                    view,
                    &format!("Cannot display {}\n{e}", listing.name(sel)),
                );
            } else if self.preview || !self.draw_held(ui, view, full, ppp) {
                painter_msg(ui, view, "Loading…");
            }
            return wanted;
        };
        // Scale: physical px per image px.
        let fit = if self.fit_width {
            view.width() * ppp / d.x
        } else {
            (view.width() * ppp / d.x)
                .min(view.height() * ppp / d.y)
                .min(self.fit_cap())
        };
        let mut z = self.zoom.unwrap_or(fit);
        if let Some(req) = self.zoom_request.take() {
            z = req.apply(z);
            self.zoom = Some(z);
        }
        let (zoom_delta, zoom_pos) = self.zoom_gesture(ui, view, hovered);
        if zoom_delta != 1.0 {
            let nz = clamp_zoom(z * zoom_delta);
            if let Some(p) = zoom_pos {
                // Keep the point under the cursor (or fingers) fixed.
                let c = view.center() + self.pan;
                self.pan += (p - c) * (1.0 - nz / z);
            }
            z = nz;
            self.zoom = Some(z);
        }
        if resp.dragged() {
            self.pan += resp.drag_delta();
        }
        let size = d * z / ppp;
        // Keep the image from being dragged entirely out of view.
        let max_pan = ((size - view.size()) / 2.0).max(Vec2::ZERO);
        // Fit-width with an image taller than the view: show its top (or
        // bottom, when arriving from the next image) and let wheel / Space
        // scroll through it before moving to the neighbouring image.
        let scrolls = self.fit_width && self.zoom.is_none() && max_pan.y > 0.5;
        if let Some(edge) = self.align.take()
            && scrolls
        {
            self.pan.y = match edge {
                Edge::Top => max_pan.y,
                Edge::Bottom => -max_pan.y,
            };
        }
        if scrolls {
            let mut overflow = 0.0;
            // Wheel: 60 points per notch (positive = up).
            if wheel != 0.0 {
                let want = self.pan.y + wheel * 60.0;
                let got = want.clamp(-max_pan.y, max_pan.y);
                self.pan.y = got;
                if (want - got).abs() > 0.01 && (self.pan.y.abs() - max_pan.y).abs() < 0.5 {
                    overflow = want - got;
                }
            }
            let mut steps = wheel_steps(&mut self.wheel_acc, overflow / 60.0);
            // Space / Shift+Space: page within the image, then move on.
            match step.cmp(&0) {
                std::cmp::Ordering::Greater if self.pan.y > -max_pan.y + 0.5 => {
                    self.pan.y = (self.pan.y - view.height() * 0.9).max(-max_pan.y);
                }
                std::cmp::Ordering::Less if self.pan.y < max_pan.y - 0.5 => {
                    self.pan.y = (self.pan.y + view.height() * 0.9).min(max_pan.y);
                }
                _ => steps += step.signum(),
            }
            self.change_image(steps, sel, n, out);
        } else {
            let steps = wheel_steps(&mut self.wheel_acc, wheel) + step;
            self.change_image(steps, sel, n, out);
        }
        self.pan = self.pan.clamp(-max_pan, max_pan);
        let dest = Rect::from_center_size(view.center() + self.pan, size);
        let dest = Rect::from_min_size(
            pos2(
                (dest.min.x * ppp).round() / ppp,
                (dest.min.y * ppp).round() / ppp,
            ),
            size,
        );
        draw_item(ui, dest, listing, sel, full, thumbs, ppp, self.preview);
        self.on_screen = Some(key);
        if let Some(FullEntry::Ready(_)) = full.peek(key) {
            self.held = Some(key);
        }
        wanted
    }

    /// Ctrl+wheel (egui's `zoom_delta`) and touchpad pinch, the latter only
    /// when the fingers are over the image area: factor and the point to keep
    /// in place.
    fn zoom_gesture(&mut self, ui: &Ui, view: Rect, hovered: bool) -> (f32, Option<Pos2>) {
        let (delta, hover) = ui.input(|i| (i.zoom_delta(), i.pointer.hover_pos()));
        let (pinch, pinch_pos) = match self.pinch.take() {
            Some((f, p)) if p.or(hover).is_none_or(|p| view.contains(p)) => (f, p),
            _ => (1.0, None),
        };
        (
            if hovered { delta } else { 1.0 } * pinch,
            pinch_pos.or(hover),
        )
    }

    /// Single mode, no preview: draw the previously shown image (fitted)
    /// while the selected one decodes. False if there is none any more.
    fn draw_held(&self, ui: &Ui, view: Rect, full: &mut FullStore, ppp: f32) -> bool {
        let Some(FullEntry::Ready(f)) = self.held.and_then(|k| full.get(k)) else {
            return false;
        };
        let d = vec2(f.orig[0] as f32, f.orig[1] as f32);
        let fit = if self.fit_width {
            view.width() * ppp / d.x
        } else {
            (view.width() * ppp / d.x)
                .min(view.height() * ppp / d.y)
                .min(self.fit_cap())
        };
        let size = d * self.zoom.unwrap_or(fit) / ppp;
        let mut dest = Rect::from_center_size(view.center(), size);
        if size.y > view.height() {
            dest = dest.translate(vec2(0.0, view.top() - dest.top()));
        }
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let tex = f.level_for(dest.width() * ppp);
        ui.painter_at(view)
            .image(tex.id(), dest, uv, Color32::WHITE);
        true
    }

    /// Single mode: move `steps` images forward (+) or back (-).
    fn change_image(&mut self, steps: i64, sel: usize, n: usize, out: &mut ViewerOut) {
        if steps == 0 {
            return;
        }
        let ni = (sel as i64 + steps).clamp(0, n as i64 - 1) as usize;
        if ni != sel {
            out.select = Some(ni);
            self.pan = Vec2::ZERO;
            // Going back lands at the end of a tall image, like scrolling up.
            self.align = Some(if steps < 0 { Edge::Bottom } else { Edge::Top });
            // Don't let on_external_select reset the alignment.
            self.last_selected = Some(ni);
        }
    }

    /// Horizontal offset of a stream image `w` wide: narrow ones stay centred.
    fn stream_pan(&self, w: f32, view_w: f32) -> f32 {
        let max = ((w - view_w) / 2.0).max(0.0);
        self.pan.x.clamp(-max, max)
    }

    /// Make image `to` the anchor; nothing moves on screen.
    fn move_anchor(&mut self, to: usize, size: &impl Fn(&Self, usize) -> Vec2) {
        while self.anchor < to {
            self.offset -= size(self, self.anchor).y + GAP;
            self.anchor += 1;
        }
        while self.anchor > to {
            self.anchor -= 1;
            self.offset += size(self, self.anchor).y + GAP;
        }
    }

    /// Image at `y` (points below the view's top), with the gap below it.
    fn image_at(&self, y: f32, n: usize, size: &impl Fn(&Self, usize) -> Vec2) -> usize {
        let mut i = self.anchor;
        let mut top = -self.offset;
        while top > y && i > 0 {
            i -= 1;
            top -= size(self, i).y + GAP;
        }
        while i + 1 < n {
            top += size(self, i).y + GAP;
            if top > y {
                break;
            }
            i += 1;
        }
        i
    }

    /// The anchor's height changed: keep the point of it at `y` in place (or
    /// its edge, if it doesn't reach there).
    fn rescale(&mut self, old: f32, new: f32, y: f32) {
        let at = (self.offset + y).clamp(0.0, old);
        self.offset += at * (new / old - 1.0);
    }

    /// No space above the first image; the last one can be scrolled to the top.
    fn stream_limits(&mut self, view_h: f32, n: usize, size: &impl Fn(&Self, usize) -> Vec2) {
        let mut i = self.anchor;
        let mut top = -self.offset;
        while top > 0.0 && i > 0 {
            i -= 1;
            top -= size(self, i).y + GAP;
        }
        self.offset += top.max(0.0);
        if self.anchor == n - 1 {
            let max = (size(self, n - 1).y - view_h).max(0.0);
            self.offset = self.offset.min(max);
        }
    }

    /// Zoom the stream (keys, Ctrl+wheel, pinch), keeping the point under the
    /// cursor or, with keys, a point of the current image in place.
    #[allow(clippy::too_many_arguments)]
    fn stream_zoom(
        &mut self,
        ui: &Ui,
        view: Rect,
        listing: &Listing,
        full: &FullStore,
        ppp: f32,
        hovered: bool,
        size: &impl Fn(&Self, usize) -> Vec2,
    ) {
        let (factor, pos) = self.zoom_gesture(ui, view, hovered);
        let req = self.zoom_request;
        if req.is_none() && factor == 1.0 {
            return;
        }
        let current = self.anchor;
        let mut p = vec2(view.width() / 2.0, view.height() * PROBE);
        if let Some(pos) = pos.filter(|_| factor != 1.0) {
            p = pos - view.min;
            self.move_anchor(self.image_at(p.y, listing.len(), size), size);
        }
        let old = size(self, self.anchor);
        let scale = self
            .zoom
            .or_else(|| full_dims(listing, self.anchor, full).map(|d| old.x * ppp / d.x));
        // Not loaded yet: a key press waits until it is.
        if let Some(z) = scale
            && old.min_elem() > 0.0
        {
            self.zoom_request = None;
            let z = req.map_or(z, |r| r.apply(z));
            self.zoom = Some(clamp_zoom(z * factor));
            let new = size(self, self.anchor);
            self.rescale(old.y, new.y, p.y);
            let pan = self.stream_pan(old.x, view.width());
            self.pan.x = pan + (p.x - view.width() / 2.0 - pan) * (1.0 - new.x / old.x);
        }
        // Zooming in at another image makes that the current one.
        if factor <= 1.0 {
            self.move_anchor(current, size);
        }
    }

    /// Returns the images to load, most important first.
    #[allow(clippy::too_many_arguments)]
    fn stream(
        &mut self,
        ui: &mut Ui,
        resp: &egui::Response,
        view: Rect,
        listing: &Listing,
        sel: usize,
        full: &mut FullStore,
        thumbs: &mut ThumbStore,
        ppp: f32,
        hovered: bool,
        out: &mut ViewerOut,
    ) -> Vec<usize> {
        let n = listing.len();
        let vs = view.size();
        let size = |this: &Self, i: usize| this.stream_item_size(listing, i, full, thumbs, vs, ppp);
        let loaded = |i: usize| full_dims(listing, i, full).is_some();

        let height = size(self, self.anchor).y;
        if let Some((a, old, was_loaded)) = self.anchor_h
            && a == self.anchor
            && old > 0.0
        {
            let bottom = old - self.offset;
            let scrolled_up = !was_loaded && loaded(a) && self.offset > 0.0 && bottom < vs.y;
            self.rescale(old, height, if scrolled_up { bottom } else { 0.0 });
        }
        if self.align.take().is_some() && height <= vs.y {
            self.offset = 0.0;
        }
        self.stream_zoom(ui, view, listing, full, ppp, hovered, &size);

        // Scrolling.
        let mut dy = self.pending_scroll;
        self.pending_scroll = 0.0;
        if hovered {
            let wheel = ui.input(|i| i.smooth_scroll_delta);
            dy -= wheel.y;
            self.pan.x += wheel.x;
        }
        if resp.dragged() {
            dy -= resp.drag_delta().y;
            self.pan.x += resp.drag_delta().x;
        }
        if dy != 0.0 {
            let before = self.anchor;
            self.offset += dy;
            self.move_anchor(self.image_at(0.0, n, &size), &size);
            self.stream_limits(vs.y, n, &size);
            // Never backwards, e.g. with several images above that line.
            let at = self.image_at(vs.y * PROBE, n, &size);
            let to = if dy > 0.0 {
                at.max(before)
            } else {
                at.min(before)
            };
            self.move_anchor(to, &size);
        }
        // Image-by-image stepping (Space / PageDown etc.).
        let step = std::mem::take(&mut self.pending_step);
        let height = size(self, self.anchor).y;
        if step > 0 {
            if height - self.offset > vs.y + 1.0 {
                // Show the rest of it first.
                self.offset = if self.offset < 0.0 {
                    0.0
                } else {
                    (self.offset + vs.y * 0.9).min(height - vs.y)
                };
            } else if self.anchor + 1 < n {
                self.anchor += 1;
                self.offset = 0.0;
            }
        } else if step < 0 {
            if self.offset > 1.0 {
                self.offset = (self.offset - vs.y * 0.9).max(0.0);
            } else if self.anchor > 0 {
                self.anchor -= 1;
                self.offset = 0.0; // show the top of the previous image
            }
        }
        self.stream_limits(vs.y, n, &size);
        self.anchor_h = Some((self.anchor, size(self, self.anchor).y, loaded(self.anchor)));

        // Layout: anchor downwards, then upwards.
        let center = |w: f32| view.center().x + self.stream_pan(w, vs.x);
        let mut items: Vec<(usize, Rect)> = Vec::new();
        let mut y = view.top() - self.offset;
        let mut i = self.anchor;
        while i < n && y < view.bottom() {
            let s = size(self, i);
            items.push((i, Rect::from_min_size(pos2(center(s.x) - s.x / 2.0, y), s)));
            y += s.y + GAP;
            i += 1;
        }
        let last = i;
        let mut y = view.top() - self.offset;
        let mut i = self.anchor;
        while i > 0 && y > view.top() {
            i -= 1;
            let s = size(self, i);
            y -= s.y + GAP;
            items.push((i, Rect::from_min_size(pos2(center(s.x) - s.x / 2.0, y), s)));
        }
        let widest = items.iter().map(|(_, r)| r.width()).fold(0.0, f32::max);
        self.pan.x = self.stream_pan(widest, vs.x);
        for &(i, r) in &items {
            let r = Rect::from_min_size(
                pos2((r.min.x * ppp).round() / ppp, (r.min.y * ppp).round() / ppp),
                r.size(),
            );
            draw_item(ui, r, listing, i, full, thumbs, ppp, self.preview);
        }

        let cur = self.anchor;
        if cur != sel {
            out.select = Some(cur);
        }
        let mut wanted: Vec<usize> = items.iter().map(|&(i, _)| i).collect();
        wanted.sort_by_key(|&i| (i as i64 - cur as i64).unsigned_abs());
        wanted.extend((last..n).take(2));
        // ...and the one above the view, for scrolling back.
        if let Some(first) = items.iter().map(|&(i, _)| i).min().filter(|&i| i > 0) {
            wanted.push(first - 1);
        }
        wanted
    }
}

/// Accumulate wheel notches (positive = up); returns whole image steps
/// (positive = forward, i.e. wheel down).
fn wheel_steps(acc: &mut f32, wheel: f32) -> i64 {
    if wheel == 0.0 {
        return 0;
    }
    *acc += wheel;
    if acc.abs() >= 1.0 {
        let step = -acc.signum() as i64;
        *acc = 0.0;
        step
    } else {
        0
    }
}

fn painter_msg(ui: &Ui, view: Rect, msg: &str) {
    ui.painter_at(view).text(
        view.center(),
        Align2::CENTER_CENTER,
        msg,
        FontId::proportional(16.0),
        Color32::GRAY,
    );
}

/// Draw image `i` into `dest`, using the best available source: the full image
/// pyramid, else the thumbnail (upscaled, as a preview, if `preview`), else
/// a placeholder.
#[allow(clippy::too_many_arguments)]
fn draw_item(
    ui: &Ui,
    dest: Rect,
    listing: &Listing,
    i: usize,
    full: &mut FullStore,
    thumbs: &mut ThumbStore,
    ppp: f32,
    preview: bool,
) {
    let painter = ui.painter();
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    let key = key_for(listing, i);
    match full.get(key) {
        Some(FullEntry::Ready(f)) => {
            let t = ui.input(|i| i.time);
            let tex = match f.frame_at(t) {
                Some((frame, next)) => {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_secs_f64(next));
                    frame
                }
                None => f.level_for(dest.width() * ppp),
            };
            painter.image(tex.id(), dest, uv, Color32::WHITE);
        }
        Some(FullEntry::Failed(e)) => {
            painter.rect_stroke(
                dest,
                0.0,
                (1.0, Color32::DARK_RED),
                egui::StrokeKind::Inside,
            );
            painter.text(
                dest.center(),
                Align2::CENTER_CENTER,
                format!("{}\n{e}", listing.name(i)),
                FontId::proportional(14.0),
                Color32::LIGHT_RED,
            );
        }
        None => {
            if let Some(t) = thumbs.get(key).filter(|_| preview) {
                painter.image(t.tex.id(), dest, uv, Color32::WHITE);
            } else {
                painter.rect_filled(dest, 0.0, Color32::from_gray(30));
                painter.text(
                    dest.center(),
                    Align2::CENTER_CENTER,
                    "…",
                    FontId::proportional(20.0),
                    Color32::GRAY,
                );
            }
        }
    }
}
