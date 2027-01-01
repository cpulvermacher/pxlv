//! UI tests: the whole app driven through egui_kittest (key presses, clicks)
//! without a window or GPU. Scans, decoding and file operations run on their
//! real background threads; `wait` steps frames until they are done.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use super::*;

/// A fresh directory with five small JPEGs (a..e), a PNG-less subfolder with
/// one more image, and a separate thumbnail cache.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("pxlv-ui-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("img/sub")).unwrap();
        for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            write_jpeg(
                &root.join(format!("img/{name}.jpg")),
                40 + 10 * i as u32,
                30,
            );
        }
        write_jpeg(&root.join("img/sub/f.jpg"), 20, 20);
        Fixture { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.join("img")
    }

    fn harness(&self, start: PathBuf, settings: Settings) -> Harness<'static, App> {
        self.harness_sized(start, settings, egui::vec2(1200.0, 800.0))
    }

    fn harness_sized(
        &self,
        start: PathBuf,
        settings: Settings,
        size: egui::Vec2,
    ) -> Harness<'static, App> {
        let ctx = egui::Context::default();
        let cache = ThumbCache::with_base(self.root.join("thumbs"));
        let app = App::build(ctx, settings, 8192, cache, start);
        let mut h = Harness::builder()
            .with_size(size)
            // The app relies on system fonts for a few symbols (▾).
            .allow_missing_glyphs()
            .build_ui_state(|ui, app: &mut App| app.frame_ui(ui), app);
        wait(&mut h, "initial scan", |a| a.scan.is_none());
        h
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write_jpeg(path: &Path, w: u32, h: u32) {
    let img =
        image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 4) as u8, (y * 4) as u8, 128]));
    img.save(path).unwrap();
}

/// Step frames until `cond` holds (background work finishes asynchronously).
fn wait(h: &mut Harness<'_, App>, what: &str, cond: impl Fn(&App) -> bool) {
    let t = Instant::now();
    loop {
        h.step();
        if cond(h.state()) {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn press(h: &mut Harness<'_, App>, key: Key) {
    h.key_press(key);
    h.step();
}

fn press_mod(h: &mut Harness<'_, App>, m: Modifiers, key: Key) {
    h.key_press_modifiers(m, key);
    h.step();
}

/// A menu letter, then the key of an entry.
fn menu(h: &mut Harness<'_, App>, letter: Key, key: Key) {
    press(h, letter);
    press(h, key);
}

fn type_text(h: &mut Harness<'_, App>, text: &str) {
    h.event(egui::Event::Text(text.to_owned()));
}

fn names(a: &App) -> Vec<String> {
    (0..a.listing.len())
        .map(|i| a.listing.name(i).to_string())
        .collect()
}

fn selected_name(a: &App) -> String {
    a.listing.name(a.selected).to_string()
}

#[test]
fn opens_directory_and_moves_cursor() {
    let f = Fixture::new("nav");
    let mut h = f.harness(f.dir(), Settings::default());
    assert_eq!(
        names(h.state()),
        ["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg"]
    );
    assert_eq!(h.state().selected, 0);
    press(&mut h, Key::ArrowRight);
    assert_eq!(h.state().selected, 1);
    press(&mut h, Key::Space);
    assert_eq!(h.state().selected, 2);
    press(&mut h, Key::F1);
    assert_eq!(h.state().selected, 1);
    press(&mut h, Key::F2);
    assert_eq!(h.state().selected, 2);
    press(&mut h, Key::F1);
    assert_eq!(h.state().selected, 1);
    press(&mut h, Key::End);
    assert_eq!(h.state().selected, 4);
    press(&mut h, Key::ArrowRight); // stays at the end
    assert_eq!(h.state().selected, 4);
    press(&mut h, Key::Home);
    assert_eq!(h.state().selected, 0);
}

#[test]
fn opening_a_file_selects_it() {
    let f = Fixture::new("file");
    let h = f.harness(f.dir().join("d.jpg"), Settings::default());
    assert_eq!(selected_name(h.state()), "d.jpg");
}

#[test]
fn opening_a_relative_path_selects_the_file() {
    let f = Fixture::new("file-rel");
    let cwd = std::env::current_dir().unwrap();
    let up: PathBuf = cwd.iter().skip(1).map(|_| "..").collect();
    let file = f.dir().join("d.jpg");
    let h = f.harness(
        up.join(file.strip_prefix("/").unwrap()),
        Settings::default(),
    );
    assert_eq!(selected_name(h.state()), "d.jpg");
}

#[test]
fn neighbours_are_preloaded() {
    let f = Fixture::new("prefetch");
    let mut h = f.harness(f.dir().join("c.jpg"), Settings::default());
    // Current, next, previous and the one after next.
    let ready = |a: &App, name: &str| {
        let i = (0..a.listing.len())
            .find(|&i| a.listing.name(i) == name)
            .unwrap();
        matches!(
            a.full.peek(key_for(&a.listing, i)),
            Some(FullEntry::Ready(_))
        )
    };
    wait(&mut h, "preloaded images", |a| {
        ["b.jpg", "c.jpg", "d.jpg", "e.jpg"]
            .iter()
            .all(|n| ready(a, n))
    });
    assert!(!ready(h.state(), "a.jpg"));
    // Thumbnails were generated and stored in the (test) cache.
    wait(&mut h, "thumbnails", |a| {
        (0..a.listing.len()).all(|i| a.thumbs.peek(key_for(&a.listing, i)).is_some())
    });
}

/// Images decode faster than one is uploaded per frame.
#[test]
fn decoded_images_do_not_pile_up() {
    let f = Fixture::new("pileup");
    for i in 0..40 {
        write_jpeg(&f.dir().join(format!("g{i:02}.jpg")), 60, 40);
    }
    let mut h = f.harness(f.dir(), Settings::default());
    wait(&mut h, "neighbours", |a| loaded(a, "c.jpg").is_some());
    let decoded = |h: &Harness<'_, App>| {
        let t = Instant::now();
        while h.state().full.pending() > 0 && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    for _ in 0..30 {
        for _ in 0..3 {
            h.key_press(Key::ArrowRight);
        }
        h.step();
        decoded(&h);
        let waiting = h.state().full.waiting();
        assert!(waiting <= 8, "{waiting} images waiting");
    }
    for _ in 0..4 {
        h.step();
        decoded(&h);
    }
    let name = selected_name(h.state());
    assert!(loaded(h.state(), &name).is_some(), "{name} is not shown");
}

/// Sizes of the loaded image and thumbnail of `name`.
fn shown_sizes(a: &App, name: &str) -> Option<([u32; 2], [usize; 2])> {
    let full = loaded(a, name)?.orig;
    let i = (0..a.listing.len()).find(|&i| a.listing.name(i) == name)?;
    Some((full, a.thumbs.peek(key_for(&a.listing, i))?.size))
}

#[test]
fn swapped_names_show_the_right_images() {
    let f = Fixture::new("swapped");
    let d = f.dir();
    let mut h = f.harness(d.clone(), Settings::default());
    let (a, b) = (([40, 30], [40, 30]), ([50, 30], [50, 30]));
    let show = |h: &mut Harness<'_, App>, what: &str, first, second| {
        wait(h, what, |s| {
            s.op.is_none()
                && s.scan.is_none()
                && shown_sizes(s, "a.jpg") == Some(first)
                && shown_sizes(s, "b.jpg") == Some(second)
        });
    };
    show(&mut h, "images", a, b);
    let id = h.state().listing.id;
    let items = vec![(0, d.join("a.jpg")), (1, d.join("b.jpg"))];
    let targets = Arc::new(vec![d.join("b.jpg"), d.join("a.jpg")]);
    h.state_mut().start_op(OpKind::Rename(targets), items, id);
    show(&mut h, "swapped images", b, a);
    press_mod(&mut h, Modifiers::COMMAND, Key::Z);
    show(&mut h, "images after undo", a, b);
}

#[test]
fn rescan_loads_changed_and_completed_files() {
    let f = Fixture::new("changed-f5");
    let d = f.dir();
    let complete = std::fs::read(d.join("b.jpg")).unwrap();
    std::fs::write(d.join("b.jpg"), &complete[..100]).unwrap();
    let mut h = f.harness(d.clone(), Settings::default());
    wait(&mut h, "images", |a| {
        let b = key_for(&a.listing, 1);
        shown_sizes(a, "a.jpg") == Some(([40, 30], [40, 30]))
            && matches!(a.full.peek(b), Some(FullEntry::Failed(_)))
            && a.thumbs.is_failed(b)
    });
    write_jpeg(&d.join("a.jpg"), 77, 33);
    std::fs::write(d.join("b.jpg"), &complete).unwrap();
    press(&mut h, Key::F5);
    // No "Loading…" in between.
    assert!(loaded(h.state(), "a.jpg").is_some());
    wait(&mut h, "new images", |a| {
        shown_sizes(a, "a.jpg") == Some(([77, 33], [77, 33]))
            && shown_sizes(a, "b.jpg") == Some(([50, 30], [50, 30]))
    });
}

#[test]
fn jumping_cancels_images_no_longer_needed() {
    let f = Fixture::new("cancel");
    for i in 0..10 {
        write_jpeg(&f.dir().join(format!("g{i}.jpg")), 60, 40);
    }
    let mut h = f.harness(f.dir(), Settings::default());
    wait(&mut h, "neighbours", |a| loaded(a, "c.jpg").is_some());
    let flag = |a: &App, i| a.full.cancel_flag(key_for(&a.listing, i));
    let first = flag(h.state(), 0).unwrap();
    h.state_mut().select(10);
    h.step();
    assert!(first.load(std::sync::atomic::Ordering::Relaxed));
    assert!(flag(h.state(), 0).is_none());
    // Needed again.
    h.state_mut().select(0);
    wait(&mut h, "first image", |a| loaded(a, "a.jpg").is_some());
}

#[test]
fn thumbnail_memory_is_limited() {
    let f = Fixture::new("thumb-memory");
    for i in 0..200 {
        write_jpeg(&f.dir().join(format!("g{i:03}.jpg")), 40, 30);
    }
    let mut h = f.harness(f.dir(), Settings::default());
    h.state_mut().thumbs.budget = 30 * 40 * 30 * 4;
    let near = |a: &App, i: usize| {
        let mut keys = (i.saturating_sub(2)..(i + 3).min(a.listing.len()))
            .map(|i| a.thumbs.peek(key_for(&a.listing, i)));
        keys.all(|t| t.is_some())
    };
    let mut most = 0;
    for i in [0, 50, 100, 150, 204, 0] {
        h.state_mut().select(i);
        wait(&mut h, "thumbnails", |a| {
            a.thumbs.pending() == 0 && near(a, i)
        });
        most = most.max(h.state().thumbs.loaded());
    }
    assert!(most < 100, "{most} thumbnails loaded");
}

#[test]
fn saved_thumbnail_size_is_limited() {
    let f = Fixture::new("thumb-size");
    let settings = Settings {
        thumb_pt: 384.0,
        ..Settings::default()
    };
    let h = f.harness(f.dir(), settings);
    assert_eq!(h.state().thumb_pt, 256.0);
}

/// The decoded image `name`, if it is loaded.
fn loaded<'a>(a: &'a App, name: &str) -> Option<&'a crate::store::Full> {
    let i = (0..a.listing.len()).find(|&i| a.listing.name(i) == name)?;
    match a.full.peek(key_for(&a.listing, i)) {
        Some(FullEntry::Ready(f)) => Some(f),
        _ => None,
    }
}

/// Width of the largest level loaded for image `name`.
fn loaded_width(a: &App, name: &str) -> usize {
    loaded(a, name).map_or(0, |f| f.levels[0].1[0])
}

fn time(h: &Harness<'_, App>) -> f64 {
    h.ctx.input(|i| i.time)
}

#[test]
fn large_images_load_at_the_size_shown() {
    let f = Fixture::new("sized");
    for n in ["a", "b", "c"] {
        write_jpeg(&f.dir().join(format!("{n}.jpg")), 2000, 1500);
    }
    let mut h = f.harness(f.dir(), Settings::default());
    wait(&mut h, "image", |a| loaded(a, "a.jpg").is_some());
    let shown = loaded(h.state(), "a.jpg").unwrap();
    let width = shown.levels[0].1[0];
    assert!(width < 1200 && !shown.complete, "{width}");
    assert_eq!(shown.orig, [2000, 1500]);

    // Everything is loaded after a moment; the level on screen stays.
    let t = time(&h);
    wait(&mut h, "all levels", |a| {
        loaded(a, "a.jpg").is_some_and(|f| f.complete)
    });
    assert!(time(&h) - t >= 0.4);
    let widths: Vec<usize> = loaded(h.state(), "a.jpg")
        .unwrap()
        .levels
        .iter()
        .map(|(_, s)| s[0])
        .collect();
    assert!(widths.is_sorted_by(|a, b| a > b), "{widths:?}");
    assert!(widths[0] == 2000 && widths.contains(&width), "{widths:?}");
    // The neighbours are only loaded at the size needed.
    wait(&mut h, "neighbours", |a| loaded(a, "c.jpg").is_some());
    assert_eq!(loaded_width(h.state(), "b.jpg"), width);
    assert!(!loaded(h.state(), "b.jpg").unwrap().complete);

    // Zooming to 100 % needs the full resolution of the neighbours too.
    h.state_mut().viewer.zoom_request = Some(ZoomReq::Actual);
    wait(&mut h, "neighbours at 100 %", |a| {
        loaded_width(a, "b.jpg") == 2000 && loaded_width(a, "c.jpg") == 2000
    });
}

#[test]
fn zooming_in_loads_full_resolution_at_once() {
    let f = Fixture::new("zoomin");
    for n in ["b", "c", "d", "e"] {
        std::fs::remove_file(f.dir().join(format!("{n}.jpg"))).unwrap();
    }
    write_jpeg(&f.dir().join("a.jpg"), 2000, 1500);
    let mut h = f.harness(f.dir(), Settings::default());
    wait(&mut h, "image", |a| loaded(a, "a.jpg").is_some());
    h.state_mut().viewer.zoom_request = Some(ZoomReq::Actual);
    h.step();
    assert!(!loaded(h.state(), "a.jpg").unwrap().complete);
    // No frames until the decoder is done, so the 0.5 s don't pass.
    let t = Instant::now();
    while h.state().full.pending() > 0 && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    h.step();
    assert!(loaded(h.state(), "a.jpg").unwrap().complete);
}

#[test]
fn empty_folder_drops_queued_images() {
    let f = Fixture::new("empty");
    let empty = f.root.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let mut h = f.harness(f.dir(), Settings::default());
    wait(&mut h, "requests", |a| a.full.wanted() > 0);
    h.state_mut().navigate(empty, None);
    wait(&mut h, "empty listing", |a| {
        a.scan.is_none() && a.listing.is_empty()
    });
    h.step();
    assert_eq!(h.state().full.wanted(), 0);
}

#[test]
fn selection_keys() {
    let f = Fixture::new("marks");
    let mut h = f.harness(f.dir(), Settings::default());
    press_mod(&mut h, Modifiers::COMMAND, Key::A);
    assert_eq!(h.state().marks.len(), 5);
    press(&mut h, Key::Escape);
    assert!(h.state().marks.is_empty());
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    let m: Vec<usize> = h.state().marks.iter().collect();
    assert_eq!(m, [0, 1, 2]);
    assert_eq!(h.state().selected, 2);
    // Plain movement clears the selection.
    press(&mut h, Key::ArrowLeft);
    assert!(h.state().marks.is_empty());
    // Ctrl+arrow moves without selecting, Ctrl+Space toggles.
    press_mod(&mut h, Modifiers::COMMAND, Key::ArrowRight);
    press_mod(&mut h, Modifiers::CTRL | Modifiers::COMMAND, Key::Space);
    let m: Vec<usize> = h.state().marks.iter().collect();
    assert_eq!(m, [2]);
}

#[test]
fn view_and_listing_toggles() {
    let f = Fixture::new("toggles");
    let mut h = f.harness(f.dir(), Settings::default());
    menu(&mut h, Key::V, Key::S);
    assert!(h.state().viewer.mode == Mode::Stream);
    menu(&mut h, Key::V, Key::S);
    assert!(h.state().viewer.mode == Mode::Single);
    press(&mut h, Key::W);
    assert!(h.state().viewer.fit_width);
    menu(&mut h, Key::S, Key::D);
    assert!(h.state().sort.key == SortKey::Date);
    wait(&mut h, "date sort scan", |a| a.scan.is_none());
    menu(&mut h, Key::S, Key::N);
    assert!(h.state().sort.key == SortKey::Name);
    // Recursive: the subfolder's image joins the listing.
    menu(&mut h, Key::V, Key::R);
    wait(&mut h, "recursive scan", |a| a.scan.is_none());
    assert_eq!(h.state().listing.len(), 6);
    assert!(names(h.state()).contains(&"f.jpg".to_string()));
    // Settings carry these over to the next run.
    let s = h.state().settings();
    assert!(s.recursive && s.fit_width && !s.sort_by_date);
}

#[test]
fn help_dialog_blocks_app_keys() {
    let f = Fixture::new("help");
    let mut h = f.harness(f.dir(), Settings::default());
    press(&mut h, Key::Questionmark);
    assert!(matches!(h.state().dialog, Dialog::Help));
    h.get_by_label("Close"); // the dialog is shown
    press(&mut h, Key::ArrowRight); // ignored while the dialog is open
    assert_eq!(h.state().selected, 0);
    press(&mut h, Key::Escape);
    assert!(matches!(h.state().dialog, Dialog::None));
    press(&mut h, Key::ArrowRight);
    assert_eq!(h.state().selected, 1);
}

#[test]
fn rename_one_file() {
    let f = Fixture::new("rename");
    let mut h = f.harness(f.dir().join("b.jpg"), Settings::default());
    menu(&mut h, Key::E, Key::R);
    assert!(matches!(h.state().dialog, Dialog::Rename { .. }));
    h.step(); // the name field takes focus with the stem selected
    type_text(&mut h, "renamed"); // replaces the selected stem
    h.step();
    press(&mut h, Key::Enter);
    wait(&mut h, "rename and rescan", |a| {
        a.op.is_none()
            && a.scan.is_none()
            && a.listing.len() == 5
            && selected_name(a) == "renamed.jpg"
    });
    assert!(f.dir().join("renamed.jpg").is_file());
    assert!(!f.dir().join("b.jpg").exists());
}

#[test]
fn rename_with_template() {
    let f = Fixture::new("rename-tpl");
    let mut h = f.harness(f.dir(), Settings::default());
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    menu(&mut h, Key::E, Key::R);
    h.step();
    // Template preselected up to {ext}: replace it.
    type_text(&mut h, "x_{name}");
    h.step();
    press(&mut h, Key::Enter);
    wait(&mut h, "rename", |a| {
        a.op.is_none() && a.scan.is_none() && names(a).contains(&"x_a.jpg".into())
    });
    assert_eq!(
        names(h.state()),
        ["c.jpg", "d.jpg", "e.jpg", "x_a.jpg", "x_b.jpg"]
    );
    // The renamed files stay selected.
    let marked: Vec<String> = h
        .state()
        .marks
        .iter()
        .map(|i| h.state().listing.name(i).to_string())
        .collect();
    assert_eq!(marked, ["x_a.jpg", "x_b.jpg"]);
}

#[test]
fn delete_permanently_after_confirming() {
    let f = Fixture::new("delete");
    let mut h = f.harness(f.dir().join("c.jpg"), Settings::default());
    press_mod(&mut h, Modifiers::SHIFT, Key::Delete);
    assert!(matches!(h.state().dialog, Dialog::ConfirmDelete { .. }));
    // Cancel keeps the file.
    h.get_by_label("Cancel").click();
    h.step();
    assert!(matches!(h.state().dialog, Dialog::None));
    assert!(f.dir().join("c.jpg").exists());

    press_mod(&mut h, Modifiers::SHIFT, Key::Delete);
    h.get_by_label("Delete").click();
    wait(&mut h, "delete", |a| a.op.is_none() && a.listing.len() == 4);
    assert!(!f.dir().join("c.jpg").exists());
    assert_eq!(names(h.state()), ["a.jpg", "b.jpg", "d.jpg", "e.jpg"]);
    // The cursor stays at the same position, now on the next file.
    assert_eq!(selected_name(h.state()), "d.jpg");
}

#[test]
fn move_into_new_folder() {
    let f = Fixture::new("move");
    let mut h = f.harness(f.dir().join("a.jpg"), Settings::default());
    let target = f.root.join("moved");
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    press(&mut h, Key::M); // plain M does nothing
    assert!(matches!(h.state().dialog, Dialog::None));
    menu(&mut h, Key::E, Key::M);
    assert!(matches!(h.state().dialog, Dialog::Move { .. }));
    h.step(); // the folder field takes focus
    press_mod(&mut h, Modifiers::COMMAND, Key::A);
    type_text(&mut h, &target.display().to_string());
    h.step();
    h.step(); // the button label follows the text one frame later
    h.get_by_label("Create folder and move");
    press(&mut h, Key::Enter);
    wait(&mut h, "move", |a| a.op.is_none() && a.listing.len() == 3);
    assert!(target.join("a.jpg").is_file() && target.join("b.jpg").is_file());
    assert!(!f.dir().join("a.jpg").exists());
    assert_eq!(h.state().recent_targets.first(), Some(&target));
}

#[test]
fn move_dialog_completes_folders() {
    let f = Fixture::new("move-complete");
    for d in ["alps/deep", "alpha", "beta"] {
        std::fs::create_dir_all(f.dir().join(d)).unwrap();
    }
    let mut h = f.harness(f.dir().join("a.jpg"), Settings::default());
    fn text(a: &App) -> &str {
        match &a.dialog {
            Dialog::Move { text, .. } => text,
            _ => panic!("no move dialog"),
        }
    }
    let listed = |h: &mut Harness<'_, App>| {
        wait(h, "folder names", |a| match &a.dialog {
            Dialog::Move { completion, .. } => completion
                .dirs
                .as_ref()
                .is_some_and(|d| !d.names.is_empty()),
            _ => false,
        });
        h.step();
    };
    let base = f.dir().display().to_string();
    menu(&mut h, Key::E, Key::M);
    h.step();
    press_mod(&mut h, Modifiers::COMMAND, Key::A);
    type_text(&mut h, &format!("{base}/al"));
    h.step();
    listed(&mut h);
    // Esc closes the list, not the dialog.
    h.get_by_label("alps");
    press(&mut h, Key::Escape);
    h.step();
    assert!(h.query_by_label("alps").is_none());
    type_text(&mut h, "p");
    h.step();
    h.step();
    // A click completes too.
    h.get_by_label("alpha").click();
    h.step();
    h.step();
    assert_eq!(text(h.state()), format!("{base}/alpha/"));
    press_mod(&mut h, Modifiers::COMMAND, Key::A);
    type_text(&mut h, &format!("{base}/al"));
    h.step();
    listed(&mut h);
    press(&mut h, Key::ArrowDown);
    press(&mut h, Key::Tab);
    assert_eq!(text(h.state()), format!("{base}/alps/"));
    h.step();
    listed(&mut h);
    h.get_by_label("deep");
    // Enter moves to the folder typed, not to the suggestion.
    press(&mut h, Key::Enter);
    wait(&mut h, "move", |a| a.op.is_none() && a.listing.len() == 4);
    assert!(f.dir().join("alps/a.jpg").is_file());
}

#[test]
fn preview_setting_is_restored() {
    let f = Fixture::new("preview");
    let settings = Settings {
        preview: true,
        stream: true,
        ..Settings::default()
    };
    let h = f.harness(f.dir(), settings);
    assert!(h.state().viewer.preview);
    assert!(h.state().viewer.mode == Mode::Stream);
    assert!(h.state().settings().preview);
}

#[test]
fn undo_move() {
    let f = Fixture::new("undo-move");
    let mut h = f.harness(f.dir().join("b.jpg"), Settings::default());
    press_mod(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(
        h.state().message.as_ref().map(|m| m.text.as_str()),
        Some("Nothing to undo")
    );
    let target = f.root.join("out");
    std::fs::create_dir(&target).unwrap();
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight); // b, c
    let (items, id) = (h.state().targets(), h.state().listing.id);
    h.state_mut()
        .start_op(OpKind::Move(target.clone()), items, id);
    wait(&mut h, "move", |a| a.op.is_none() && a.listing.len() == 3);
    assert!(target.join("b.jpg").exists() && target.join("c.jpg").exists());

    press_mod(&mut h, Modifiers::COMMAND, Key::Z);
    wait(&mut h, "undo", |a| {
        a.op.is_none() && a.scan.is_none() && a.listing.len() == 5
    });
    assert!(f.dir().join("b.jpg").exists() && f.dir().join("c.jpg").exists());
    assert!(!target.join("b.jpg").exists());
    // The restored files are selected again.
    assert_eq!(selected_name(h.state()), "b.jpg");
    assert_eq!(h.state().marks.iter().collect::<Vec<_>>(), [1, 2]);
    // Only one level: a second Ctrl+Z has nothing left.
    press_mod(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(
        h.state().message.as_ref().map(|m| m.text.as_str()),
        Some("Nothing to undo")
    );
}

#[test]
fn undo_rename_with_swapped_names() {
    let f = Fixture::new("undo-rename");
    let mut h = f.harness(f.dir(), Settings::default());
    // a.jpg <-> b.jpg, plus c.jpg -> z.jpg.
    let d = f.dir();
    let items = vec![
        (0, d.join("a.jpg")),
        (1, d.join("b.jpg")),
        (2, d.join("c.jpg")),
    ];
    let targets = Arc::new(vec![d.join("b.jpg"), d.join("a.jpg"), d.join("z.jpg")]);
    let size = |n: &str| std::fs::metadata(d.join(n)).unwrap().len();
    let (sa, sb) = (size("a.jpg"), size("b.jpg"));
    let id = h.state().listing.id;
    h.state_mut().start_op(OpKind::Rename(targets), items, id);
    wait(&mut h, "rename", |a| {
        a.op.is_none() && a.scan.is_none() && names(a).contains(&"z.jpg".into())
    });
    assert_eq!((size("a.jpg"), size("b.jpg")), (sb, sa));

    press_mod(&mut h, Modifiers::COMMAND, Key::Z);
    wait(&mut h, "undo", |a| {
        a.op.is_none() && a.scan.is_none() && names(a).contains(&"c.jpg".into())
    });
    assert_eq!((size("a.jpg"), size("b.jpg")), (sa, sb));
    assert_eq!(
        names(h.state()),
        ["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg"]
    );
}

#[test]
fn rename_current_folder_and_undo() {
    let f = Fixture::new("rename-dir");
    let mut h = f.harness(f.dir().join("c.jpg"), Settings::default());
    press(&mut h, Key::E);
    press(&mut h, Key::F);
    assert!(matches!(h.state().dialog, Dialog::RenameDir { .. }));
    h.step(); // the whole name is selected
    type_text(&mut h, "pics");
    h.step();
    press(&mut h, Key::Enter);
    let new = f.root.join("pics");
    wait(&mut h, "rename and rescan", |a| {
        a.op.is_none() && a.scan.is_none() && a.dir == new
    });
    assert!(new.join("c.jpg").is_file() && !f.dir().exists());
    assert_eq!(selected_name(h.state()), "c.jpg");
    assert_eq!(h.state().listing.root, new);

    press_mod(&mut h, Modifiers::COMMAND, Key::Z);
    let old = f.dir();
    wait(&mut h, "undo", |a| {
        a.op.is_none() && a.scan.is_none() && a.dir == old
    });
    assert!(f.dir().join("c.jpg").is_file() && !new.exists());
    assert_eq!(selected_name(h.state()), "c.jpg");
}

#[test]
fn rename_folder_never_overwrites() {
    let f = Fixture::new("rename-dir-taken");
    let mut h = f.harness(f.dir(), Settings::default());
    h.state_mut().open_rename_dir_dialog(f.dir().join("sub"));
    h.step();
    type_text(&mut h, "a.jpg");
    h.step();
    press(&mut h, Key::Enter);
    wait(&mut h, "rename", |a| a.op.is_none() && a.message.is_some());
    let m = h.state().message.as_ref().unwrap();
    assert!(m.error && m.text.contains("already exists"), "{}", m.text);
    assert!(f.dir().join("sub/f.jpg").is_file());
}

#[test]
fn permanent_delete_clears_undo() {
    let f = Fixture::new("undo-delete");
    let mut h = f.harness(f.dir(), Settings::default());
    let d = f.dir();
    let id = h.state().listing.id;
    h.state_mut().start_op(
        OpKind::Rename(Arc::new(vec![d.join("x.jpg")])),
        vec![(0, d.join("a.jpg"))],
        id,
    );
    wait(&mut h, "rename", |a| a.op.is_none() && a.scan.is_none());
    assert!(h.state().undo.is_some());
    let id = h.state().listing.id;
    h.state_mut()
        .start_op(OpKind::Delete, vec![(0, d.join("b.jpg"))], id);
    wait(&mut h, "delete", |a| a.op.is_none());
    assert!(h.state().undo.is_none());
}

#[test]
fn help_dialog_has_its_final_size_at_once() {
    // It used to grow a few points per frame (auto-shrinking scroll area),
    // so it took a long time to open.
    let f = Fixture::new("help-size");
    for size in [egui::vec2(1200.0, 600.0), egui::vec2(1200.0, 2000.0)] {
        let mut h = f.harness_sized(f.dir(), Settings::default(), size);
        press(&mut h, Key::Questionmark);
        let close = |h: &Harness<'_, App>| h.get_by_label("Close").rect();
        let first = close(&h);
        for _ in 0..5 {
            h.step();
        }
        assert_eq!(close(&h), first, "window {size:?}");
        assert!(first.max.y <= size.y, "Close button off screen in {size:?}");
    }
}

#[test]
fn settings_dialog() {
    let f = Fixture::new("settings");
    let mut h = f.harness(f.dir(), Settings::default());
    press_mod(&mut h, Modifiers::COMMAND, Key::Comma);
    assert!(matches!(h.state().dialog, Dialog::Settings));
    // Off by default.
    assert!(!h.state().viewer.preview);
    h.get_by_label("Show the thumbnail while an image loads")
        .click();
    h.step();
    assert!(h.state().viewer.preview);
    assert!(h.state().settings().preview);
    // App keys are ignored while it is open.
    press(&mut h, Key::ArrowRight);
    assert_eq!(h.state().selected, 0);
    press(&mut h, Key::Escape);
    assert!(matches!(h.state().dialog, Dialog::None));
    // The shortcut toggles it.
    press_mod(&mut h, Modifiers::COMMAND, Key::Comma);
    assert!(matches!(h.state().dialog, Dialog::Settings));
    h.get_by_label("Thumbnail size");
    press_mod(&mut h, Modifiers::COMMAND, Key::Comma);
    assert!(matches!(h.state().dialog, Dialog::None));
}

#[test]
fn theme_setting() {
    let f = Fixture::new("theme");
    let mut h = f.harness(f.dir(), Settings::default());
    assert_eq!(h.state().settings().theme, DEFAULT_THEME);
    press_mod(&mut h, Modifiers::COMMAND, Key::Comma);
    for (label, pref, theme) in [
        ("Light", ThemePreference::Light, egui::Theme::Light),
        ("Dark", ThemePreference::Dark, egui::Theme::Dark),
    ] {
        h.get_by_label(label).click();
        h.step();
        h.step();
        assert_eq!(h.ctx.theme(), theme);
        assert_eq!(h.state().settings().theme, pref);
    }
    // Buttons are at the right edge of the dialog.
    let close = h.get_by_label("Close").rect();
    assert!(close.left() > h.get_by_label("Dark").rect().right());
    let settings = Settings {
        theme: ThemePreference::Light,
        ..Settings::default()
    };
    let h = f.harness(f.dir(), settings);
    assert_eq!(h.state().ctx.theme(), egui::Theme::Light);
}

#[test]
fn copy_into_new_folder() {
    let f = Fixture::new("copy");
    let mut h = f.harness(f.dir().join("a.jpg"), Settings::default());
    let target = f.root.join("copies");
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight); // a, b
    menu(&mut h, Key::E, Key::C);
    assert!(matches!(h.state().dialog, Dialog::Move { copy: true, .. }));
    h.step(); // the dialog is drawn; the folder field takes focus
    h.get_by_label("Copy 2 files");
    press_mod(&mut h, Modifiers::COMMAND, Key::A);
    type_text(&mut h, &target.display().to_string());
    h.step();
    h.step();
    h.get_by_label("Create folder and copy");
    press(&mut h, Key::Enter);
    wait(&mut h, "copy", |a| a.op.is_none() && a.undo.is_some());
    assert!(target.join("a.jpg").is_file() && target.join("b.jpg").is_file());
    // The originals stay, and so does the selection.
    assert_eq!(h.state().listing.len(), 5);
    assert!(f.dir().join("a.jpg").exists());
    assert_eq!(h.state().marks.iter().collect::<Vec<_>>(), [0, 1]);
    assert_eq!(h.state().recent_targets.first(), Some(&target));
    assert_eq!(
        h.state().message.as_ref().map(|m| m.text.as_str()),
        Some("Copied 2 files to copies")
    );
}

#[test]
fn copy_never_overwrites() {
    let f = Fixture::new("copy-exists");
    let mut h = f.harness(f.dir().join("a.jpg"), Settings::default());
    let target = f.root.join("t");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("a.jpg"), b"keep").unwrap();
    menu(&mut h, Key::E, Key::C);
    assert!(matches!(h.state().dialog, Dialog::Move { copy: true, .. }));
    let (items, id) = (h.state().targets(), h.state().listing.id);
    h.state_mut().dialog = Dialog::None;
    h.state_mut()
        .start_op(OpKind::Copy(target.clone()), items, id);
    wait(&mut h, "copy", |a| a.op.is_none());
    assert_eq!(std::fs::read(target.join("a.jpg")).unwrap(), b"keep");
    let m = h.state().message.as_ref().unwrap();
    assert!(m.error && m.text.contains("already exists"), "{}", m.text);
}

/// `img` with subfolders `one/deep`, `sub` and `two`, each with an image.
fn tree_fixture(tag: &str) -> Fixture {
    let f = Fixture::new(tag);
    for d in ["one", "one/deep", "two"] {
        std::fs::create_dir_all(f.dir().join(d)).unwrap();
        write_jpeg(&f.dir().join(d).join("x.jpg"), 20, 20);
    }
    f
}

fn wait_dir(h: &mut Harness<'_, App>, dir: &Path) {
    let what = format!("opening {}", dir.display());
    wait(h, &what, |a| {
        a.dir == dir && a.scan.is_none() && a.dir_step.is_none()
    });
}

#[test]
fn tab_moves_keyboard_to_tree_and_back() {
    let f = tree_fixture("tree-keys");
    let mut h = f.harness(f.dir(), Settings::default());
    wait(&mut h, "tree", |a| a.tree.is_listed());
    press(&mut h, Key::ArrowRight);
    assert_eq!(selected_name(h.state()), "b.jpg");

    press(&mut h, Key::Tab);
    assert!(h.state().tree_focus);
    assert_eq!(h.ctx.memory(|m| m.focused()), None);
    press(&mut h, Key::ArrowDown);
    press(&mut h, Key::Delete); // not the image
    assert!(h.state().op.is_none());
    assert_eq!(h.state().tree.cursor(), f.dir().join("one"));
    assert_eq!(selected_name(h.state()), "b.jpg");

    // Expand, into the subfolder, back to its parent, collapse.
    press(&mut h, Key::ArrowRight);
    wait(&mut h, "subfolders", |a| a.tree.is_listed());
    press(&mut h, Key::ArrowRight);
    assert_eq!(h.state().tree.cursor(), f.dir().join("one/deep"));
    press(&mut h, Key::ArrowLeft);
    press(&mut h, Key::ArrowLeft);
    press(&mut h, Key::ArrowDown);
    assert_eq!(h.state().tree.cursor(), f.dir().join("sub"));

    press(&mut h, Key::Enter);
    wait_dir(&mut h, &f.dir().join("sub"));
    assert!(h.state().tree_focus && !h.state().fullscreen);

    press(&mut h, Key::Escape);
    assert!(!h.state().tree_focus);
    press_mod(&mut h, Modifiers::SHIFT, Key::Tab);
    assert!(h.state().tree_focus);
    press(&mut h, Key::Tab);
    assert!(!h.state().tree_focus);
}

#[test]
fn tab_does_nothing_in_fullscreen_and_completes_paths() {
    let f = Fixture::new("tab-other");
    let mut h = f.harness(f.dir(), Settings::default());
    press(&mut h, Key::F11);
    press(&mut h, Key::Tab);
    press(&mut h, Key::ArrowRight);
    assert!(!h.state().tree_focus);
    assert_eq!(selected_name(h.state()), "b.jpg");
    press(&mut h, Key::F11);

    // Out of the untouched path field, to the tree.
    press_mod(&mut h, Modifiers::COMMAND, Key::L);
    h.step();
    assert!(h.ctx.text_edit_focused());
    press(&mut h, Key::Tab);
    assert!(h.state().tree_focus && !h.ctx.text_edit_focused());
}

#[test]
fn fullscreen_hides_still_pointer() {
    let f = Fixture::new("pointer");
    let mut h = f.harness(f.dir(), Settings::default());
    let hidden =
        |h: &Harness<'_, App>| h.output().platform_output.cursor_icon == egui::CursorIcon::None;
    let still = |h: &mut Harness<'_, App>| {
        let t = h.ctx.input(|i| i.time);
        while h.ctx.input(|i| i.time) < t + 1.5 {
            h.step();
        }
    };
    h.hover_at(egui::pos2(800.0, 400.0));
    still(&mut h);
    assert!(!hidden(&h));

    press(&mut h, Key::F11);
    still(&mut h);
    assert!(hidden(&h));
    h.hover_at(egui::pos2(810.0, 400.0));
    h.step();
    assert!(!hidden(&h));
    still(&mut h);
    assert!(hidden(&h));

    // Nudges, also larger ones while scrolling, are not movement.
    h.hover_at(egui::pos2(811.0, 400.0));
    h.step();
    assert!(hidden(&h));
    for x in [815.0, 820.0, 825.0] {
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        });
        h.hover_at(egui::pos2(x, 400.0));
        h.step();
        assert!(hidden(&h));
    }
    still(&mut h);
    h.hover_at(egui::pos2(835.0, 400.0));
    h.step();
    assert!(!hidden(&h));
    still(&mut h);

    // Visible while there is something to click.
    press(&mut h, Key::E);
    h.step();
    assert!(!hidden(&h));
}

#[test]
fn alt_up_down_step_through_folders() {
    let f = tree_fixture("dir-step");
    let mut h = f.harness(f.dir(), Settings::default());
    for d in ["one", "one/deep", "sub", "two"] {
        press_mod(&mut h, Modifiers::ALT, Key::ArrowDown);
        wait_dir(&mut h, &f.dir().join(d));
    }
    // Also in fullscreen, where the tree isn't drawn.
    press(&mut h, Key::F11);
    for d in ["sub", "one/deep", "one", ""] {
        press_mod(&mut h, Modifiers::ALT, Key::ArrowUp);
        wait_dir(&mut h, &f.dir().join(d).components().collect::<PathBuf>());
    }
    press_mod(&mut h, Modifiers::ALT, Key::ArrowDown);
    wait_dir(&mut h, &f.dir().join("one"));
    press_mod(&mut h, Modifiers::ALT, Key::ArrowLeft);
    wait_dir(&mut h, &f.dir());
    assert!(h.state().fullscreen);
}

#[test]
fn tree_shows_folder_thumbnails() {
    let f = Fixture::new("dirthumbs");
    let mut h = f.harness(f.dir(), Settings::default());
    // The opened folder is revealed (visible) in the tree; its thumbnail
    // comes from an image directly inside it.
    let dir = f.dir();
    wait(&mut h, "folder thumbnail", |a| a.tree.has_thumb(&dir));
    // Generated into the (test) thumbnail cache, not the real one.
    assert!(f.root.join("thumbs/normal").is_dir());
}

#[test]
fn status_bar_sizes() {
    let f = Fixture::new("sizes");
    let mut h = f.harness(f.dir().join("b.jpg"), Settings::default());
    let size = |n: &str| std::fs::metadata(f.dir().join(n)).unwrap().len();
    let all: u64 = ["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg"]
        .iter()
        .map(|n| size(n))
        .sum();
    wait(&mut h, "size count", |a| a.sizes.is_some());
    assert_eq!(h.state().sizes.as_ref().unwrap().total, all);
    h.step();
    // Only the folder's totals; the current file's size is in the overlay.
    let fmt = crate::sizes::fmt_size;
    h.get_by_label(&format!("2 / 5 ({} total)", fmt(all)));
    assert!(h.query_by_label_contains(&fmt(size("b.jpg"))).is_none());

    // After a delete the total is adjusted, not counted again.
    let id = h.state().listing.id;
    let b = size("b.jpg");
    h.state_mut()
        .start_op(OpKind::Delete, vec![(1, f.dir().join("b.jpg"))], id);
    wait(&mut h, "delete", |a| a.op.is_none());
    assert!(h.state().size_job.is_none());
    let s = h.state().sizes.as_ref().unwrap();
    assert_eq!((s.listing_id, s.total), (h.state().listing.id, all - b));

    // Recursive: the subfolder's image counts too.
    menu(&mut h, Key::V, Key::R);
    wait(&mut h, "recursive count", |a| {
        a.scan.is_none() && a.sizes.is_some()
    });
    let f_jpg = std::fs::metadata(f.dir().join("sub/f.jpg")).unwrap().len();
    assert_eq!(h.state().sizes.as_ref().unwrap().total, all - b + f_jpg);
}

fn open_menu(h: &Harness<'_, App>) -> Option<Menu> {
    Menu::ALL
        .into_iter()
        .find(|m| Popup::is_id_open(&h.ctx, m.popup_id()))
}

#[test]
fn menus_open_and_close_with_keys() {
    let f = Fixture::new("menu-keys");
    let mut h = f.harness(f.dir(), Settings::default());
    press(&mut h, Key::E);
    assert_eq!(open_menu(&h), Some(Menu::Edit));
    h.step();
    h.get_by_label("Move to folder…");
    // Esc and unlisted keys close it without doing anything.
    press(&mut h, Key::Escape);
    assert_eq!(open_menu(&h), None);
    press(&mut h, Key::E);
    press(&mut h, Key::Z);
    assert_eq!(open_menu(&h), None);
    assert!(!h.state().viewer.fit_upscale);
    assert!(matches!(h.state().dialog, Dialog::None));
    // A modifier key on its own keeps it open.
    press(&mut h, Key::E);
    press(&mut h, Key::ShiftLeft);
    assert_eq!(open_menu(&h), Some(Menu::Edit));
    press(&mut h, Key::F);
    assert!(matches!(h.state().dialog, Dialog::RenameDir { .. }));
    // No menus while a dialog is open.
    press(&mut h, Key::V);
    assert_eq!(open_menu(&h), None);
}

#[test]
fn menus_open_with_alt() {
    let f = Fixture::new("menu-alt");
    let mut h = f.harness(f.dir(), Settings::default());
    for m in Menu::ALL {
        press_mod(&mut h, Modifiers::ALT, m.key());
        assert_eq!(open_menu(&h), Some(m));
        press(&mut h, Key::Escape);
        assert_eq!(open_menu(&h), None);
    }
    // The second key works with Alt released or still held.
    press_mod(&mut h, Modifiers::ALT, Key::V);
    press(&mut h, Key::I);
    assert!(h.state().info);
    press_mod(&mut h, Modifiers::ALT, Key::V);
    press_mod(&mut h, Modifiers::ALT, Key::I);
    assert!(!h.state().info);
    assert_eq!(open_menu(&h), None);
}

#[test]
fn menu_keys_in_one_frame() {
    let f = Fixture::new("menu-fast");
    let mut h = f.harness(f.dir(), Settings::default());
    h.key_press(Key::S);
    h.key_press(Key::Z);
    h.step();
    assert!(h.state().sort.descending);
    assert_eq!(open_menu(&h), None);
    wait(&mut h, "descending scan", |a| a.scan.is_none());
    assert_eq!(names(h.state())[0], "e.jpg");
    menu(&mut h, Key::S, Key::A);
    assert!(!h.state().sort.descending);
}

#[test]
fn menu_direct_key_and_arrows() {
    let f = Fixture::new("menu-arrows");
    let mut h = f.harness(f.dir(), Settings::default());
    // The direct key shown next to an entry works in the open menu too.
    press(&mut h, Key::E);
    press_mod(&mut h, Modifiers::SHIFT, Key::Delete);
    assert!(matches!(h.state().dialog, Dialog::ConfirmDelete { .. }));
    h.step();
    press(&mut h, Key::Escape);
    // Down, Down + Enter runs the second entry; the image cursor stays put.
    press(&mut h, Key::V);
    h.step();
    press(&mut h, Key::ArrowDown);
    h.step();
    press(&mut h, Key::ArrowDown);
    h.step();
    press(&mut h, Key::Enter);
    h.step();
    assert!(h.state().recursive);
    wait(&mut h, "recursive scan", |a| a.scan.is_none());
    assert!(!h.state().fullscreen);
    assert_eq!(h.state().selected, 0);
    assert_eq!(open_menu(&h), None);
    // Afterwards the app gets its keys back.
    h.step();
    press(&mut h, Key::ArrowRight);
    assert_eq!(h.state().selected, 1);
}

#[test]
fn menus_with_the_mouse() {
    let f = Fixture::new("menu-mouse");
    let mut h = f.harness(f.dir(), Settings::default());
    h.get_by_label("View").click();
    h.step();
    h.step();
    assert_eq!(open_menu(&h), Some(Menu::View));
    h.get_by_label("Recursive (include subfolders)").click();
    h.step();
    wait(&mut h, "recursive scan", |a| a.scan.is_none());
    assert_eq!(h.state().listing.len(), 6);
    assert_eq!(open_menu(&h), None);
    h.step();
    h.get_by_label("Recursive"); // status bar
}

#[test]
fn info_overlay() {
    let f = Fixture::new("info");
    let mut h = f.harness(f.dir().join("b.jpg"), Settings::default());
    assert!(h.query_by_label_contains("50×30").is_none());
    menu(&mut h, Key::V, Key::I);
    assert!(h.state().settings().info);
    wait(&mut h, "decode", |a| {
        a.full.peek(key_for(&a.listing, 1)).is_some()
    });
    h.step();
    let size = std::fs::metadata(f.dir().join("b.jpg")).unwrap().len();
    let rect = {
        let info = h.get_by_label_contains("50×30");
        let text = info.value().unwrap();
        assert!(text.starts_with("b.jpg\n50×30"), "{text}");
        assert!(text.contains(&crate::sizes::fmt_size(size)), "{text}");
        info.rect()
    };
    // At the bottom of the window: the image area has its full height.
    assert!((770.0..800.0).contains(&rect.bottom()), "{rect:?}");
    // A click on it still reaches the image.
    h.hover_at(rect.center());
    h.step();
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: rect.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    assert_eq!(h.state().selected, 2);
    // Also in fullscreen.
    press(&mut h, Key::Enter);
    h.step();
    h.get_by_label_contains("c.jpg\n");
    menu(&mut h, Key::V, Key::I);
    h.step();
    assert!(h.query_by_label_contains("c.jpg\n").is_none());
}

#[test]
fn context_menu_has_no_folder_rename() {
    let f = Fixture::new("context-menu");
    let mut h = f.harness(f.dir(), Settings::default());
    press(&mut h, Key::E);
    h.step();
    h.get_by_label("Rename current folder…");
    press(&mut h, Key::Escape);
    h.step();
    let pos = egui::pos2(60.0, 400.0); // a thumbnail in the grid
    h.hover_at(pos);
    h.step();
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    h.step();
    h.get_by_label("Rename…");
    assert!(h.query_by_label("Rename current folder…").is_none());
}

#[test]
fn fullscreen_acts_on_the_image_shown() {
    let f = Fixture::new("fullscreen-marks");
    let mut h = f.harness(f.dir().join("b.jpg"), Settings::default());
    let delete_items = |h: &mut Harness<'_, App>| {
        press_mod(h, Modifiers::SHIFT, Key::Delete);
        let Dialog::ConfirmDelete { items, .. } = &h.state().dialog else {
            panic!("no delete dialog");
        };
        let items: Vec<usize> = items.iter().map(|i| i.0).collect();
        press(h, Key::Escape);
        h.step();
        items
    };
    press_mod(&mut h, Modifiers::COMMAND, Key::A);
    press(&mut h, Key::Enter);
    h.step();
    assert!(h.state().fullscreen);
    assert_eq!(delete_items(&mut h), [1]);
    press(&mut h, Key::E);
    h.step();
    h.get_by_label("Move to trash"); // not "Move 5 files to trash"
    press(&mut h, Key::Escape);
    h.step();
    // Esc leaves fullscreen first; the selection is still there.
    press(&mut h, Key::Escape);
    assert!(!h.state().fullscreen);
    assert_eq!(delete_items(&mut h).len(), 5);
    press(&mut h, Key::Escape);
    assert!(h.state().marks.is_empty());
}

/// Stream mode with images `a` to `e` (2000 x 1500) loaded.
fn large_stream(f: &Fixture) -> Harness<'static, App> {
    for n in ["a", "b", "c", "d", "e"] {
        write_jpeg(&f.dir().join(format!("{n}.jpg")), 2000, 1500);
    }
    let settings = Settings {
        stream: true,
        ..Default::default()
    };
    let mut h = f.harness(f.dir(), settings);
    wait(&mut h, "images", |a| {
        ["a.jpg", "b.jpg", "c.jpg"]
            .iter()
            .all(|n| loaded(a, n).is_some())
    });
    h
}

#[test]
fn zoom_keys_in_stream_mode() {
    let f = Fixture::new("stream-zoom");
    let mut h = large_stream(&f);
    press(&mut h, Key::ArrowRight);
    h.step();
    assert_eq!(selected_name(h.state()), "b.jpg");
    press(&mut h, Key::Num1);
    assert_eq!(h.state().viewer.manual_zoom_pct(), Some(100.0));
    wait(&mut h, "full resolution", |a| {
        loaded_width(a, "b.jpg") == 2000 && loaded_width(a, "c.jpg") == 2000
    });
    // Taller than the view: Space pages through it.
    let offset = h.state().viewer.offset;
    press(&mut h, Key::Space);
    assert_eq!(selected_name(h.state()), "b.jpg");
    assert!(h.state().viewer.offset > offset + 300.0);

    // The current image stays the same, however small.
    for _ in 0..12 {
        press(&mut h, Key::Minus);
        assert_eq!(selected_name(h.state()), "b.jpg");
    }
    assert!(h.state().viewer.manual_zoom_pct().unwrap() < 10.0);
    // Stepping starts from it, not from the image at the top.
    for (key, name) in [
        (Key::Space, "c.jpg"),
        (Key::Minus, "c.jpg"),
        (Key::Space, "d.jpg"),
        (Key::Minus, "d.jpg"),
        (Key::Backspace, "c.jpg"),
        (Key::ArrowRight, "d.jpg"),
        (Key::Minus, "d.jpg"),
    ] {
        press(&mut h, key);
        h.step();
        assert_eq!(selected_name(h.state()), name, "{key:?}");
    }

    // Single mode has the same zoom; `Z` goes back to the fit.
    let zoom = h.state().viewer.zoom;
    menu(&mut h, Key::V, Key::S);
    assert_eq!(h.state().viewer.zoom, zoom);
    menu(&mut h, Key::V, Key::S);
    press(&mut h, Key::Minus);
    press(&mut h, Key::Z);
    h.step();
    assert_eq!(h.state().viewer.zoom, None);
    assert_eq!(selected_name(h.state()), "d.jpg");
    // Also from the bottom of a large image: all of it is shown.
    for key in [Key::Num1, Key::Space, Key::Z] {
        press(&mut h, key);
    }
    assert_eq!(selected_name(h.state()), "d.jpg");
    assert_eq!(h.state().viewer.offset, 0.0);
}

#[test]
fn stream_keeps_the_current_image_when_zooming_out_at_the_cursor() {
    let f = Fixture::new("stream-out");
    let mut h = large_stream(&f);
    h.event(egui::Event::PointerMoved(egui::pos2(1000.0, 500.0)));
    h.step();
    for _ in 0..8 {
        h.event(egui::Event::Zoom(0.7));
        h.step();
        h.step();
        assert_eq!(selected_name(h.state()), "a.jpg");
    }
    // Scrolling up at the start doesn't move forward either.
    press(&mut h, Key::ArrowUp);
    h.step();
    assert_eq!(selected_name(h.state()), "a.jpg");
}

#[test]
fn stream_zoom_without_room_for_images() {
    let f = Fixture::new("stream-narrow");
    let mut h = large_stream(&f);
    h.set_size(egui::vec2(100.0, 800.0));
    h.step();
    for key in [Key::Num1, Key::Plus, Key::Minus] {
        press(&mut h, key);
    }
    h.set_size(egui::vec2(1200.0, 800.0));
    h.step();
    h.step();
    assert!(h.state().viewer.offset.is_finite() && h.state().viewer.pan.x.is_finite());
}

#[test]
fn image_loading_above_the_view_moves_nothing() {
    let f = Fixture::new("stream-load");
    let mut h = large_stream(&f);
    press(&mut h, Key::ArrowRight);
    press(&mut h, Key::Num1);
    wait(&mut h, "full resolution", |a| {
        loaded_width(a, "b.jpg") == 2000 && loaded_width(a, "a.jpg") == 2000
    });
    // Scroll up to `a`, which is not loaded: `b` stays where it is.
    let key = key_for(&h.state().listing, 0);
    let top_of_b = |a: &App| {
        let above = if a.viewer.anchor == 0 { 1506.0 } else { 0.0 };
        above - a.viewer.offset
    };
    for up in [200.0, 600.0] {
        press(&mut h, Key::ArrowLeft);
        press(&mut h, Key::ArrowRight);
        h.state_mut().full.forget(key);
        h.state_mut().viewer.pending_scroll = -up;
        h.step();
        assert!(loaded(h.state(), "a.jpg").is_none());
        wait(&mut h, "image", |a| loaded(a, "a.jpg").is_some());
        h.step();
        let top = top_of_b(h.state());
        assert!((top - up).abs() < 1.0, "{up} {top}");
    }
}

#[test]
fn stream_zooms_at_the_cursor_and_pans() {
    let f = Fixture::new("stream-pan");
    let mut h = large_stream(&f);
    press(&mut h, Key::Num1);
    let pos = egui::pos2(1000.0, 500.0);
    h.event(egui::Event::PointerMoved(pos));
    h.step();
    // Image position under the cursor (the harness has a margin of 8 points).
    let y = |a: &App| (pos.y - 8.0 + a.viewer.offset) / a.viewer.zoom.unwrap();
    let before = y(h.state());
    let pan = h.state().viewer.pan.x;
    h.event(egui::Event::Zoom(1.5));
    h.step();
    assert_eq!(h.state().viewer.manual_zoom_pct(), Some(150.0));
    let after = y(h.state());
    assert!((after - before).abs() < 1.0, "{before} {after}");
    assert!(
        h.state().viewer.pan.x < pan,
        "cursor is right of the centre"
    );

    let (offset, pan) = (h.state().viewer.offset, h.state().viewer.pan.x);
    h.drag_at(pos);
    h.step();
    h.event(egui::Event::PointerMoved(pos + egui::vec2(50.0, -80.0)));
    h.step();
    h.drop_at(pos + egui::vec2(50.0, -80.0));
    h.step();
    assert!((h.state().viewer.offset - offset - 80.0).abs() < 1.0);
    assert!((h.state().viewer.pan.x - pan - 50.0).abs() < 1.0);
}

#[test]
fn mouse_wheel_scrolls_stream_and_thumbnails() {
    let f = Fixture::new("wheel");
    let mut h = large_stream(&f);
    press(&mut h, Key::Num1);
    h.state_mut().scroll.speed = 2.0;
    let notch = |h: &mut Harness<'_, App>, pos| {
        h.event(egui::Event::PointerMoved(pos));
        h.step();
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        });
        for _ in 0..30 {
            h.step();
        }
    };
    let before = h.state().viewer.offset;
    notch(&mut h, egui::pos2(1000.0, 500.0));
    let d = h.state().viewer.offset - before;
    assert!((d - 240.0).abs() < 1.0, "{d}");

    // Thumbnails: one row per notch at normal speed.
    h.state_mut().scroll.speed = 1.0;
    h.state_mut().thumb_pt = 300.0;
    h.state_mut().grid.top_row = 0.0;
    notch(&mut h, egui::pos2(100.0, 600.0));
    let row = h.state().grid.top_row;
    assert!((row - 1.0).abs() < 0.01, "{row}");
}

#[test]
fn keys_and_pinch_stop_coasting() {
    let f = Fixture::new("coast");
    let mut h = large_stream(&f);
    let frame = |h: &mut Harness<'_, App>| {
        h.input_mut().time = Some(h.ctx.input(|i| i.time) + 1.0 / 60.0);
        h.step();
    };
    let swipe = |h: &mut Harness<'_, App>| {
        h.event(egui::Event::PointerMoved(egui::pos2(1000.0, 500.0)));
        h.step();
        for (y, phase) in [
            (-10.0, egui::TouchPhase::Start),
            (-10.0, egui::TouchPhase::Move),
            (-10.0, egui::TouchPhase::Move),
            (0.0, egui::TouchPhase::End),
        ] {
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, y),
                phase,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            });
            frame(h);
        }
        let before = h.state().viewer.offset;
        frame(h);
        assert!(h.state().viewer.offset > before, "coasting");
    };

    swipe(&mut h);
    h.key_press(Key::Home);
    for _ in 0..5 {
        frame(&mut h);
    }
    assert_eq!(selected_name(h.state()), "a.jpg");
    assert_eq!(h.state().viewer.offset, 0.0);

    swipe(&mut h);
    h.state_mut().viewer.pinch = Some((1.1, None));
    frame(&mut h);
    let after_pinch = h.state().viewer.offset;
    for _ in 0..5 {
        frame(&mut h);
    }
    assert_eq!(h.state().viewer.offset, after_pinch);
}

#[test]
fn path_field_errors_and_home() {
    let f = Fixture::new("path-field");
    let mut h = f.harness(f.dir(), Settings::default());
    let enter = |h: &mut Harness<'_, App>, path: &str| {
        press_mod(h, Modifiers::COMMAND, Key::L);
        h.step();
        type_text(h, path);
        h.step();
        press(h, Key::Enter);
        h.step();
    };
    enter(&mut h, "/no/such/folder");
    assert!(h.state().path_error.is_some());
    assert_eq!(h.state().dir, f.dir());
    assert_eq!(h.state().path_edit, "/no/such/folder");
    // The field keeps the focus; editing removes the error.
    type_text(&mut h, "x");
    h.step();
    h.step();
    assert_eq!(h.state().path_edit, "/no/such/folderx");
    assert!(h.state().path_error.is_none());
    // Esc after an error brings back the current path.
    press(&mut h, Key::Enter);
    h.step();
    assert!(h.state().path_error.is_some());
    press(&mut h, Key::Escape);
    h.step();
    assert_eq!(h.state().path_edit, f.dir().display().to_string());
    // Relative to the current folder.
    enter(&mut h, "c.jpg");
    wait(&mut h, "scan", |a| a.scan.is_none());
    assert_eq!(h.state().selected, 2);
    enter(&mut h, "~");
    assert_eq!(Some(h.state().dir.clone()), dirs::home_dir());
}

#[test]
fn path_field_completes_folders() {
    let f = Fixture::new("path-complete");
    for d in ["alps/deep", "alpha", "beta", ".hidden"] {
        std::fs::create_dir_all(f.dir().join(d)).unwrap();
    }
    let mut h = f.harness(f.dir(), Settings::default());
    let listed = |h: &mut Harness<'_, App>| {
        wait(h, "folder names", |a| {
            a.path_completion
                .dirs
                .as_ref()
                .is_some_and(|d| !d.names.is_empty())
        });
        h.step();
    };
    let base = f.dir().display().to_string();
    press_mod(&mut h, Modifiers::COMMAND, Key::L);
    h.step();
    h.step();
    assert!(h.state().path_completion.dirs.is_none()); // nothing typed yet
    type_text(&mut h, &format!("{base}/al"));
    h.step();
    listed(&mut h);
    h.get_by_label("alpha");
    h.get_by_label("alps");
    // Arrow keys pick another one.
    press(&mut h, Key::ArrowDown);
    press(&mut h, Key::Tab);
    assert_eq!(h.state().path_edit, format!("{base}/alps/"));
    h.step();
    listed(&mut h);
    h.get_by_label("deep");
    // Enter opens what was typed, not the suggestion...
    press(&mut h, Key::Enter);
    assert_eq!(h.state().dir, f.dir().join("alps"));
    // ...unless the arrow keys were used.
    press_mod(&mut h, Modifiers::COMMAND, Key::L);
    h.step();
    h.step();
    type_text(&mut h, &format!("{base}/"));
    h.step();
    listed(&mut h);
    assert!(h.query_by_label(".hidden").is_none());
    press(&mut h, Key::ArrowDown);
    press(&mut h, Key::Enter);
    assert!(h.state().path_edit.ends_with('/'));
    assert_ne!(h.state().path_edit, format!("{base}/"));
    assert_eq!(h.state().dir, f.dir().join("alps"));
}

/// The toolbar and status bar stay within the side panel, also when it is
/// at its narrowest.
#[test]
fn bars_fit_the_side_panel() {
    let f = Fixture::new("bars");
    let settings = Settings {
        recursive: true,
        show_hidden: true,
        stream: true,
        sort_by_date: true,
        ..Settings::default()
    };
    let mut h = f.harness(f.dir(), settings);
    h.step();
    let rect = |h: &Harness<'_, App>, label: &str| h.get_by_label(label).rect();
    let right = rect(&h, "▾").right();
    assert!((340.0..380.0).contains(&right), "{right}");
    h.drag_at(egui::pos2(380.0, 700.0));
    h.step();
    h.hover_at(egui::pos2(20.0, 700.0));
    h.step();
    h.drop_at(egui::pos2(20.0, 700.0));
    h.step();
    h.step();
    let right = rect(&h, "▾").right();
    assert!((120.0..160.0).contains(&right), "{right}");
    for label in ["File", "Up"] {
        assert!(rect(&h, label).right() < 160.0, "{label}");
    }
    let fit = h.get_by_role(egui::accesskit::Role::ComboBox).rect();
    assert!(fit.left() > 40.0 && fit.right() < 160.0, "{fit:?}");
    assert!(h.get_by_label_contains(" / 6").rect().right() < 160.0);
    // Menus that are cut off still open with their key.
    press(&mut h, Key::G);
    h.step();
    assert_eq!(open_menu(&h), Some(Menu::Go));
    h.get_by_label("Up to parent folder");
}

#[test]
fn menus_in_fullscreen() {
    let f = Fixture::new("menu-fullscreen");
    let mut h = f.harness(f.dir(), Settings::default());
    press(&mut h, Key::Enter);
    assert!(h.state().fullscreen);
    press(&mut h, Key::V);
    h.step();
    h.get_by_label("Hidden files");
    // Esc closes the menu first, then leaves fullscreen.
    press(&mut h, Key::Escape);
    assert!(h.state().fullscreen);
    assert_eq!(open_menu(&h), None);
    press(&mut h, Key::Escape);
    assert!(!h.state().fullscreen);
    menu(&mut h, Key::V, Key::F);
    assert!(h.state().fullscreen);
    // The path field is in the toolbar, so this leaves fullscreen.
    menu(&mut h, Key::G, Key::L);
    assert!(!h.state().fullscreen);
}

#[test]
fn edit_path_and_recent_folders() {
    let f = Fixture::new("go");
    let mut h = f.harness(f.dir(), Settings::default());
    press_mod(&mut h, Modifiers::COMMAND, Key::L);
    h.step();
    type_text(&mut h, &f.dir().join("sub").display().to_string());
    h.step();
    press(&mut h, Key::Enter);
    let sub = f.dir().join("sub");
    wait(&mut h, "sub", |a| a.dir == sub && a.scan.is_none());
    menu(&mut h, Key::G, Key::R);
    h.step();
    assert!(Popup::is_id_open(&h.ctx, recent_popup_id()));
    press(&mut h, Key::ArrowDown);
    h.step();
    press(&mut h, Key::Enter);
    let dir = f.dir();
    wait(&mut h, "recent", |a| a.dir == dir && a.scan.is_none());
    menu(&mut h, Key::G, Key::U);
    assert_eq!(h.state().dir, f.root);
}

#[test]
fn path_field_copy_and_paste() {
    let f = Fixture::new("path-clipboard");
    let mut h = f.harness(f.dir(), Settings::default());
    press_mod(&mut h, Modifiers::COMMAND, Key::L);
    h.step();
    h.event(egui::Event::Copy);
    h.step();
    let copied = f.dir().display().to_string();
    assert!(
        h.output()
            .platform_output
            .commands
            .contains(&egui::OutputCommand::CopyText(copied))
    );
    let sub = f.dir().join("sub");
    h.event(egui::Event::Paste(sub.display().to_string()));
    h.step();
    press(&mut h, Key::Enter);
    wait(&mut h, "sub", |a| a.dir == sub && a.scan.is_none());
}

#[test]
fn click_outside_closes_menu_only() {
    let f = Fixture::new("menu-click");
    let mut h = f.harness(f.dir(), Settings::default());
    let click = |h: &mut Harness<'_, App>| {
        let pos = egui::pos2(900.0, 500.0);
        h.hover_at(pos);
        h.step();
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
            h.step();
        }
    };
    for fullscreen in [false, true] {
        h.state_mut().fullscreen = fullscreen;
        press(&mut h, Key::Home);
        press(&mut h, Key::V);
        h.step();
        click(&mut h);
        assert_eq!(open_menu(&h), None);
        assert_eq!(h.state().selected, 0);
        click(&mut h);
        assert_eq!(h.state().selected, 1);
    }
}

#[test]
fn file_menu() {
    let f = Fixture::new("menu-file");
    let mut h = f.harness(f.dir(), Settings::default());
    menu(&mut h, Key::F, Key::S);
    assert!(matches!(h.state().dialog, Dialog::Settings));
    h.step();
    press(&mut h, Key::Escape);
    menu(&mut h, Key::F, Key::H);
    assert!(matches!(h.state().dialog, Dialog::Help));
    h.step();
    press(&mut h, Key::Escape);
    write_jpeg(&f.dir().join("new.jpg"), 20, 20);
    menu(&mut h, Key::F, Key::R);
    wait(&mut h, "rescan", |a| a.scan.is_none());
    assert_eq!(h.state().listing.len(), 6);
    menu(&mut h, Key::E, Key::A);
    assert_eq!(h.state().marks.len(), 6);
}

/// An application that appends its arguments to `log`.
#[cfg(target_os = "linux")]
fn logging_app(apps: &openwith::AppsFixture, id: &str, code: &str) -> PathBuf {
    let log = apps.root.join(format!("{id}.log"));
    let script = apps.root.join("bin").join(id);
    let text = format!("echo \"$@\" >> '{}'\n", log.display());
    std::fs::write(&script, text).unwrap();
    apps.app(
        &format!("sys/applications/{id}.desktop"),
        id,
        &format!("sh {} {code}", script.display()),
        "image/jpeg",
    );
    log
}

#[cfg(target_os = "linux")]
fn wait_for_lines(log: &Path, n: usize) -> Vec<String> {
    let t = Instant::now();
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.lines().count() >= n {
            return text.lines().map(str::to_string).collect();
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{n} lines: {text}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn open_with() {
    let f = Fixture::new("openwith");
    let apps = openwith::AppsFixture::new("ui");
    let first = logging_app(&apps, "first", "%F");
    let second = logging_app(&apps, "second", "%f");
    let mut h = f.harness(f.dir(), Settings::default());
    h.state_mut().open_env = apps.env();
    let path = |n: &str| f.dir().join(n).display().to_string();
    let listed = |a: &App| matches!(&a.dialog, Dialog::OpenWith { apps: Some(_), .. });
    let closed = |a: &App| matches!(a.dialog, Dialog::None);

    // All keys in one frame: the default application.
    for k in [Key::E, Key::O, Key::Enter] {
        h.key_press(k);
    }
    wait(&mut h, "start", closed);
    assert_eq!(wait_for_lines(&first, 1), [path("a.jpg")]);

    // By number, one process per file.
    press_mod(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    menu(&mut h, Key::E, Key::O);
    wait(&mut h, "list", listed);
    h.get_by_label("Open 2 files with");
    press(&mut h, Key::Num9); // no such entry
    assert!(listed(h.state()));
    press(&mut h, Key::Num2);
    wait(&mut h, "start", closed);
    let mut lines = wait_for_lines(&second, 2);
    lines.sort();
    assert_eq!(lines, [path("a.jpg"), path("b.jpg")]);

    // With the arrow keys, also in fullscreen.
    press(&mut h, Key::Escape);
    press(&mut h, Key::Enter);
    assert!(h.state().fullscreen);
    menu(&mut h, Key::E, Key::O);
    wait(&mut h, "list", listed);
    h.step();
    press(&mut h, Key::ArrowDown);
    h.step();
    press(&mut h, Key::Enter);
    wait(&mut h, "start", closed);
    assert_eq!(wait_for_lines(&second, 3)[2], path("b.jpg"));

    // With the mouse.
    menu(&mut h, Key::E, Key::O);
    wait(&mut h, "list", listed);
    h.step();
    h.get_by_label("first").click();
    wait(&mut h, "start", closed);
    assert_eq!(wait_for_lines(&first, 2)[1], path("b.jpg"));
    wait(&mut h, "results", |a| a.opening.is_empty());
    assert!(h.state().message.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn open_with_limits_the_number_of_files() {
    let f = Fixture::new("openwith-many");
    let apps = openwith::AppsFixture::new("many");
    let log = logging_app(&apps, "single", "%f");
    for i in 0..16 {
        write_jpeg(&f.dir().join(format!("x{i:02}.jpg")), 8, 8);
    }
    let mut h = f.harness(f.dir(), Settings::default());
    h.state_mut().open_env = apps.env();
    menu(&mut h, Key::E, Key::A);
    menu(&mut h, Key::E, Key::O);
    h.step();
    h.get_by_label("Open with… takes at most 20 files; 21 are selected.");
    press(&mut h, Key::Num1);
    press(&mut h, Key::Escape);
    assert!(matches!(h.state().dialog, Dialog::None));
    assert!(h.state().opening.is_empty() && !log.exists());

    h.state_mut().marks.toggle(0);
    menu(&mut h, Key::E, Key::O);
    press(&mut h, Key::Enter);
    wait(&mut h, "start", |a| matches!(a.dialog, Dialog::None));
    assert_eq!(wait_for_lines(&log, 20).len(), 20);
}

#[cfg(target_os = "linux")]
#[test]
fn open_with_nothing_registered() {
    let f = Fixture::new("openwith-none");
    let apps = openwith::AppsFixture::new("none");
    let mut h = f.harness(f.dir(), Settings::default());
    h.state_mut().open_env = apps.env();
    menu(&mut h, Key::E, Key::O);
    wait(&mut h, "list", |a| {
        matches!(&a.dialog, Dialog::OpenWith { apps: Some(_), .. })
    });
    h.step();
    h.get_by_label("No application found for these files");
    press(&mut h, Key::Escape);
    assert!(matches!(h.state().dialog, Dialog::None));
}

#[cfg(target_os = "linux")]
#[test]
fn files_edited_elsewhere_are_reloaded() {
    let f = Fixture::new("openwith-edit");
    let apps = openwith::AppsFixture::new("edit");
    logging_app(&apps, "editor", "%F");
    let settings = Settings {
        info: true,
        ..Settings::default()
    };
    let mut h = f.harness(f.dir(), settings);
    h.state_mut().open_env = apps.env();
    let key = key_for(&h.state().listing, 0);
    assert_eq!(key, key_for_path(&f.dir().join("a.jpg")));
    let width = move |a: &App| match a.full.peek(key) {
        Some(FullEntry::Ready(f)) => f.orig[0],
        _ => 0,
    };
    wait(&mut h, "image", |a| {
        width(a) == 40 && a.thumbs.peek(key).is_some()
    });
    menu(&mut h, Key::E, Key::O);
    press(&mut h, Key::Enter);
    wait(&mut h, "start", |a| {
        a.opening.is_empty() && !a.opened.is_empty()
    });

    let focus = |h: &mut Harness<'_, App>, on: bool| {
        h.input_mut().focused = on;
        h.event(egui::Event::WindowFocused(on));
        h.step();
    };
    focus(&mut h, false);
    write_jpeg(&f.dir().join("a.jpg"), 100, 20);
    h.step();
    assert_eq!(width(h.state()), 40);
    focus(&mut h, true);
    wait(&mut h, "reload", |a| {
        width(a) == 100 && a.thumbs.peek(key).is_some_and(|t| t.size[1] < 30)
    });
    // Hidden windows get no frame when they lose the focus. Sorted by date,
    // the file also moves.
    menu(&mut h, Key::S, Key::D);
    wait(&mut h, "date scan", |a| a.scan.is_none());
    write_jpeg(&f.dir().join("a.jpg"), 120, 20);
    set_mtime(&f.dir().join("a.jpg"), 4_000_000_000);
    h.event(egui::Event::WindowFocused(true));
    wait(&mut h, "reload", |a| width(a) == 120 && a.scan.is_none());
    assert_eq!(names(h.state())[4], "a.jpg");
    assert_eq!(selected_name(h.state()), "a.jpg");
    h.step();
    let shown = h.state().date_cache.clone().unwrap().1;
    assert_eq!(shown, fmt_time(4_000_000_000 * 1_000_000_000));
}

#[cfg(target_os = "linux")]
fn set_mtime(path: &Path, secs: u64) {
    let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

#[test]
fn trailing_slash_is_dropped() {
    let f = Fixture::new("slash");
    let mut dir = f.dir().into_os_string();
    dir.push("/");
    let h = f.harness(dir.into(), Settings::default());
    let path = f.dir().join("a.jpg");
    assert_eq!(key_for(&h.state().listing, 0), key_for_path(&path));
}

#[cfg(target_os = "linux")]
#[test]
fn open_with_from_menu_by_enter_shows_the_list() {
    let f = Fixture::new("openwith-enter");
    let apps = openwith::AppsFixture::new("enter");
    let log = logging_app(&apps, "app", "%F");
    let mut h = f.harness(f.dir(), Settings::default());
    h.state_mut().open_env = apps.env();
    press(&mut h, Key::E);
    h.step();
    // Undo, the first entry, is disabled.
    press(&mut h, Key::ArrowDown);
    h.step();
    press(&mut h, Key::Enter);
    assert!(matches!(h.state().dialog, Dialog::OpenWith { .. }));
    wait(&mut h, "list", |a| {
        matches!(&a.dialog, Dialog::OpenWith { apps: Some(_), .. })
    });
    for _ in 0..5 {
        h.step();
    }
    assert!(matches!(h.state().dialog, Dialog::OpenWith { .. }));
    assert!(!log.exists());
}

#[test]
fn results_for_the_old_file_are_dropped() {
    let f = Fixture::new("stale");
    let mut h = f.harness(f.dir(), Settings::default());
    let key = key_for(&h.state().listing, 0);
    wait(&mut h, "images", |a| {
        a.full.peek(key).is_some() && a.thumbs.peek(key).is_some()
    });
    // Load again, and let the results wait in the queue.
    h.state_mut().full.forget(key);
    h.state_mut().thumbs.forget(key);
    h.step();
    let t = Instant::now();
    while h.state().full.pending() + h.state().thumbs.pending() > 0 {
        assert!(t.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
    h.state_mut().full.forget(key);
    h.state_mut().thumbs.forget(key);
    let ctx = h.ctx.clone();
    let app = h.state_mut();
    for _ in 0..10 {
        app.full.poll(&ctx);
    }
    app.thumbs.poll(&ctx);
    assert!(app.full.peek(key).is_none() && app.thumbs.peek(key).is_none());
    wait(&mut h, "images again", |a| {
        a.full.peek(key).is_some() && a.thumbs.peek(key).is_some()
    });
}

#[test]
fn window_title_shows_file_and_folder() {
    let f = Fixture::new("title");
    let settings = Settings {
        recursive: true,
        ..Settings::default()
    };
    let mut h = f.harness(f.dir(), settings);
    assert_eq!(h.state().title, "a.jpg – img – pxlv");
    h.state_mut().select(1);
    h.step();
    assert_eq!(h.state().title, "b.jpg – img – pxlv");
    let sent = &h.output().viewport_output[&egui::ViewportId::ROOT].commands;
    let title = "b.jpg – img – pxlv".to_owned();
    assert!(sent.contains(&egui::ViewportCommand::Title(title)));
    // In a subfolder: the folder that contains the file.
    press(&mut h, Key::End);
    assert_eq!(h.state().title, "f.jpg – sub – pxlv");

    std::fs::create_dir(f.root.join("empty")).unwrap();
    h.state_mut().navigate(f.root.join("empty"), None);
    wait(&mut h, "scan", |a| a.scan.is_none());
    assert_eq!(h.state().title, "empty – pxlv");
}
