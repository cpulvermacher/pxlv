//! All keyboard commands: what they are called and which keys run them. Key
//! handling, menus, tooltips and the help dialog all read this table; a test
//! checks the README against it.

use egui::{Key, Modifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    OpenWith,
    MoveTo,
    CopyTo,
    Rename,
    RenameDir,
    Trash,
    Delete,
    Undo,
    Stream,
    Recursive,
    Hidden,
    Info,
    Fullscreen,
    SortName,
    SortDate,
    SortAsc,
    SortDesc,
    Parent,
    PrevDir,
    NextDir,
    RecentDirs,
    EditPath,
    Rescan,
    Fit,
    FitWidth,
    ZoomActual,
    ZoomIn,
    ZoomOut,
    ToggleMark,
    SelectAll,
    Escape,
    Help,
    Settings,
    Quit,
}

/// A menu opened by its letter; a second key then picks an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    File,
    Edit,
    View,
    Sort,
    Go,
}

impl Menu {
    pub const ALL: [Menu; 5] = [Menu::File, Menu::Edit, Menu::View, Menu::Sort, Menu::Go];

    pub fn title(self) -> &'static str {
        match self {
            Menu::File => "File",
            Menu::Edit => "Edit",
            Menu::View => "View",
            Menu::Sort => "Sort",
            Menu::Go => "Go",
        }
    }

    /// The first letter of the title (underlined in the menu bar).
    pub fn key(self) -> Key {
        match self {
            Menu::File => Key::F,
            Menu::Edit => Key::E,
            Menu::View => Key::V,
            Menu::Sort => Key::S,
            Menu::Go => Key::G,
        }
    }

    pub fn popup_id(self) -> egui::Id {
        egui::Id::unique(("menu", self.title()))
    }

    pub fn commands(self) -> &'static [Command] {
        SECTIONS
            .iter()
            .find(|s| s.menu == Some(self))
            .map_or(&[], |s| s.commands)
    }
}

type Shortcut = (Modifiers, Key);

pub struct Command {
    pub cmd: Cmd,
    pub label: &'static str,
    /// Key inside the menu.
    pub menu_key: Option<Shortcut>,
    /// Keys that work without opening a menu.
    pub direct: &'static [Shortcut],
}

pub struct Section {
    pub title: &'static str,
    pub menu: Option<Menu>,
    pub commands: &'static [Command],
    /// Further (keys, action) lines for the help dialog: mouse actions and
    /// cursor movement.
    pub extra: &'static [(&'static str, &'static str)],
}

const NONE: Modifiers = Modifiers::NONE;
const SHIFT: Modifiers = Modifiers::SHIFT;
const COMMAND: Modifiers = Modifiers::COMMAND;

const fn entry(
    cmd: Cmd,
    label: &'static str,
    key: Shortcut,
    direct: &'static [Shortcut],
) -> Command {
    Command {
        cmd,
        label,
        menu_key: Some(key),
        direct,
    }
}

const fn direct(cmd: Cmd, label: &'static str, direct: &'static [Shortcut]) -> Command {
    Command {
        cmd,
        label,
        menu_key: None,
        direct,
    }
}

pub const SECTIONS: &[Section] = &[
    Section {
        title: "File",
        menu: Some(Menu::File),
        commands: &[
            entry(
                Cmd::Settings,
                "Settings…",
                (NONE, Key::S),
                &[(COMMAND, Key::Comma)],
            ),
            entry(
                Cmd::Help,
                "Keyboard shortcuts…",
                (NONE, Key::H),
                &[(NONE, Key::Questionmark)],
            ),
            entry(
                Cmd::Rescan,
                "Rescan folder",
                (NONE, Key::R),
                &[(NONE, Key::F5)],
            ),
            entry(Cmd::Quit, "Quit", (NONE, Key::Q), &[(COMMAND, Key::Q)]),
        ],
        extra: &[],
    },
    Section {
        title: "Edit",
        menu: Some(Menu::Edit),
        commands: &[
            entry(Cmd::Undo, "Undo", (NONE, Key::U), &[(COMMAND, Key::Z)]),
            entry(Cmd::OpenWith, "Open with…", (NONE, Key::O), &[]),
            entry(Cmd::MoveTo, "Move to folder…", (NONE, Key::M), &[]),
            entry(Cmd::CopyTo, "Copy to folder…", (NONE, Key::C), &[]),
            entry(Cmd::Rename, "Rename…", (NONE, Key::R), &[]),
            entry(
                Cmd::RenameDir,
                "Rename current folder…",
                (NONE, Key::F),
                &[],
            ),
            entry(
                Cmd::Trash,
                "Move to trash",
                (NONE, Key::T),
                &[(NONE, Key::Delete)],
            ),
            entry(
                Cmd::Delete,
                "Delete permanently…",
                (NONE, Key::D),
                &[(SHIFT, Key::Delete)],
            ),
            entry(
                Cmd::SelectAll,
                "Select all",
                (NONE, Key::A),
                &[(COMMAND, Key::A)],
            ),
        ],
        extra: &[],
    },
    Section {
        title: "View",
        menu: Some(Menu::View),
        commands: &[
            entry(Cmd::Stream, "Stream of images", (NONE, Key::S), &[]),
            entry(
                Cmd::Recursive,
                "Recursive (include subfolders)",
                (NONE, Key::R),
                &[],
            ),
            entry(Cmd::Hidden, "Hidden files", (NONE, Key::H), &[]),
            entry(Cmd::Info, "Info overlay", (NONE, Key::I), &[]),
            entry(
                Cmd::Fullscreen,
                "Fullscreen",
                (NONE, Key::F),
                &[(NONE, Key::Enter), (NONE, Key::F11)],
            ),
        ],
        extra: &[],
    },
    Section {
        title: "Sort",
        menu: Some(Menu::Sort),
        commands: &[
            entry(Cmd::SortName, "By name", (NONE, Key::N), &[]),
            entry(Cmd::SortDate, "By date modified", (NONE, Key::D), &[]),
            entry(Cmd::SortAsc, "Ascending", (NONE, Key::A), &[]),
            entry(Cmd::SortDesc, "Descending", (NONE, Key::Z), &[]),
        ],
        extra: &[],
    },
    Section {
        title: "Go",
        menu: Some(Menu::Go),
        commands: &[
            entry(
                Cmd::Parent,
                "Up to parent folder",
                (NONE, Key::U),
                &[(Modifiers::ALT, Key::ArrowLeft)],
            ),
            entry(
                Cmd::PrevDir,
                "Previous folder in the tree",
                (NONE, Key::P),
                &[(Modifiers::ALT, Key::ArrowUp)],
            ),
            entry(
                Cmd::NextDir,
                "Next folder in the tree",
                (NONE, Key::N),
                &[(Modifiers::ALT, Key::ArrowDown)],
            ),
            entry(Cmd::RecentDirs, "Recent folders…", (NONE, Key::R), &[]),
            entry(
                Cmd::EditPath,
                "Location",
                (NONE, Key::L),
                &[(COMMAND, Key::L)],
            ),
        ],
        extra: &[],
    },
    Section {
        title: "Navigation",
        menu: None,
        commands: &[],
        extra: &[
            ("Right / Space / F2", "Next image"),
            ("Left / Backspace / F1", "Previous image"),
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
            (
                "Space / Shift+Space",
                "Next / previous image in stream mode",
            ),
        ],
    },
    Section {
        title: "Zoom",
        menu: None,
        commands: &[
            direct(
                Cmd::Fit,
                "Fit; again: also enlarge small images",
                &[(NONE, Key::Z)],
            ),
            direct(Cmd::ZoomActual, "100 %", &[(NONE, Key::Num1)]),
            direct(
                Cmd::FitWidth,
                "Fit to width; wheel / Space scroll through tall images first",
                &[(NONE, Key::W)],
            ),
            direct(
                Cmd::ZoomIn,
                "Zoom in",
                &[(NONE, Key::Plus), (NONE, Key::Equals)],
            ),
            direct(Cmd::ZoomOut, "Zoom out", &[(NONE, Key::Minus)]),
        ],
        extra: &[
            ("Ctrl+wheel, pinch", "Zoom; drag to pan"),
            (
                "Ctrl++ / Ctrl+- / Ctrl+0",
                "Interface size: larger, smaller, reset",
            ),
        ],
    },
    Section {
        title: "Selection",
        menu: None,
        commands: &[
            direct(
                Cmd::ToggleMark,
                "Select / unselect the current file",
                // The real Ctrl key on macOS too: Cmd+Space is Spotlight.
                &[(Modifiers::CTRL, Key::Space)],
            ),
            direct(
                Cmd::Escape,
                "Leave fullscreen, clear selection",
                &[(NONE, Key::Escape)],
            ),
        ],
        extra: &[
            ("Ctrl+click, Shift+click", "Select multiple files / a range"),
            (
                "Shift+navigation keys",
                "Extend the selection (arrows, PgUp / PgDn, Home / End)",
            ),
            ("Ctrl+arrows", "Move without changing the selection"),
        ],
    },
    Section {
        title: "Folder tree",
        menu: None,
        commands: &[],
        extra: &[
            ("Alt+Up / Alt+Down", "Previous / next folder"),
            ("Alt+Left", "Up to parent folder"),
            ("Tab", "Switch between images and folder tree"),
            ("Up / Down, PgUp / PgDn, Home / End", "Move in the tree"),
            ("Right / Left", "Expand / collapse, or go to the parent"),
            ("Enter", "Open the folder"),
            ("Esc", "Back to the images"),
        ],
    },
    Section {
        title: "Mouse",
        menu: None,
        commands: &[],
        extra: &[
            ("Double-click a thumbnail", "Fullscreen"),
            ("Right-click in grid", "Edit menu"),
            ("Right-click in tree", "Rename that folder"),
            ("Drag thumbnails onto a folder", "Move there"),
        ],
    },
];

const PRIMARY: &str = if cfg!(target_os = "macos") {
    "Cmd"
} else {
    "Ctrl"
};

pub fn all() -> impl Iterator<Item = &'static Command> {
    SECTIONS.iter().flat_map(|s| s.commands)
}

pub fn get(cmd: Cmd) -> &'static Command {
    all().find(|c| c.cmd == cmd).expect("every Cmd is listed")
}

/// The command `key` runs while `menu` is open: an entry's menu key or the
/// direct key shown next to it. Alt may still be held from opening the menu.
pub fn in_menu(menu: Menu, mods: Modifiers, key: Key) -> Option<Cmd> {
    menu.commands()
        .iter()
        .find(|c| {
            c.menu_key
                .iter()
                .chain(c.direct)
                .any(|&(m, k)| k == key && mods.matches_exact(m))
                || (mods.matches_exact(Modifiers::ALT) && c.menu_key == Some((NONE, key)))
        })
        .map(|c| c.cmd)
}

/// Extra lines are written with "Ctrl"; on macOS that is Cmd.
pub fn localize(keys: &str) -> String {
    keys.replace("Ctrl", PRIMARY)
}

pub fn shortcut_text(shortcut: Shortcut) -> String {
    shortcut_text_with(shortcut, PRIMARY)
}

fn shortcut_text_with((mods, key): Shortcut, primary: &str) -> String {
    let mut s = String::new();
    if mods.command {
        s.push_str(primary);
        s.push('+');
    }
    if mods.ctrl {
        s.push_str("Ctrl+");
    }
    if mods.alt {
        s.push_str("Alt+");
    }
    if mods.shift {
        s.push_str("Shift+");
    }
    s.push_str(match key {
        Key::Delete => "Del",
        Key::Escape => "Esc",
        Key::Minus => "-",
        Key::Plus | Key::Equals | Key::Comma | Key::Questionmark => key.symbol_or_name(),
        _ => key.name(),
    });
    s
}

impl Command {
    /// The first direct key, for menus and tooltips.
    pub fn direct_text(&self) -> Option<String> {
        self.direct.first().map(|&s| shortcut_text(s))
    }

    /// Menu letter and key, e.g. "E M".
    pub fn sequence_text(&self, menu: Menu) -> Option<String> {
        self.menu_key
            .map(|k| format!("{} {}", menu.key().name(), shortcut_text(k)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique() {
        let mut direct: Vec<Shortcut> = all().flat_map(|c| c.direct).copied().collect();
        direct.extend(Menu::ALL.map(|m| (NONE, m.key())));
        direct.extend(Menu::ALL.map(|m| (Modifiers::ALT, m.key())));
        for (i, a) in direct.iter().enumerate() {
            assert!(!direct[i + 1..].contains(a), "{a:?} is used twice");
        }
        for menu in Menu::ALL {
            assert!(menu.title().starts_with(menu.key().name()));
            for c in menu.commands() {
                let (m, k) = c.menu_key.unwrap();
                assert_eq!(in_menu(menu, m, k), Some(c.cmd));
            }
        }
    }

    #[test]
    fn readme_lists_all_keys() {
        let readme = include_str!("../README.md");
        let rows: Vec<&str> = readme.lines().filter(|l| l.starts_with("| ")).collect();
        for s in SECTIONS {
            for c in s.commands {
                let mut keys: Vec<String> = c
                    .direct
                    .iter()
                    .map(|&d| format!("`{}`", shortcut_text_with(d, "Ctrl")))
                    .collect();
                if let (Some(menu), Some(k)) = (s.menu, c.menu_key) {
                    keys.push(format!(
                        "`{}` `{}`",
                        menu.key().name(),
                        shortcut_text_with(k, "Ctrl")
                    ));
                }
                assert!(
                    rows.iter().any(|r| keys.iter().all(|k| r.contains(k))),
                    "README has no row with {keys:?} ({})",
                    c.label
                );
            }
        }
    }
}
