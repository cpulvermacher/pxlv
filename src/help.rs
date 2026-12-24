//! Keyboard shortcut overview (`?`), generated from the command table.

use crate::commands::{SECTIONS, localize, shortcut_text};

pub fn ui(ui: &mut egui::Ui) {
    // One grid for all sections so the columns line up.
    egui::Grid::new("shortcuts")
        .num_columns(2)
        .spacing([16.0, 4.0])
        .show(ui, |ui| {
            for (i, s) in SECTIONS.iter().enumerate() {
                if i > 0 {
                    ui.end_row(); // blank line between sections
                }
                ui.strong(s.title);
                ui.end_row();
                for c in s.commands {
                    let keys: Vec<String> = s
                        .menu
                        .and_then(|m| c.sequence_text(m))
                        .into_iter()
                        .chain(c.direct.iter().map(|&d| shortcut_text(d)))
                        .collect();
                    ui.monospace(keys.join(", "));
                    ui.label(c.label);
                    ui.end_row();
                }
                for (keys, action) in s.extra {
                    ui.monospace(localize(keys));
                    ui.label(*action);
                    ui.end_row();
                }
            }
        });
}
