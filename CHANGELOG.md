# Change Log

The section for a version is used as the notes of its GitHub release. Add one
before tagging; the release fails if it is missing. Append ` (pre-release)` to
the heading to mark the GitHub release as a pre-release.

## [0.13.2]
First published release.
- Geeqie-style layout: folder tree with tiny folder thumbnails, virtualized thumbnail grid, and an image area with single and stream modes.
- Formats: JPEG (libjpeg-turbo with DCT scaling), PNG, WebP, AVIF, animated GIF, BMP and TIFF, with EXIF orientation.
- Built for huge directories (1M+ files): raw `getdents64` scanning without per-file `stat`, background decoding that only works on what ends up on screen.
- Sort by name (natural order) or modification date, ascending or descending; recursive mode includes all subfolders.
- Zoom modes (fit, fit enlarge, fit width, 100 %), touchpad pinch zoom on X11 and Wayland, fullscreen.
- File operations on the selection or current file: trash, permanent delete, move and copy to folder (never overwrite, keep timestamps), batch rename with a template, drag thumbnails onto tree folders, and undo of the last operation.
- Thumbnails shared with other apps via the freedesktop thumbnail cache.
- Status bar with file count and total size, keyboard shortcut overview (`?`), persistent settings.
