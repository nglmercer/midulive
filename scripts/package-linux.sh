#!/bin/sh
# Construye un .deb Linux en dist/. Es empaquetado binario simple; no instala
# PipeWire/portal. En Wayland el portal pide el permiso de captura al usuario.
set -eu
cd "$(dirname "$0")/.."

cargo build --release
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
ARCH=$(dpkg-architecture -qDEB_HOST_ARCH 2>/dev/null || echo amd64)
PKG=midulive
ROOT=dist/deb-root
DEB=dist/Midulive-$VERSION-linux-$ARCH.deb

rm -rf "$ROOT"
mkdir -p "$ROOT/usr/bin" "$ROOT/usr/share/applications" "$ROOT/usr/share/doc/midulive" "$ROOT/DEBIAN" dist
cp target/release/midulive "$ROOT/usr/bin/midulive"
cp THIRD_PARTY_LICENSES.md LICENSE NOTICE.md TRADEMARKS.md assets/SELFIE_SEGMENTER.md "$ROOT/usr/share/doc/midulive/"

cat > "$ROOT/usr/share/applications/midulive.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Midulive
Comment=Live streaming studio
Exec=midulive
Icon=midulive
Terminal=false
Categories=AudioVideo;Video;
EOF

# Icono opcional: make-icon.py sabe generar un PNG si Pillow está instalado.
if python3 -c 'import PIL' 2>/dev/null; then
	mkdir -p "$ROOT/usr/share/icons/hicolor/1024x1024/apps"
	python3 scripts/make-icon.py "$ROOT/usr/share/icons/hicolor/1024x1024/apps/midulive.png" >/dev/null
fi

INSTALLED_SIZE=$(du -sk "$ROOT" | cut -f1)
# `dpkg-shlibdeps` calcula versiones mínimas de las bibliotecas enlazadas.
# Vulkan/X11/Wayland/Pulse se cargan dinámicamente o sólo se usan en algunos
# backends, así que se mantienen explícitos aunque no aparezcan como NEEDED.
DEPENDS="libasound2, libgtk-3-0, libpipewire-0.3-0, libpulse0, libstdc++6, libvulkan1, libwayland-client0, libwebkit2gtk-4.1-0, libx11-6, libxcb1, libxkbcommon0, libxkbcommon-x11-0"
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
	SHLIB_ROOT=$(mktemp -d)
	BIN="$PWD/target/release/midulive"
	mkdir -p "$SHLIB_ROOT/debian"
	printf 'Source: midulive\nPackage: midulive\n' > "$SHLIB_ROOT/debian/control"
	if SHLIBS=$(cd "$SHLIB_ROOT" && dpkg-shlibdeps -O "$BIN" 2>/dev/null); then
		SHLIBS=${SHLIBS#shlibs:Depends=}
		DEPENDS="$SHLIBS, libvulkan1, libwayland-client0, libx11-6, libpulse0"
	fi
	rm -rf "$SHLIB_ROOT"
fi
cat > "$ROOT/DEBIAN/control" <<EOF
Package: $PKG
Version: $VERSION
Section: video
Priority: optional
Architecture: $ARCH
Installed-Size: $INSTALLED_SIZE
Maintainer: midulive contributors
Depends: $DEPENDS
Recommends: xdg-desktop-portal, pipewire, wireplumber, ffmpeg
Description: Live streaming studio
 Midulive composes scenes, streams to RTMP destinations and records locally.
 Linux Wayland capture uses xdg-desktop-portal/PipeWire; X11 uses direct capture.
EOF

dpkg-deb --build "$ROOT" "$DEB"
(cd dist && sha256sum "$(basename "$DEB")" > "$(basename "$DEB").sha256")
echo "Listo: $DEB"
