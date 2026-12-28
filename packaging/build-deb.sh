#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/out-deb}"
DEB_ARCH="$(dpkg --print-architecture 2>/dev/null || echo 'arm64')"

if command -v apt-get >/dev/null 2>&1 && [ "$(id -u)" -eq 0 ]; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update
    apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
        gcc \
        libc6-dev \
        pkg-config \
        libdbus-1-dev \
        libpulse-dev \
        dpkg-dev
fi

# Ensure a recent Rust toolchain (crates require Rust >= 1.85)
NEED_RUSTUP=1
if command -v rustc >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1; then
    RUST_MINOR="$(rustc --version | awk '{print $2}' | cut -d. -f2)"
    if [ "${RUST_MINOR:-0}" -ge 85 ]; then
        NEED_RUSTUP=0
    fi
fi

if [ "$NEED_RUSTUP" -eq 1 ]; then
    if [ ! -x "${HOME}/.cargo/bin/cargo" ]; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
    fi
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi

git config --global --add safe.directory "$ROOT_DIR" 2>/dev/null || true
COMMIT_SHA="$(git -C "$ROOT_DIR" rev-parse --short HEAD 2>/dev/null || echo 'local')"
COMMIT_TS="$(TZ=UTC git -C "$ROOT_DIR" show -s --format=%cd --date=format-local:%Y%m%d%H%M HEAD 2>/dev/null || date -u +%Y%m%d%H%M)"
CRATE_VER="$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$ROOT_DIR/daemon/Cargo.toml" | head -n1)"
PKG_VER="${CRATE_VER:-0.1.10}+git${COMMIT_TS}.${COMMIT_SHA}-1"

cd "$ROOT_DIR/daemon"
cargo build --release

BUILD_ROOT="$(mktemp -d)"
trap 'rm -rf "$BUILD_ROOT"' EXIT

PKG_DIR="$BUILD_ROOT/librepods-next_${PKG_VER}_${DEB_ARCH}"
mkdir -p \
    "$PKG_DIR/DEBIAN" \
    "$PKG_DIR/usr/bin" \
    "$PKG_DIR/usr/lib/systemd/user" \
    "$PKG_DIR/usr/lib/systemd/user-preset" \
    "$PKG_DIR/usr/share/applications" \
    "$PKG_DIR/usr/share/icons/hicolor/scalable/apps" \
    "$PKG_DIR/usr/share/gnome-shell/extensions"

install -Dm0755 "$ROOT_DIR/daemon/target/release/librepods-next-daemon" \
    "$PKG_DIR/usr/bin/librepods-next-daemon"
install -Dm0755 "$ROOT_DIR/app/librepods-next" \
    "$PKG_DIR/usr/bin/librepods-next"
install -Dm0644 "$ROOT_DIR/app/cn.lyme.LibrePodsNext.desktop" \
    "$PKG_DIR/usr/share/applications/cn.lyme.LibrePodsNext.desktop"
install -Dm0644 "$ROOT_DIR/app/cn.lyme.LibrePodsNext.svg" \
    "$PKG_DIR/usr/share/icons/hicolor/scalable/apps/cn.lyme.LibrePodsNext.svg"
install -Dm0644 "$ROOT_DIR/systemd/librepods-next.service" \
    "$PKG_DIR/usr/lib/systemd/user/librepods-next.service"
cat > "$PKG_DIR/usr/lib/systemd/user-preset/80-librepods-next.preset" <<'EOF'
enable librepods-next.service
EOF
cp -r "$ROOT_DIR/gnome-extension/librepods-next@lyme.cn" \
    "$PKG_DIR/usr/share/gnome-shell/extensions/librepods-next@lyme.cn"

cat > "$PKG_DIR/DEBIAN/control" <<EOF
Package: librepods-next
Version: ${PKG_VER}
Section: sound
Priority: optional
Architecture: ${DEB_ARCH}
Maintainer: Lymeeee <https://github.com/Lymeeee/librepods_next>
Depends: libdbus-1-3, libpulse0, bluez, python3, python3-gi, python3-gi-cairo, gir1.2-gtk-4.0, gir1.2-adw-1
Recommends: gnome-shell
Description: Rust AirPods daemon, Libadwaita control app, and GNOME Shell ring extension
 LibrePods NEXT combines a lightweight headless Rust D-Bus daemon, a native
 GTK4 + Libadwaita settings application exposing all AirPods parameters, and a
 GNOME Shell extension showing a circular battery ring and Noise Control popup
 in the top bar.
EOF

cat > "$PKG_DIR/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl --global preset librepods-next.service >/dev/null 2>&1 || \
        systemctl --global enable librepods-next.service >/dev/null 2>&1 || true
fi
if [ "$1" = "configure" ] && [ -f /etc/bluetooth/main.conf ] && command -v python3 >/dev/null 2>&1; then
    rc=0
    python3 - <<'PYEOF' || rc=$?
import os, sys
p = "/etc/bluetooth/main.conf"
if not os.path.isfile(p):
    sys.exit(0)
nl = chr(10)
with open(p, "r+", encoding="utf-8") as f:
    lines = f.readlines()
    in_gen = False
    gen_idx = None
    changed = False
    already = False
    for i, line in enumerate(lines):
        s = line.strip()
        if s.startswith("[") and s.endswith("]"):
            in_gen = (s == "[General]")
            if in_gen and gen_idx is None:
                gen_idx = i
            continue
        if not in_gen:
            continue
        if s.lower().startswith("experimental") and "=" in s:
            k, v = s.split("=", 1)
            if k.strip().lower() == "experimental":
                if v.strip().lower() == "true":
                    already = True
                else:
                    lines[i] = "Experimental = true" + nl
                    changed = True
                break
    if not already and not changed:
        in_gen = False
        for i, line in enumerate(lines):
            s = line.strip()
            if s.startswith("[") and s.endswith("]"):
                in_gen = (s == "[General]")
                continue
            if not in_gen:
                continue
            if s.startswith("#"):
                u = s.lstrip("#").strip()
                if u.lower().startswith("experimental") and "=" in u:
                    k, _ = u.split("=", 1)
                    if k.strip().lower() == "experimental":
                        lines[i] = "Experimental = true" + nl
                        changed = True
                        break
    if not already and not changed and gen_idx is not None:
        lines.insert(gen_idx + 1, "Experimental = true" + nl)
        changed = True
    if changed:
        f.seek(0)
        f.writelines(lines)
        f.truncate()
        sys.exit(10)
PYEOF
    if [ "$rc" -eq 10 ] && command -v systemctl >/dev/null 2>&1 && systemctl is-active --quiet bluetooth.service >/dev/null 2>&1; then
        systemctl try-restart bluetooth.service >/dev/null 2>&1 || true
    fi
fi
if command -v gtk4-update-icon-cache >/dev/null 2>&1; then
    gtk4-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || true
elif command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
EOF
chmod 0755 "$PKG_DIR/DEBIAN/postinst"

cat > "$PKG_DIR/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl --global disable librepods-next.service >/dev/null 2>&1 || true
fi
EOF
chmod 0755 "$PKG_DIR/DEBIAN/prerm"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"
dpkg-deb --root-owner-group --build "$PKG_DIR" "$OUT_DIR/librepods-next_${PKG_VER}_${DEB_ARCH}.deb"
(cd "$OUT_DIR" && sha256sum *.deb > SHA256SUMS)
cat > "$OUT_DIR/BUILD-METADATA.txt" <<EOF
commit=${COMMIT_SHA}
version=${PKG_VER}
arch=${DEB_ARCH}
EOF
ls -la "$OUT_DIR"
