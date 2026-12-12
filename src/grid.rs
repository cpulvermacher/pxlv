//! Virtualized thumbnail grid.
//!
//! Scroll position is kept as a fractional *row index* (f64) rather than a
//! pixel offset, so a million-entry grid doesn't lose precision the way an
//! f32 pixel-based scroll area would (f32 can't represent 30M+ px exactly).
//! Only visible cells are laid out and painted.

use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2, pos2, vec2};

use crate::marks::Marks;
use crate::scan::Listing;
use crate::store::{ThumbStore, key_for};

#[derive(Default)]
pub struct GridState {
    pub top_row: f64,
    /// Scroll so that this index becomes visible (set on keyboard nav etc.).
    pub ensure_visible: Option<usize>,
    scrollbar_grab: Option<f32>,
    pub cols: usize,
}

pub struct GridOut {
    pub clicked: Option<usize>,
    pub double_clicked: Option<usize>,
    pub secondary_clicked: Option<usize>,
    /// A drag started on this item.
    pub drag_from: Option<usize>,
    pub response: egui::Response,
    /// Visible index range.
    pub visible: (usize, usize),
    /// Thumbnail request order: visible first, then prefetch.
    pub order: Vec<usize>,
}

const PAD: f32 = 4.0;
const SCROLLBAR_W: f32 = 12.0;

pub fn grid_ui(
    ui: &mut Ui,
    st: &mut GridState,
    listing: &Listing,
    selected: Option<usize>,
    marks: &Marks,
    thumb_pt: f32,
    thumbs: &mut ThumbStore,
) -> GridOut {
    // Keep clear of the side panel's resize handle on the right edge.
    let avail = ui.available_rect_before_wrap();
    let full = Rect::from_min_max(avail.min, pos2(avail.right() - 6.0, avail.bottom()));
    let resp = ui.allocate_rect(full, Sense::click_and_drag());
    let area = Rect::from_min_max(full.min, pos2(full.right() - SCROLLBAR_W, full.bottom()));
    let label_h = ui.text_style_height(&egui::TextStyle::Small) + 2.0;
    let cell = vec2(thumb_pt + 2.0 * PAD, thumb_pt + 2.0 * PAD + label_h);
    let cols = ((area.width() / cell.x).floor() as usize).max(1);
    st.cols = cols;
    // Spread spare horizontal space evenly.
    let cell_w = area.width() / cols as f32;
    let n = listing.len();
    let rows = n.div_ceil(cols);
    let vis_rows = (area.height() / cell.y) as f64;
    let max_top = (rows as f64 - vis_rows).max(0.0);

    // --- input: wheel scrolling
    if resp.hovered() || ui.rect_contains_pointer(full) {
        // One mouse-wheel notch scrolls one row.
        let d = wheel_delta(ui, cell.y);
        if d != 0.0 {
            st.top_row -= d as f64 / cell.y as f64;
        }
    }
    if let Some(i) = st.ensure_visible.take() {
        let r = (i / cols) as f64;
        if r < st.top_row {
            st.top_row = r;
        } else if r + 1.0 > st.top_row + vis_rows {
            st.top_row = r + 1.0 - vis_rows;
        }
    }

    // --- scrollbar
    let track = Rect::from_min_max(pos2(area.right(), full.top()), full.max);
    let sb = ui.interact(
        track,
        ui.scope_id().with("grid_sb"),
        Sense::click_and_drag(),
    );
    let thumb_len = if rows > 0 {
        (track.height() * (vis_rows / rows as f64).min(1.0) as f32)
            .max(24.0)
            .min(track.height())
    } else {
        track.height()
    };
    let travel = (track.height() - thumb_len).max(1.0);
    if max_top > 0.0 {
        if let Some(p) = sb.interact_pointer_pos() {
            if sb.drag_started() || (sb.clicked() && st.scrollbar_grab.is_none()) {
                let cur_y = track.top() + travel * (st.top_row / max_top) as f32;
                st.scrollbar_grab = Some(if p.y >= cur_y && p.y <= cur_y + thumb_len {
                    p.y - cur_y
                } else {
                    thumb_len / 2.0 // jump: center thumb on pointer
                });
            }
            if let Some(g) = st.scrollbar_grab {
                let t = ((p.y - g - track.top()) / travel).clamp(0.0, 1.0);
                st.top_row = t as f64 * max_top;
            }
        }
        if !sb.dragged() && !sb.is_pointer_button_down_on() {
            st.scrollbar_grab = None;
        }
    }
    st.top_row = st.top_row.clamp(0.0, max_top);

    // --- painting
    let painter = ui.painter_at(area);
    let vis = ui.visuals().clone();
    let first_row = st.top_row.floor() as usize;
    let frac = (st.top_row - first_row as f64) as f32;
    let shown_rows = vis_rows.ceil() as usize + 1;
    let first = (first_row * cols).min(n);
    let last = ((first_row + shown_rows) * cols).min(n);
    let ppp = ui.ctx().pixels_per_point();
    let font = FontId::proportional(ui.text_style_height(&egui::TextStyle::Small) - 1.0);

    let flavor_px = thumbs.flavor.size();
    for i in first..last {
        let r = i / cols - first_row;
        let c = i % cols;
        let cell_rect = Rect::from_min_size(
            pos2(
                area.left() + c as f32 * cell_w,
                area.top() + (r as f32 - frac) * cell.y,
            ),
            vec2(cell_w, cell.y),
        );
        let is_cursor = Some(i) == selected;
        if marks.contains(i) || (is_cursor && marks.is_empty()) {
            painter.rect_filled(cell_rect.shrink(1.0), 4.0, vis.selection.bg_fill);
        }
        if is_cursor && !marks.is_empty() {
            painter.rect_stroke(
                cell_rect.shrink(1.0),
                4.0,
                Stroke::new(2.0_f32, vis.selection.stroke.color),
                egui::StrokeKind::Inside,
            );
        }
        let img_box = Rect::from_center_size(
            pos2(cell_rect.center().x, cell_rect.top() + PAD + thumb_pt / 2.0),
            Vec2::splat(thumb_pt),
        );
        let key = key_for(listing, i);
        if let Some(t) = thumbs.get(key) {
            let s = vec2(t.size[0] as f32, t.size[1] as f32) / ppp;
            let fit = (thumb_pt / s.x).min(thumb_pt / s.y);
            // Thumbnails of tiny originals are shown at 1:1, others fill the box.
            let full_size = t.size[0].max(t.size[1]) as u32 >= flavor_px;
            let scale = if full_size { fit } else { fit.min(1.0) };
            let r = Rect::from_center_size(img_box.center(), s * scale);
            let r = Rect::from_min_size(snap(r.min, ppp), r.size());
            painter.image(
                t.tex.id(),
                r,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else if thumbs.is_failed(key) {
            painter.rect_stroke(
                img_box.shrink(thumb_pt * 0.2),
                4.0,
                Stroke::new(1.0_f32, vis.weak_text_color()),
                egui::StrokeKind::Inside,
            );
            painter.text(
                img_box.center(),
                Align2::CENTER_CENTER,
                "?",
                FontId::proportional(thumb_pt * 0.25),
                vis.weak_text_color(),
            );
        } else {
            painter.rect_filled(img_box.shrink(thumb_pt * 0.1), 4.0, vis.faint_bg_color);
        }
        // Filename (clipped to the cell).
        let name = listing.name(i);
        let galley = painter.layout_no_wrap(name.into_owned(), font.clone(), vis.text_color());
        let text_pos = pos2(
            (cell_rect.center().x - galley.size().x / 2.0).max(cell_rect.left() + 2.0),
            cell_rect.bottom() - PAD - label_h + 1.0,
        );
        painter
            .with_clip_rect(cell_rect.shrink(2.0).intersect(area))
            .galley(text_pos, galley, vis.text_color());
    }

    // Scrollbar visuals.
    if max_top > 0.0 {
        let y = track.top() + travel * (st.top_row / max_top) as f32;
        let sb_rect = Rect::from_min_size(
            pos2(track.left() + 2.0, y),
            vec2(SCROLLBAR_W - 4.0, thumb_len),
        );
        let col = if sb.hovered() || sb.dragged() {
            vis.widgets.active.bg_fill
        } else {
            vis.widgets.inactive.bg_fill
        };
        ui.painter().rect_filled(sb_rect, 3.0, col);
    }

    // --- clicks
    let hit = |p: Pos2| -> Option<usize> {
        if !area.contains(p) {
            return None;
        }
        let row = (st.top_row + ((p.y - area.top()) / cell.y) as f64).floor() as usize;
        let col = ((p.x - area.left()) / cell_w) as usize;
        let i = row * cols + col.min(cols - 1);
        (i < n).then_some(i)
    };
    let mut out = GridOut {
        clicked: None,
        double_clicked: None,
        secondary_clicked: None,
        drag_from: None,
        response: resp.clone(),
        visible: (first, last),
        order: Vec::new(),
    };
    if resp.secondary_clicked() {
        out.secondary_clicked = resp.interact_pointer_pos().and_then(hit);
    }
    if resp.drag_started() {
        out.drag_from = ui.input(|i| i.pointer.press_origin()).and_then(hit);
    }
    if resp.clicked() {
        out.clicked = resp.interact_pointer_pos().and_then(hit);
    }
    if resp.double_clicked() {
        out.double_clicked = resp.interact_pointer_pos().and_then(hit);
    }

    // Request order: visible, then one screen below, then half a screen above.
    let page = shown_rows * cols;
    out.order.extend(first..last);
    out.order.extend(last..(last + page).min(n));
    out.order
        .extend((first.saturating_sub(page / 2)..first).rev());
    out
}

fn snap(p: Pos2, ppp: f32) -> Pos2 {
    pos2((p.x * ppp).round() / ppp, (p.y * ppp).round() / ppp)
}

/// Vertical scroll delta (points, positive = up) for this frame, smoothed by
/// egui, sped up so that one mouse-wheel notch scrolls `notch_pt` points
/// instead of egui's default. Touchpad scrolling gets the same speed-up.
pub fn wheel_delta(ui: &Ui, notch_pt: f32) -> f32 {
    let line = ui
        .ctx()
        .options(|o| o.input_options.line_scroll_speed)
        .max(1.0);
    ui.input(|i| i.smooth_scroll_delta.y) * notch_pt / line
}
