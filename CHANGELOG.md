# Changelog

Changes that affect people using qicasa, newest first. Add an entry under
Unreleased with each change; `scripts/release.sh` turns that section into the
next version's entry, and the release workflow copies it to the GitHub release.

## Unreleased

## 0.2.1 - 2026-12-25

### Added
- macOS app for Apple Silicon (M1 and later).
- On macOS, Show in File Manager opens Finder, the Immich API key is kept in
  the Keychain, and the library and cache live under `~/Library`.
- Ctrl+4 starts a slideshow from an open photo, not only from the grid.

### Changed
- A slideshow fills the whole screen, hides the title bar and menus, and
  enlarges photos that are smaller than the screen. Ending it puts the window
  back as it was.
- The captions button on the slideshow bar is a filled bubble while captions
  are on and an outline while off. It is dimmed on a photo with no caption.
- View > Full Screen is checked while the window is full screen.

### Fixed
- A slideshow stalled on some photos until the mouse moved.
- The controls on the slideshow bar sat at two different heights.
- A full-screen window showed resize cursors at its edges.

## 0.2.0 - 2026-12-21

### Added
- Date view: photos from every folder, grouped under the day or month they
  were taken. Months run newest or oldest first, and Reverse Sort reverses
  the photos inside each month. Photos with no date are listed last, by
  folder.

### Changed
- Capture times are shown as the camera recorded them, not shifted to the
  computer's time zone. This changes folder dates and year dividers too.
- A folder with no dated photo has no date. It used to take a file's
  modified time.
- Folder View menu items that do nothing in the current view are disabled.

## 0.1.4 - 2026-12-11

No changes to the app. Fixes a Windows test that failed on short temporary
paths.

## 0.1.3 - 2026-12-11

No changes to the app. Fixes to the release build on GitHub.

## 0.1.2 - 2026-12-11

No changes to the app. Release packages are now built on GitHub.

## 0.1.1 - 2026-12-10

### Added
- Linux packages: .rpm for Fedora 44 and 45, .deb for Ubuntu 24.04.

### Changed
- Linux loads Microsoft's official ONNX Runtime at run time, as Windows
  does, so face detection no longer needs a CPU with AVX2.

## 0.1.0 - 2026-12-10

First public build, for Windows: a zip and an installer.
