#!/usr/bin/env bash
# scripts/package-linux.sh - build a .rpm or .deb of qicasa for the system this
# runs on, into dist/.
#
#   scripts/package-linux.sh rpm|deb [--no-build]
#
# Build each package on the release it is for: the binary needs the glibc it
# was built against or newer. Needs the face models (fetch-models.sh), the
# GeoNames tables (fetch-geonames.sh), ONNX Runtime (fetch-onnxruntime.sh),
# plus rpmbuild for rpm or dpkg-deb for deb, and binutils' strip.
#
# Layout: the binary and libonnxruntime.so.1 together in a private folder
# (/usr/lib64/qicasa on rpm, /usr/lib/qicasa on deb), /usr/bin/qicasa a link
# to the binary. The app loads ONNX Runtime from beside its resolved path.
set -euo pipefail

format="${1:-}"
build=1
[[ "${2:-}" == --no-build ]] && build=0
case "$format" in
  rpm) libdir=/usr/lib64/qicasa ;;
  deb) libdir=/usr/lib/qicasa ;;
  *) echo "usage: $0 rpm|deb [--no-build]" >&2; exit 2 ;;
esac

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"
app_id="net.higheraims.qicasa"
ort="$root/third_party/onnxruntime"

# Package metadata from Cargo.toml, so nothing here repeats it.
field() { sed -n "/^\[$2\]/,/^\[/s/^$3 = \(\[\)\{0,1\}\"\([^\"]*\)\".*/\2/p" "$1" | head -1; }
version="$(field "$root/Cargo.toml" workspace.package version)"
maintainer="$(field "$root/Cargo.toml" workspace.package authors)"
summary="$(field "$root/egui/Cargo.toml" package description)"
[[ -n "$version" && -n "$maintainer" && -n "$summary" ]] || { echo "cannot read Cargo.toml metadata" >&2; exit 1; }

[[ -f "$ort/libonnxruntime.so.1" ]] || { echo "no $ort/libonnxruntime.so.1: run scripts/fetch-onnxruntime.sh" >&2; exit 1; }
[[ -f "$root/core/data/cities1000.txt" ]] || { echo "no GeoNames tables: run scripts/fetch-geonames.sh" >&2; exit 1; }

if [[ "$build" == 1 ]]; then
  (cd "$root" && cargo build --release --locked -p qicasa)
fi
bin="$target/release/qicasa"
[[ -x "$bin" ]] || { echo "no release binary at $bin" >&2; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
stage="$work/root"
docdir="$stage/usr/share/doc/qicasa"

install -d "$stage$libdir" "$stage/usr/bin" "$stage/usr/share/applications" "$docdir/onnxruntime"
install -m 755 "$bin" "$stage$libdir/qicasa"
strip "$stage$libdir/qicasa"
install -m 755 "$ort/libonnxruntime.so.1" "$stage$libdir/"
ln -s "../${libdir#/usr/}/qicasa" "$stage/usr/bin/qicasa"
sed "s|@BIN@|qicasa|" "$root/packaging/$app_id.desktop" >"$stage/usr/share/applications/$app_id.desktop"
chmod 644 "$stage/usr/share/applications/$app_id.desktop"
for entry in "32x32.png 32x32" "128x128.png 128x128" "128x128@2x.png 256x256" "icon.png 512x512"; do
  read -r src size <<<"$entry"
  install -D -m 644 "$root/icons/$src" "$stage/usr/share/icons/hicolor/$size/apps/$app_id.png"
done
install -D -m 644 "$root/icons/qicasa.svg" "$stage/usr/share/icons/hicolor/scalable/apps/$app_id.svg"
install -m 644 "$root/LICENSE" "$root/NOTICE" "$root/README.md" "$docdir/"
install -m 644 "$ort/LICENSE" "$ort/ThirdPartyNotices.txt" "$docdir/onnxruntime/"

mkdir -p "$root/dist"

# Libraries the app loads at run time (OpenGL/EGL, fontconfig, Wayland, X11),
# which automatic dependency scanning cannot see. Wayland or X11 alone would
# do, but desktops have both.
dlopened=(libEGL.so.1 libGL.so.1 libfontconfig.so.1 libwayland-client.so.0 libwayland-egl.so.1
  libX11.so.6 libX11-xcb.so.1 libxcb.so.1 libXcursor.so.1 libXi.so.6 libXrender.so.1
  libxkbcommon.so.0 libxkbcommon-x11.so.0)

if [[ "$format" == rpm ]]; then
  spec="$work/qicasa.spec"
  {
    cat <<EOF
Name: qicasa
Version: $version
Release: 1%{?dist}
Summary: $summary
License: GPL-3.0-or-later AND MIT
URL: https://github.com/higheraims/qicasa
ExclusiveArch: x86_64
# Prebuilt: no debuginfo split, and leave the binaries as they are.
%global debug_package %{nil}
%global __os_install_post %{nil}
# ONNX Runtime is private to qicasa: provide nothing from its folder.
%global __provides_exclude_from ^$libdir/.*\$
EOF
    for lib in "${dlopened[@]}"; do echo "Requires: $lib()(64bit)"; done
    cat <<EOF

%description
A classic local photo manager. Browse your photo folders as they are on
disk, find people and places, edit without ever touching the originals,
and sync albums to Immich.

%install
cp -a "$stage/." %{buildroot}/

%files
$libdir/
/usr/bin/qicasa
/usr/share/applications/$app_id.desktop
/usr/share/icons/hicolor/*/apps/$app_id.*
%license /usr/share/doc/qicasa/LICENSE
%license /usr/share/doc/qicasa/onnxruntime/
%doc /usr/share/doc/qicasa/NOTICE
%doc /usr/share/doc/qicasa/README.md
EOF
  } >"$spec"
  rpmbuild -bb --quiet --define "_topdir $work/rpm" --define "_rpmdir $root/dist" \
    --define "_build_name_fmt %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" "$spec"
  ls "$root"/dist/qicasa-"$version"-1.*.rpm
else
  # The deb names its release: one built on Ubuntu 24.04 needs that or newer.
  . /etc/os-release
  debver="$version-1~${ID}${VERSION_ID}"
  # Lowest glibc the binary needs, from its versioned symbol references.
  glibc="$(objdump -T "$bin" "$ort/libonnxruntime.so.1" | grep -oE 'GLIBC_[0-9.]+' | sed 's/GLIBC_//' | sort -V | tail -1)"
  pkgs=(libegl1 libgl1 libfontconfig1 libwayland-client0 libwayland-egl1 libx11-6 libx11-xcb1 libxcb1
    libxcursor1 libxi6 libxrender1 libxkbcommon0 libxkbcommon-x11-0)
  # libasound2 is linked for video sound; Ubuntu 24.04's libasound2t64 provides that name.
  depends="libc6 (>= $glibc), libgcc-s1, libstdc++6, libdbus-1-3, libasound2$(printf ', %s' "${pkgs[@]}")"
  # Debian keeps licences in the doc folder; the copyright file points at them.
  cp "$root/LICENSE" "$docdir/copyright"
  install -d "$stage/DEBIAN"
  cat >"$stage/DEBIAN/control" <<EOF
Package: qicasa
Version: $debver
Architecture: amd64
Maintainer: $maintainer
Installed-Size: $(du -sk --exclude=DEBIAN "$stage" | cut -f1)
Depends: $depends
Section: graphics
Homepage: https://github.com/higheraims/qicasa
Priority: optional
Description: $summary
 A classic local photo manager. Browse your photo folders as they are on
 disk, find people and places, edit without ever touching the originals,
 and sync albums to Immich.
EOF
  out="$root/dist/qicasa_${debver}_amd64.deb"
  # --root-owner-group: files owned by root in the package, whoever builds it.
  dpkg-deb --root-owner-group -Zxz --build "$stage" "$out" >/dev/null
  echo "$out"
fi
