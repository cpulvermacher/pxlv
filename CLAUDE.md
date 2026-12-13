# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

pxlv: a Linux and macOS image viewer (Rust, eframe/egui on winit + wgpu, X11, Wayland, macOS on Apple Silicon) similar to geeqie with a focus on performance and image format support. See README.md for layout, user-facing features and key bindings.

**Performance with huge directories (1M+ files in one dir) is the top priority.** Every change should keep per-frame UI cost independent of directory size and avoid per-file syscalls/allocations on the hot path.

## Commands

System deps: see Build in README.md (libjpeg-turbo 3.x is built from source because distro 2.x is too old for the `turbojpeg` crate). Running the GUI additionally needs `libxkbcommon-x11-0` on X11.

```sh
cargo build --release
cargo test                                 # unit tests (dependencies are optimized even in dev, so decoders are fast)
cargo test scan::tests::date               # single test by name filter
cargo test app::tests                      # UI tests (egui_kittest, no window needed)
cargo test --test cli                      # smoke tests of the built binary
cargo clippy --release                     # expected to be warning-free
cargo audit                                # RustSec advisories for Cargo.lock (also a CI job, weekly too)
./target/release/pxlv [DIR | FILE]
PXLV_DEBUG=1 ./target/release/pxlv DIR   # shows UI frame times and scan time in status bar
./target/release/pxlv --bench-scan DIR [-r] [-d]   # headless scan benchmark (-r recursive, -d date sort)
./target/release/pxlv --bench-thumbs DIR [N]       # headless thumbnail generation benchmark
```

Tests: unit tests live next to the code. `src/app/tests.rs` drives the whole `App` with `egui_kittest` (key presses, clicks on labelled buttons) on a generated temp directory, with real background scans, decoding and file ops (`wait` steps frames until a condition holds). `App::build` constructs the app without eframe (`App::new` adds the gesture listener and real thumbnail cache); tests pass `ThumbCache::with_base` so the real cache is never touched. kittest also checks that widgets have accessible names. `tests/cli.rs` runs the binary's headless modes with `XDG_CACHE_HOME` pointed at a temp dir. Add a UI test for new keys, dialogs, or file-op flows.

Headless GUI testing (no display available): `Xvfb :99 &`, `DISPLAY=:99`, drive with `xdotool` (call `xdotool windowfocus --sync <wid>` first, otherwise key events are not delivered), screenshot with `import -window root`. Set `XDG_CACHE_HOME` / `XDG_DATA_HOME` to scratch dirs so tests don't touch the real thumbnail cache or trash.

macOS: platform code is behind `cfg(target_os = ...)`: `scan::DirFd::read_while` (`readdir` instead of `getdents64`), `fileops::renameat_excl` (`renameatx_np(RENAME_EXCL)`, also used by `rename_dir`), `fileops::trash_file`/`untrash_all` (NSFileManager; the undo record keeps the trashed path and undo renames it back), `pool::lower_priority` (utility QoS), `thumbs::cache_base`. `gestures.rs` is Linux-only (winit reports pinch on macOS). CI checks both (`check-macos`, macos-15); release builds `pxlv.app` with a static libdav1d (`.github/workflows/build-dav1d.sh`: pinned release tarball, sha256-checked, meson/ninja; `dav1d-update.yml` opens an issue weekly when a newer release exists), ad-hoc signed, not notarized. Clippy for macOS can be checked from Linux: `rustup target add aarch64-apple-darwin`, then `TURBOJPEG_SOURCE=explicit TURBOJPEG_LIB_DIR=/tmp TURBOJPEG_INCLUDE_DIR=/tmp SYSTEM_DEPS_DAV1D_NO_PKG_CONFIG=1 SYSTEM_DEPS_DAV1D_LIB=dav1d cargo clippy --target aarch64-apple-darwin --all-targets`.

## Architecture

Data flow: `scan` produces an immutable `Listing` → `App` holds it as `Arc<Listing>` → `grid`/`viewer` render by index → `store` turns indices into textures via background `pool`s → file ops in `fileops` produce a new `Listing` via `Listing::retain` (no rescan).

- **`scan.rs`** — `DirFd` wraps raw `getdents64` (1 MiB buffer); file type comes from `d_type`, `fstatat` only for symlinks/`DT_UNKNOWN`, and for mtimes only when sorting by date. `Listing` is a compact arena: one shared `Arc<Vec<u8>>` of names + 24-byte `Entry` per file (dir index, name span, mtime). Entries of one directory are contiguous and dirs are numbered in display order (`find` relies on this). Directory order is hierarchical: siblings sorted by `Sort`, parent before children; the same `Sort::cmp` is used for files, recursive dir order, and the tree (`list_subdirs`). `ScanJob` runs on its own thread and is cancelled on drop. Recursive scans follow symlinked directories but skip any directory already scanned (by device + inode, one `fstat` per directory), so symlink loops terminate and a folder reached by two paths is listed once (by whichever path is scanned first).
- **`grid.rs`** — fully virtualized grid with its own scrollbar. Scroll position is an f64 *row index*, not an f32 pixel offset (f32 loses precision at millions of rows) — don't replace it with `egui::ScrollArea`. Returns visible range + thumbnail request order (visible, then prefetch).
- **`pool.rs`** — worker pool with a *replaceable* queue: `set_jobs` drops all pending work, so fast scrolling only decodes what ends up on screen. Jobs keyed by `u64`; in-flight keys aren't re-queued.
- **`store.rs`** — `ThumbStore` (nice +10 workers, LRU of textures) and `FullStore` (2 workers, mip pyramid per image because egui-wgpu has no mipmaps, 1 GiB LRU budget). Keyed by `key_for` = hash of full path, so caches survive listing changes. Uploads are budgeted per frame. Requests are skipped when the signature (listing id, visible range) is unchanged.
- **`decode.rs`** — JPEG via turbojpeg with DCT scaling (1/2–1/8) for thumbnails, everything else via the `image` crate (AVIF through dav1d). EXIF orientation applied on both paths; resize with `fast_image_resize`. Animated GIFs: `decode_full` also returns all composited frames with delays (capped at 256 MiB; thumbnails use the first frame); `Full::frame_at` picks the frame by time and the viewer schedules a repaint for the next one.
- **`thumbs.rs`** — freedesktop thumbnail cache in `$XDG_CACHE_HOME/thumbnails/<flavor>/<md5(uri)>.png`, shared with other apps. `file_uri` must match GLib's `g_filename_to_uri` byte-for-byte (a test checks all 255 byte values against GLib output) or hashes won't match other apps. Writes are atomic (temp + rename), mode 0600, with `Thumb::URI/MTime/Size`. `relocate` rewrites thumbnails with the new URI on move; `remove` on delete. Staleness is intentionally not checked.
- **`fileops.rs`** — trash (`trash` crate, freedesktop), permanent delete, move, copy (`OpKind::Copy`, same dialog as move via `Dialog::Move { copy }`; never overwrites, keeps mode/timestamps), rename. Moves must never overwrite and must preserve mode/timestamps (date sort depends on it), also in the cross-fs copy fallback; the exact sequence is under File operations in README.md. Renames (`OpKind::Rename`, same directory) also never overwrite; names taken by other files of the same batch (swaps, shifted numbering) go through a temporary name, direct renames run first. After a rename the app rescans (names and sort order changed) and re-marks the renamed files. Runs on a thread; returns processed listing indices, plus (original, current) paths for undo. Undo (Ctrl+Z, last move/copy/trash/rename only, `App::undo`; undoing a copy trashes the copies via `OpKind::UndoCopy`): `OpKind::Restore` moves files back (same-directory sets go through `rename_all`, so swaps work), `OpKind::Untrash` restores the newest trash entry per original path; neither overwrites. Permanent delete clears the undo record. Folder renames (`OpKind::RenameDir`, from the tree's context menu or Ctrl+Shift+R for the current folder) use `renameat2` relative to an `O_PATH` fd of the parent; `App::dir_renamed` then remaps the current folder, listing selection, tree and remembered folders; thumbnails of contained files are not relocated.
- **`app.rs`** — glue: toolbar/status/panels, keyboard handling, selection (`marks.rs` bitset; ops act on marks, else the cursor), dialogs (`egui::Modal`), drag-and-drop (`DragFiles` payload from grid to `tree.rs` rows). After an op, `apply_op` removes done indices with `Listing::retain` and re-indexes cursor/marks; it falls back to a rescan if the listing changed meanwhile or the move target is inside the current view. App keys are ignored while a dialog, popup, or text field has focus. Ctrl+C arrives from egui-winit as `Event::Copy`, not a key event (handled in `handle_keys`).
- **`sizes.rs`** — file sizes for the status bar (`2 / 1,234 (4.1 GiB total)`, current file's size). The scan never stats, so `SizeJob` counts on a background thread after each scan (`fstatat` per name, one dir fd per run of entries, rayon chunks; running total shown with "…"; cancelled on drop). Per-file sizes are kept so `apply_op` adjusts them with `Sizes::retain` instead of recounting. Binary units (`fmt_size`).
- **`tree.rs`** — lazily loaded folder tree; children listed on rayon, rows virtualized; re-lists reuse existing nodes by path to keep expansion state (`set_sort`, `refresh`). Visible rows show a tiny folder thumbnail before the name, in a fixed slot so names stay aligned (`DirThumbs`: one nice +10 worker, `scan::first_image` stops at the first image `getdents` returns — not sort order — or after 100k entries; thumbnail from the shared cache, scaled to 32 px; cleared on F5).
- **`gestures.rs`** — touchpad pinch-zoom; winit 0.30 has no pinch gestures on Linux. A background thread listens itself: X11 via a second x11rb connection selecting XInput 2.4 `GesturePinch*` on our window; Wayland by sharing winit's `wl_display` (`Backend::from_foreign_display`) with its own queue, `wl_pointer` (position) and `zwp_pointer_gestures_v1`. The app takes the accumulated scale + position each frame (`Pinch::take`) and the viewer applies it like Ctrl+wheel zoom (single mode). Silently inactive without server support (`PXLV_DEBUG=1` prints why). On exit winit disconnects its `wl_display` and our dispatch fails; the thread then leaks its proxies (`mem::forget`) instead of destroying them, which would segfault in libwayland.
- **`help.rs`** — shortcut list shown with `?` (`Dialog::Help`). Keep it in sync with the README Keys table when adding or changing keys.
- **`viewer.rs`** — single mode and stream mode (position is anchor index + offset). Until the full image is decoded, stream mode shows a placeholder (single mode: the previous image), or the upscaled thumbnail with the Preview setting on.

## Conventions

- CI and releases build with current `stable` Rust; `rust-version` in Cargo.toml is the minimum the dependencies need, mainly egui.
- Releases: pushing a version tag (`1.2.3` or `v1.2.3`, must match Cargo.toml) runs `release.yml`, which publishes the .deb and tarball with the matching `## [x.y.z]` section of CHANGELOG.md as release notes (fails if missing; ` (pre-release)` after the heading marks a pre-release). Add user-facing changes to CHANGELOG.md as you make them.
- egui/eframe 0.37 API: `eframe::App::ui` (not `update`), `egui::Panel::left/top/...` (`show(ui)`, also when nested), `Ui::scope_id`, `Id::unique` (`Id::new` is deprecated), `Context::egui_wants_keyboard_input`, `global_style`, `content_rect`.
- Fonts: eframe's `system_fonts` feature loads system fonts on demand for characters the bundled fonts lack (CJK, Hangul, Indic, emoji, ...); fontconfig is dlopened at runtime, so no build dependency. egui 0.37 shapes text (bidi, Arabic joining).
- Settings persist via eframe storage in `$XDG_DATA_HOME/pxlv/app.ron`: window geometry and egui memory (panel sizes) by eframe, app options via `App::settings` / the `Settings` struct (`#[serde(default)]`, so adding fields stays backward compatible). Saved on exit and every 30 s (only on a repaint).
- Paths in a `Listing` are absolute (`App::navigate` makes them so); thumbnail URIs depend on that.
- Not yet implemented (from discussions): live directory watching, multi-level undo/redo, animated WebP, HEIC/JXL, EXIF-date sorting.
