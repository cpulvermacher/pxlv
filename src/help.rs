//! Keyboard shortcut overview (`?`), generated from the command table. The
//! menus show their own keys, so only the letters that open them are listed.

use crate::commands::{Menu, SECTIONS, localize, shortcut_text};

pub fn ui(ui: &mut egui::Ui) {
    // One grid for all sections so the columns line up.
    egui::Grid::new("shortcuts")
        .num_columns(2)
        .spacing([16.0, 4.0])
        .show(ui, |ui| {
            for s in SECTIONS.iter().filter(|s| s.menu.is_none()) {
                ui.strong(s.title);
                ui.end_row();
                for c in s.commands {
                    let keys: Vec<String> = c.direct.iter().map(|&d| shortcut_text(d)).collect();
                    ui.monospace(keys.join(", "));
                    ui.label(c.label);
                    ui.end_row();
                }
                for (keys, action) in s.extra {
                    ui.monospace(localize(keys));
                    ui.label(*action);
                    ui.end_row();
                }
                ui.end_row(); // blank line between sections
            }
            ui.strong("Menus");
            ui.weak("With or without Alt, then the key shown next to an entry");
            ui.end_row();
            for m in Menu::ALL {
                ui.monospace(m.key().name());
                ui.label(m.title());
                ui.end_row();
            }
        });
}
