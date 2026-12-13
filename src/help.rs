//! Keyboard shortcut overview (`?`). Keep in sync with the Keys table in
//! README.md.

/// (section, [(keys, action)])
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Navigation",
        &[
            ("Right / Space, Left / Backspace", "Next / previous image"),
            ("F1 / F2", "Previous / next image"),
            (
                "Click / right-click on image",
                "Next / previous image (single mode)",
            ),
            (
                "Up / Down, PgUp / PgDn",
                "Move by grid row / page (single mode)",
            ),
            ("Home / End", "First / last image"),
            (
                "Mouse wheel over image",
                "Next / previous (single mode), scroll (stream)",
            ),
            ("Alt+Up", "Parent folder"),
            ("F5", "Rescan"),
            ("Ctrl+Q", "Quit"),
        ],
    ),
    (
        "View",
        &[
            ("Ctrl+wheel, pinch, + / -", "Zoom; drag to pan"),
            ("Z", "Fit; again: also enlarge small images"),
            ("1", "100 %"),
            (
                "W",
                "Fit to width; wheel / Space scroll through tall images first",
            ),
            ("S", "Stream mode (Space / Shift+Space step image by image)"),
            ("F, F11, Enter", "Fullscreen; Esc to leave"),
            ("R", "Recursive: include all subfolders"),
            ("D", "Sort by name / date"),
        ],
    ),
    (
        "Selection",
        &[
            ("Ctrl+click, Shift+click", "Select multiple files / a range"),
            (
                "Shift+navigation keys",
                "Extend the selection (arrows, PgUp / PgDn, Home / End)",
            ),
            (
                "Ctrl+arrows, Ctrl+Space",
                "Move without changing the selection, toggle the current file",
            ),
            ("Ctrl+A, Esc", "Select all / clear selection"),
        ],
    ),
    (
        "Files",
        &[
            ("Delete", "Move to trash"),
            ("Shift+Delete", "Delete permanently (asks first)"),
            ("Ctrl+M", "Move to folder…"),
            ("Ctrl+C", "Copy to folder…"),
            (
                "Ctrl+R",
                "Rename; several files: template with {name} and {ext}",
            ),
            ("Drag thumbnails onto a folder", "Move there"),
            (
                "Ctrl+Shift+R",
                "Rename the current folder (other folders: right-click in the tree)",
            ),
            ("Ctrl+Z", "Undo the last move, copy, trash or rename"),
        ],
    ),
    (
        "Help",
        &[
            ("?", "Show / hide this list"),
            ("Ctrl+,", "Settings (thumbnail size, preview)"),
        ],
    ),
];

pub fn ui(ui: &mut egui::Ui) {
    // One grid for all sections so the columns line up.
    egui::Grid::new("shortcuts")
        .num_columns(2)
        .spacing([16.0, 4.0])
        .show(ui, |ui| {
            for (i, (section, rows)) in SHORTCUTS.iter().enumerate() {
                if i > 0 {
                    ui.end_row(); // blank line between sections
                }
                ui.strong(*section);
                ui.end_row();
                for (keys, action) in *rows {
                    ui.monospace(*keys);
                    ui.label(*action);
                    ui.end_row();
                }
            }
        });
}
