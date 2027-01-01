# Change Log

## [0.19.6]
- Fix the image no longer updating while memory use keeps growing
- Fix outdated images and thumbnails after renaming files to names used before
- F5 also reloads images and thumbnails that changed, and files that were incomplete
- Faster jumps between large images (PNG, GIF, ...): loading of images no longer needed is stopped
- A crash in an image decoder no longer stops the loading of other images
- Limit memory for thumbnails; the largest thumbnail size is now 256 (was 384)
- Fullscreen: scrolling no longer brings back the hidden mouse pointer

## [0.19.5]
- Fix a failed copy or move deleting a file of the same name in the destination
- macOS: update bundled AVIF decoder (dav1d) to 1.6.0
- Wayland: fix occasional "Io error" messages on exit
- Update dependencies (egui 0.38)

## [0.19.4]
- Folder tree by keyboard: Tab switches between images and tree
- `Alt+Up` / `Alt+Down` open the previous / next folder in the tree; the parent folder is now `Alt+Left` (was `Alt+Up`)
- Fix opening an image by relative path (`pxlv image.jpg`)
- Show current file and folder in window title
- Shorter shortcuts dialog: mostly lists keys that the menus don't show, now including the interface size (`Ctrl++`, `Ctrl+-`, `Ctrl+0`)
- Hide mouse pointer in fullscreen after 1 s without movement
- Fix a crash on broken GIFs with a width or height of 0

## [0.19.3]
- Faster scrolling with touchpad (now also coasts on Wayland) and in the folder tree, with a scroll speed setting

## [0.19.2]
- Menus also open with Alt + the underlined letter
- Tab completion of folder names in the move and copy dialogs
- Stream mode: zoom like in single mode (`1`, `+`, `-`, Ctrl+wheel, pinch) and drag to pan
- "Hidden files" is no longer shown in the status bar
- Folders with huge or broken image files use much less memory; files over 512 MiB are not opened

## [0.19.1]
- Path field: Tab completion, `~`, and mistyped paths turn red
- In fullscreen, file operations only affect the image shown
- Rename current folder with `E` `F` (was `E` `Shift+R`)
- Less clutter in the info overlay and image context menu

## [0.19.0]
- Images use the full window height: menus, path and fit mode are above the folder tree, the status bar is below the thumbnails
- Info overlay (`V` `I`) with name, dimensions, size and date of the image, which are no longer in the status bar
- "Preview while loading" is only in the settings (was `V` `P`)
- Theme setting: Light or Dark, on macOS also System (default)
- Roomier dialogs with the primary button on the right

## [0.18.0] (pre-release)
- JPEGs are decoded with zune-jpeg (Rust) instead of libjpeg-turbo; building no longer needs CMake and NASM

## [0.17.0]
- Open with… (`E` `O`): open files in another application; edited files are reloaded when you return
- Clipboard support for input fields
- Faster switching between large images

## [0.16.1]
- File operations moved from Files to a new Edit menu (`E`), e.g. `E` `M` to move files
- File menu (`F`) with settings, shortcuts, rescan and quit; replaces the ⚙ and ? buttons
- Order menu is now Sort (`S`), with Ascending (`S` `A`) and Descending (`S` `Z`) instead of Reverse

## [0.16.0] (pre-release)
- Menu bar (Files, View, Order, Go) with two-key shortcuts, e.g. `F` `M` to move files; see `?`
- Changed keys: `F` opens the Files menu (fullscreen: Enter, F11); S, R, D, Ctrl+M, Ctrl+C, Ctrl+R and Ctrl+Shift+R moved into the menus
- New keys for hidden files, preview, reverse order, recent folders and the path field (Ctrl+L)
- macOS: Ctrl+Space (not Cmd+Space) selects the current file

## [0.15.0]
- macOS (Apple Silicon) support and release builds
- Case-only renames on case-insensitive filesystems
- Rename folders (Ctrl+Shift+R, or right-click in the folder tree)

## [0.14.1]
- Metadata changes for crates.io

## [0.14.0]
- First release
