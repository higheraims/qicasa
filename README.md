<h1 align="center">qicasa</h1>

<p align="center">
<img alt="qicasa icon" src="icons/128x128@2x.png" width="256" height="256">
</p>

<p align="center">
<a href="LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg?style=flat-square"></a>
<img alt="Written in Rust" src="https://img.shields.io/badge/rust-1.89%2B-orange.svg?logo=rust&style=flat-square">
<img alt="egui 0.37" src="https://img.shields.io/badge/egui-0.37-6E4AFF.svg?style=flat-square">
<img alt="Platform: Linux | Windows | macOS" src="https://img.shields.io/badge/platform-linux%20%7C%20windows%20%7C%20macos-lightgrey.svg?style=flat-square">
</p>

A classic local photo manager built in Rust. Browse your photo folders as they are 
on disk, find people and places, edit without touching the originals, 
and sync albums to Immich.

## Why qicasa

qicasa is for people who keep their photos as ordinary folders and want a
desktop manager that respects that. It reads your library in place, keeps its
own index in a local database, and doesn't need a cloud account. It is a photo
manager you already know how to use, with a folder tree, a fast thumbnail grid, 
quick edits, and albums.

## Features

- **Browse folders as they are.** The folder tree mirrors the disk. A file
  watcher picks up changes, and thumbnails are cached for a fast grid.
- **Browse by date.** The Date view gathers photos from every folder under the
  day or month they were taken. Photos with no date are listed separately.
- **Non-destructive by design.** Originals are never written. Edits, tags and
  other changes are kept in a sidecar, and any metadata already embedded in
  your files (EXIF, IPTC) is left intact. The sidecar wins where the two
  differ and is the only layer that can be removed.
- **People.** Faces are detected and matched on your machine with local models, 
  then grouped so you can name them. Everything stays local, not sent to the cloud.
- **Places.** Geotagged photos get place names from an offline GeoNames table
  compiled into the binary, so no lookups are made for names.
- **Edit.** Tone adjustments, auto-light, straightening, cropping and text
  overlays, all applied without altering the original file.
- **Albums and export.** Build albums, export photos, and make contact sheets.
- **Immich sync.** Sync albums to an Immich server. Credentials are stored in
  the system keyring.
- **Formats.** JPEG, HEIC/HEIF and RAW previews.
- **Videos (optional).** Turn on Settings > Videos > Include videos and .mp4,
  .mov, .avi, .mkv and .m4v files show in the grid with a play symbol and
  their length, sort by the date they were recorded, and play with sound in
  the viewer and in slideshows. Trimming keeps a start and end point beside
  the file without changing it. Off by default; while off, qicasa does not
  read video files at all. Needs ffmpeg, see below.
- **Picasa import.** Reads existing Picasa data, so your albums and face tags are
  not lost.

## Videos and ffmpeg

qicasa uses the `ffmpeg` and `ffprobe` programs for videos. They are not
bundled; install them yourself and make sure they are on your `PATH`:

- Fedora: `sudo dnf install ffmpeg-free`, or `ffmpeg` from RPM Fusion for
  wider codec support
- Debian/Ubuntu: `sudo apt install ffmpeg`
- macOS: `brew install ffmpeg`. qicasa also looks in Homebrew's and
  MacPorts' folders, which an app started from Finder does not have on its
  `PATH`
- Windows: `winget install Gyan.FFmpeg`

Settings > Videos shows whether they were found and whether your build
decodes H.264 and HEVC, the formats phones record in. To use a copy that is
not on `PATH`, set `QICASA_FFMPEG` and `QICASA_FFPROBE` to their full paths.

## Status

qicasa is under active development and is pre-1.0. Expect rough edges, and keep
backups of your photos as you should with any tool.

## Building from source

See [DEVELOPMENT.md](DEVELOPMENT.md) for prerequisites, setup, and how to run
and build the app.

## License

GPL-3.0-or-later — see [LICENSE](LICENSE). HEIC/HEIF decoding uses the AGPL-3.0 `heic`
crate and carries an HEVC patent caveat; see [NOTICE](NOTICE).
