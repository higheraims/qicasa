# Changelog

Changes that affect people using qicasa, newest first. Add an entry under
Unreleased with each change; `scripts/release.sh` turns that section into the
next version's entry, and the release workflow copies it to the GitHub release.

## Unreleased

## 0.3.1 - 2026-12-27

### Added
- Help > Check for Updates asks GitHub for the latest qicasa release and says
  whether it is newer than the one running. If it is, a button opens its
  download page. qicasa only checks when you pick the menu item.
- Help > About now shows the project's GitHub address.
- Trim a video in the viewer: Trim shows the whole clip with a handle at each
  end, Start here and End here (or I and O) set them to the frame on screen,
  and Save stores the trim beside the file the way photo edits are stored. The
  video file is not changed. A trimmed video plays only the part kept, in the
  viewer and in slideshows, its grid frame comes from the new start, and the
  info panel shows the trimmed length. Undo trim, or Undo All Edits, gives the
  whole clip back. Copy All Effects is greyed out for videos.
- Export writes a trimmed video as just the part kept, copied without
  re-encoding, so it is quick and loses no quality. A cut can only start on a
  keyframe, so the copy may start a little before the trim, usually by less
  than 2 seconds; the export summary says so. A video ffmpeg cannot cut is
  exported whole, and the summary says that too.

### Changed
- The search filters (Starred, Has location, dates and search text) now work
  the way Picasa's do: the folder view stays, each folder shows only the
  photos that match, and folders with no matches are left out of the grid and
  the folder list. Before, a search showed every match in one flat list with
  no folders.
- An older qicasa no longer wipes a library database written by a newer one.
  It stops with a message saying which file it is and what to do. Before,
  running an old and a new copy in turn rebuilt the library on every switch.

## 0.3.0 - 2026-12-27

### Added
- macOS app for Intel Macs, on macOS 13.4 or later (including macOS 26
  Tahoe). It uses an older ONNX Runtime than the other builds, since newer
  ones are not made for Intel Macs.
- Settings > Videos > Include videos. It is off by default, and while it is
  off qicasa does not list or open video files. Changing it rescans every
  folder.
- With Include videos on, a video shows in the grid as a frame from a second
  into the clip, with a play symbol over it and its length in the corner. Its
  date, size and map location come from the file, so it sorts with the photos
  taken alongside it and shows in Places. This needs ffmpeg and ffprobe
  installed (the README says how); Settings > Videos says whether they were
  found and whether they decode H.264 and HEVC. Rotate and Paste All
  Effects are greyed out for videos.
- Videos play in the viewer, with sound. Space or a click on the picture plays
  and pauses, the bar along the bottom seeks, and M mutes. The info panel shows
  a video's date, size and length in place of EXIF, and the edit tools are
  hidden for it.
- A slideshow plays each video to its end before moving on, whatever the
  display time. Pausing the show pauses the video.
- On macOS, qicasa finds ffmpeg installed with Homebrew or MacPorts even
  though an app started from Finder does not have those folders on its PATH.
- Export copies a video unchanged, and a contact sheet shows its frame.
- Folder and month headers count videos apart from photos, for example
  "68 photos, 5 videos".
- Settings > Immich > Import videos, also off by default. An import leaves an
  album's videos on the server and says how many it left, for example
  "3 imported, 0 skipped, 2 videos not imported".

### Changed
- Video files (.mp4, .mov, .avi, .mkv, .m4v) no longer show in the grid as
  "Unsupported format" cells unless Include videos is on.
- The first start after updating rebuilds the library index and rescans every
  folder. Stars, captions, tags, edits and albums are kept.
- A video's content hash is taken from its size and its first and last MiB,
  so a large video is never read in full.
- The Linux .deb package depends on libasound2 (ALSA), and the release
  builds install the ALSA headers, ready for video sound.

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
