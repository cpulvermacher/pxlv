# pxlv

A fast image viewer for directory trees with support for JPEG, PNG, WebP, AVIF,
animated GIF, BMP, TIFF and EXIF orientation info. It runs on Linux (Wayland
and X11) and macOS, and is written in Rust with winit and wgpu.

![pxlv in recursive mode](docs/screenshot.png)

Layout is Geeqie-style: a folder tree and a thumbnail grid on the left, and the
image on the right, using the full window height. The image area shows either a single image or a scrollable
stream of images. Folders in the tree show a tiny thumbnail of an image they
contain (some image directly in the folder, found without a full scan).

Files and folders can be sorted by name (natural order) or by modification
date, ascending or descending. The order applies to the grid, the folder tree,
and the folder order in recursive mode.

File operations: move to trash (freedesktop trash, restorable from file
manager), delete permanently (with confirmation), and move to another folder
(dialog with recent destinations, or drag thumbnails onto a folder in the
tree). Folders can be renamed from the tree. Operations work on the selected files, or on the current file if nothing is
selected or in fullscreen.

On macOS, Ctrl in the key bindings below is Cmd (except Ctrl+Space), trashed files go to the
Finder trash (undo with Cmd+Z, but not "Put Back" in Finder), and thumbnails
are cached in `~/Library/Caches/pxlv/thumbnails` unless `$XDG_CACHE_HOME` is
set.

## Keys

Commands are grouped in five menus: **F**ile, **E**dit, **V**iew, **S**ort and **G**o.
Press the underlined letter (with or without Alt), then the key shown next to the entry; for example,
`E` `M` moves files. The menus also work with the mouse, and in fullscreen they
open over the image. Esc or any key that isn't listed closes a menu. Common
commands also have a direct key.

| Menu | Direct | Action |
| --- | --- | --- |
| `F` `S` | `Ctrl+,` | settings (light / dark theme, thumbnail size, scroll speed, thumbnail preview while an image loads) |
| `F` `H` | `?` | show the keys the menus don't list (with the version; `pxlv --version` on the command line) |
| `F` `R` | `F5` | rescan |
| `F` `Q` | `Ctrl+Q` | quit |
| `E` `U` | `Ctrl+Z` | undo the last move, copy (copies go to the trash), trash or rename |
| `E` `O` | | open up to 20 files with another application (`1`–`9` or Enter to pick; changed files are reloaded when you return) |
| `E` `M` | | move to folder… (Tab completes folder names; creates the folder if it's missing) |
| `E` `C` | | copy to folder… (same dialog; never overwrites, keeps timestamps) |
| `E` `R` | | rename; with several files selected, a template where `{name}` is each current name without extension and `{ext}` its extension (with the dot), e.g. `holiday_{name}{ext}` |
| `E` `F` | | rename the current folder (other folders: right-click in the tree) |
| `E` `T` | `Del` | move to trash |
| `E` `D` | `Shift+Del` | delete permanently (asks first) |
| `E` `A` | `Ctrl+A` | select all |
| `V` `S` | | stream mode (Space / Shift+Space step image by image) |
| `V` `R` | | recursive mode (grid and viewer include all subfolders) |
| `V` `H` | | hidden files and folders |
| `V` `I` | | info overlay: name, dimensions, size and date on the image |
| `V` `F` | `Enter`, `F11` | fullscreen (also double-click a thumbnail); Esc to leave |
| `S` `N` | | sort by name |
| `S` `D` | | sort by date modified |
| `S` `A` | | ascending |
| `S` `Z` | | descending |
| `G` `U` | `Alt+Left` | up to parent folder |
| `G` `P` | `Alt+Up` | previous folder in the tree |
| `G` `N` | `Alt+Down` | next folder in the tree |
| `G` `R` | | recent folders (those that contained images; also ▾ next to the path) |
| `G` `L` | `Ctrl+L` | location: type a path (Tab completes folder names, `~` is your home folder) |

| Key | Action |
| --- | --- |
| Right / Space / F2 | next image |
| Left / Backspace / F1 | previous image |
| Click / right-click on the image | next / previous image (single mode) |
| Up / Down, PgUp / PgDn | move by grid row / page (single mode) |
| Home / End | first / last image |
| `Tab` | switch between the images and the folder tree (arrows move, expand and collapse, Enter opens, Esc returns) |
| Mouse wheel over image | next / previous (single mode), scroll (stream) |
| `Z` | fit to window (never above 100 %); press again to also enlarge small images, again to go back |
| `1` | 100 % |
| `W` | fit to width; wheel / Space scroll through tall images before moving to the next |
| `+`, `=` | zoom in, also in stream mode (or Ctrl+wheel, touchpad pinch; drag to pan) |
| `-` | zoom out |
| `Ctrl++`, `Ctrl+-`, `Ctrl+0` | interface size: larger, smaller, reset |
| Ctrl+click, Shift+click | select multiple files / a range |
| Shift+arrows / PgUp / PgDn / Home / End | extend the selection from the anchor |
| Ctrl+arrows | move without changing the selection |
| `Ctrl+Space` | select / unselect the current file |
| `Esc` | close the menu, leave fullscreen, or clear the selection |
| Drag thumbnails onto a tree folder | move there |
| Right-click in grid | Edit menu |

## File operations

- Moves never overwrite: same-filesystem moves use
  `renameat2(RENAME_NOREPLACE)`. Cross-filesystem moves copy with `create_new`,
  preserve permissions and timestamps (so date order is unchanged), fsync,
  check the size, and only then delete the source. Conflicts are reported and
  the source is left in place.
- Folder renames never overwrite either. Thumbnails of the files inside are
  not moved along and get regenerated.
- Operations run in the background with progress and a Cancel button. The
  listing is updated in place rather than rescanned, so this stays fast in huge
  directories (20k files move in about 0.5 s and trash in about 2 s).

## Performance design

- **Scanning**: raw `getdents64` with a 1 MiB buffer. No `stat` calls, because
  `d_type` gives the file type; only symlinks and `DT_UNKNOWN` entries are
  stat'ed. Names go into a single byte arena, 24 bytes plus the name per
  file. Natural sort runs in parallel with rayon. Recursive scans walk
  directories in parallel. 1M files are listed and sorted in about 0.4 s
  (`ls` takes 1.1 s). Sorting by date adds one `fstatat` per file, run in
  parallel against the open directory fd: about 0.7 s for 1M files.
- **Grid**: fully virtualized. The scroll position is a fractional row index
  (f64), not an f32 pixel offset, so precision holds for any number of rows.
  UI time is about 0.15 ms per frame regardless of directory size.
- **Thumbnail pipeline**: a worker pool at nice +10 with a replaceable priority
  queue. Visible items come first, then a page of prefetch. Queued work for
  items scrolled past is dropped, so dragging the scrollbar across many
  files only decodes where you stop. JPEGs are decoded with zune-jpeg DCT
  scaling (1/2, 1/4 or 1/8), then Lanczos-resized with SIMD.
- **Full images**: two loader threads decode the current image and preload
  its neighbours (next, previous and the one after next; in stream mode the
  visible images, two below and one above) at the size they are shown at.
  Full resolution follows after a moment or when zooming in. GPU memory has a
  1 GiB LRU budget. With Preview on, the thumbnail is shown as a preview while
  the full image decodes.


Debug: `PXLV_DEBUG=1` shows UI frame times and the scan time in the status bar.
`pxlv --bench-scan DIR [-r] [-d]` and `pxlv --bench-thumbs DIR [N]` are
headless benchmarks.

## Build

Requires Rust 1.95 or newer and `libdav1d` (AVIF). On Debian/Ubuntu:

    sudo apt install gcc pkg-config libdav1d-dev
    cargo build --release
    ./target/release/pxlv [DIR | FILE]

With the same dependencies installed, the latest release can also be built and
installed from crates.io:

    cargo install pxlv --locked

Release downloads for macOS (Apple Silicon) contain `pxlv.app`; it is not
notarized, so remove the quarantine flag after a browser download
(`xattr -dr com.apple.quarantine pxlv.app`). To build, with Homebrew:

    brew install dav1d pkgconf
    cargo build --release

