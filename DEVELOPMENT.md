# Developing qicasa

How to set up a machine to build and run qicasa from source.

## Prerequisites

- Rust 1.89+ with `cargo`, either from [rustup](https://rustup.rs/) or your
  distro's packages. Don't mix the two: a distro `rustc` next to a rustup
  `cargo` gives mismatched versions on `PATH`.
- A C/C++ toolchain plus `cmake` and `nasm`: the `turbojpeg` crate builds
  libjpeg-turbo from source
- Linux: `dbus` headers for the keyring crate and the file picker,
  `fontconfig` headers for system fonts, and ALSA headers for video sound
  (the `cpal` crate)
- macOS: the Xcode command line tools and `cmake` (Homebrew). `nasm` is not
  needed on Apple Silicon, where libjpeg-turbo uses NEON instead. The release
  workflow builds on Apple Silicon and on Intel; nobody has run the app on a
  Mac yet
- Windows: the app is developed on Linux; Windows builds come from the release
  workflow

Fedora:

```bash
sudo dnf install cargo rust gcc-c++ cmake nasm \
  dbus-devel fontconfig-devel alsa-lib-devel
```

Debian/Ubuntu:

```bash
sudo apt install build-essential cmake nasm pkg-config \
  libdbus-1-dev libfontconfig1-dev libasound2-dev
```

(Install Rust from rustup on Debian/Ubuntu; the distro version is often too
old.)

## Install

```bash
# Download the two ONNX face models into core/models/
./scripts/fetch-models.sh

# Download Microsoft's official ONNX Runtime library (Linux, Windows and Intel
# Macs) into third_party/onnxruntime/
./scripts/fetch-onnxruntime.sh

# Optional for a dev build, required for one you hand to anyone: the GeoNames
# tables behind offline place names. build.rs compiles them
# into the binary, so this is a build-time step, never a user-facing one; a
# build made without them has no place names and no way to add them later.
./scripts/fetch-geonames.sh
```

The face models are gitignored and embedded into the binary
with `include_bytes!`, so the Rust build fails without them. `build.rs` stops
with `missing models/...: run scripts/fetch-models.sh` if they are absent.
The script is idempotent and re-fetches only a file whose checksum is wrong.

On Linux and Windows the face engine loads ONNX Runtime at run time rather
than linking it in: the prebuilt static library needs a 2013-or-newer CPU
(AVX2), and Microsoft's official build doesn't. `cargo run` and `cargo test`
find it in `third_party/onnxruntime/` (`.cargo/config.toml` sets
`QICASA_ORT_DIR`); without it the app runs, but face detection is off.
`ORT_DYLIB_PATH` overrides both with a full path to the library.

The first build compiles every crate (including bundled SQLite and
libjpeg-turbo) and takes several minutes; later builds are incremental.

## Run (development)

```bash
cargo run -p qicasa --release
```

A plain `cargo run -p qicasa` also works: the workspace's `[profile.dev]`
overrides keep it usable. `QICASA_DATA_DIR` and `QICASA_CACHE_DIR` override
where the library is kept.

A full release build can use several GB of memory. On a small machine set
`CARGO_BUILD_JOBS=2`.

## Install the app

```bash
scripts/install.sh --dry-run   # print what it would do
scripts/install.sh
```

Builds `qicasa` in release mode (`CARGO_BUILD_JOBS=4`, refuses under
4 GB of free memory), copies it and ONNX Runtime to `~/.local/lib/qicasa`
with a link in `~/.local/bin`, and installs the icons and
`net.higheraims.qicasa.desktop` under `~/.local/share`. The desktop file
in `packaging/` is a template: `Exec=@BIN@` is filled in at install time, so
no machine-specific path is committed. `--no-build` reuses the existing
release binary.

## Windows package

On a Windows machine with Rust (MSVC target), Visual Studio Build Tools and
Inno Setup 6, run `scripts\package-windows.ps1` (`-SkipBuild` reuses the
existing build). It writes a zip and a setup exe to `dist\`.

## macOS package

On a Mac, `scripts/package-macos.sh` builds `qicasa.app` and zips it into
`dist/qicasa-<version>-macos-<arch>.zip` (`--no-build` reuses the existing
release build). It needs the models and GeoNames tables. On Apple Silicon
ONNX Runtime is linked into the binary, so `fetch-onnxruntime.sh` is not
needed. On Intel it is not: Microsoft's last Intel Mac build of ONNX Runtime is
1.23.2, so `fetch-onnxruntime.sh` downloads that one, the app loads it at run
time from `Contents/Frameworks/`, and the Intel app needs macOS 13.4 or later.
The app is signed ad hoc and not notarized, so a downloaded copy needs
`xattr -dr com.apple.quarantine qicasa.app` before macOS will open it.

## Linux packages

`scripts/package-linux.sh rpm` or `scripts/package-linux.sh deb` builds a
package for the system it runs on into `dist/` (`--no-build` reuses the
existing release build). Build each package on the release it is for: the
binary needs that release's glibc or newer. It needs `rpm-build` or
`dpkg-deb`, and the models, GeoNames tables and ONNX Runtime fetched as
above. On a `v*` tag, `.github/workflows/release.yml` builds the Windows zip and
installer, the Fedora 44 and 45 rpms, the Ubuntu 24.04 deb and the macOS apps
for Apple Silicon and Intel.

## Releases

Record each change that people using the app would notice under
`## Unreleased` in `CHANGELOG.md`, in the commit that makes it.
`scripts/release.sh vX.Y.Z` refuses to run while that section is empty and
prints the commits since the last release to write it from. It renames the
section to `## X.Y.Z - <date>` in the version bump commit. The release
workflow uses that section, followed by the download notes, as the GitHub
release text. To correct the notes after a release, edit the release on
GitHub, or fix `CHANGELOG.md` and re-run the workflow for the tag.

## Verify Rust backend (no GUI needed)

```bash
cargo check --workspace
```

This is also the quickest way to surface a missing system library on a new
machine.

`cargo test` (the full run, not `cargo test --lib`) is the gate, because
`core/tests/pipeline.rs` is an integration test that only the full run compiles.
`./scripts/check-core-boundary.sh` is the other gate: it fails if
`qicasa-core` picks up a UI crate (egui, eframe, winit and the like), which
would mean front-end code leaking into the backend.

`cargo clippy --workspace --all-targets` should also be clean. Some distros
package clippy separately (Fedora: `sudo dnf install clippy`).

## Troubleshooting

| Error | Fix |
|---|---|
| `failed to run 'cargo metadata' ... No such file or directory` | `cargo` isn't installed or isn't on `PATH`. Fedora's `rust` package doesn't include it; install `cargo` too. |
| `turbojpeg-sys`: `failed to find tool "c++"` | Install a C++ compiler (`gcc-c++` / `build-essential`), plus `cmake` and `nasm`. |
| `alsa-sys`: the system library `alsa` was not found | Install the ALSA headers (`alsa-lib-devel` / `libasound2-dev`). |
| `build.rs` panics: `missing models/face_detection_yunet_2023mar.onnx` | Run `./scripts/fetch-models.sh`. |
| `face engine` error: `no .../third_party/onnxruntime/...` | Run `./scripts/fetch-onnxruntime.sh`. |

A failed build keeps everything that already compiled in `target/`,
so after fixing the cause, rerunning resumes from roughly where it stopped.

## Project layout

```
Cargo.toml          virtual workspace manifest
core/               qicasa-core: UI-agnostic backend
  models/           ONNX face models (fetched, not committed)
egui/               the qicasa app: native egui front end, binary `qicasa`
icons/              app icons, embedded and installed by scripts/install.sh
packaging/          desktop file template
scripts/            Dev helpers (fetch-models.sh, install.sh, bench.sh)
```

## Things worth knowing

- **Schema changes recreate the library database.** Folder roots are kept and
  everything else is rescanned on the next launch. Sidecars (`.qicasa.json`)
  hold everything the user made, so nothing is lost.
- **Optional data**: `scripts/fetch-geonames.sh` (offline place names; the
  build embeds an empty table without it, so run it before any build meant
  for others; the places test skips itself on an empty table). Fonts for the
  Text tool are committed under `core/fonts/` (Liberation Sans, SIL OFL).
- **Outward identity**: the OSM tile User-Agent is built from
  `Cargo.toml`'s `version` and `authors` at compile time (`places.rs`);
  keep `authors` a reachable contact.
