#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/out-rpm}"
ARCH="$(uname -m)"

if command -v dnf >/dev/null 2>&1 && [ "$(id -u)" -eq 0 ]; then
    dnf -y install \
        git \
        gcc \
        rust \
        cargo \
        pkgconf-pkg-config \
        rpm-build \
        dbus-devel \
        pulseaudio-libs-devel
fi

git config --global --add safe.directory "$ROOT_DIR" 2>/dev/null || true
COMMIT_SHA="$(git -C "$ROOT_DIR" rev-parse --short HEAD 2>/dev/null || echo 'local')"
COMMIT_TS="$(TZ=UTC git -C "$ROOT_DIR" show -s --format=%cd --date=format-local:%Y%m%d%H%M HEAD 2>/dev/null || date -u +%Y%m%d%H%M)"
CRATE_VER="$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$ROOT_DIR/daemon/Cargo.toml" | head -n1)"
PKG_VER="${CRATE_VER:-0.1.12}.git${COMMIT_TS}.${COMMIT_SHA}"

cd "$ROOT_DIR/daemon"
cargo build --release

BUILD_ROOT="$(mktemp -d)"
trap 'rm -rf "$BUILD_ROOT"' EXIT

RPM_TOP="$BUILD_ROOT/rpmbuild"
mkdir -p "$RPM_TOP"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}

cp "$ROOT_DIR/daemon/target/release/librepods-next-daemon" "$RPM_TOP/SOURCES/"
cp "$ROOT_DIR/systemd/librepods-next.service" "$RPM_TOP/SOURCES/"
cp "$ROOT_DIR/app/librepods-next" "$RPM_TOP/SOURCES/"
cp "$ROOT_DIR/app/cn.lyme.LibrePodsNext.desktop" "$RPM_TOP/SOURCES/"
cp "$ROOT_DIR/app/cn.lyme.LibrePodsNext.svg" "$RPM_TOP/SOURCES/"
tar -C "$ROOT_DIR/gnome-extension" -czf "$RPM_TOP/SOURCES/gnome-extension.tar.gz" "librepods-next@lyme.cn"

cat > "$RPM_TOP/SOURCES/80-librepods-next.preset" <<'EOF'
enable librepods-next.service
EOF

cat > "$RPM_TOP/SPECS/librepods-next.spec" <<EOF
%define debug_package %{nil}
%define _build_id_links none

Name:           librepods-next
Version:        ${PKG_VER}
Release:        1%{?dist}
Summary:        Rust AirPods daemon, Libadwaita control app, and GNOME Shell ring extension
License:        GPL-3.0-or-later
URL:            https://github.com/Lymeeee/librepods_next
BuildArch:      ${ARCH}

Requires:       dbus-libs
Requires:       pulseaudio-libs
Requires:       bluez
Requires:       python3
Requires:       python3-gobject
Requires:       python3-cairo
Requires:       gtk4
Requires:       libadwaita
Recommends:     gnome-shell

%description
LibrePods NEXT combines a lightweight headless Rust D-Bus daemon, a native
GTK4 + Libadwaita settings application exposing all AirPods parameters, and a
GNOME Shell extension showing a circular battery ring and Noise Control popup
in the top bar.

%install
install -Dm0755 %{SOURCE0} %{buildroot}%{_bindir}/librepods-next-daemon
install -Dm0644 %{SOURCE1} %{buildroot}%{_userunitdir}/librepods-next.service
install -Dm0644 %{SOURCE3} %{buildroot}%{_userpresetdir}/80-librepods-next.preset
install -Dm0755 %{SOURCE4} %{buildroot}%{_bindir}/librepods-next
install -Dm0644 %{SOURCE5} %{buildroot}%{_datadir}/applications/cn.lyme.LibrePodsNext.desktop
install -Dm0644 %{SOURCE6} %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/cn.lyme.LibrePodsNext.svg
install -dm0755 %{buildroot}%{_datadir}/gnome-shell/extensions
tar -xzf %{SOURCE2} -C %{buildroot}%{_datadir}/gnome-shell/extensions

%post
if [ \$1 -ge 1 ] && [ -x /usr/bin/systemctl ]; then
    systemctl --global preset librepods-next.service >/dev/null 2>&1 || systemctl --global enable librepods-next.service >/dev/null 2>&1 || :
fi
if [ \$1 -ge 1 ] && [ -f /etc/bluetooth/main.conf ] && [ -x /usr/bin/python3 ]; then
    rc=0
    /usr/bin/python3 - <<'PYEOF' || rc=\$?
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
    if [ \$rc -eq 10 ] && [ -x /usr/bin/systemctl ] && systemctl is-active --quiet bluetooth.service >/dev/null 2>&1; then
        systemctl try-restart bluetooth.service >/dev/null 2>&1 || :
    fi
fi
if [ -x /usr/bin/gtk4-update-icon-cache ]; then
    /usr/bin/gtk4-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || :
elif [ -x /usr/bin/gtk-update-icon-cache ]; then
    /usr/bin/gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || :
fi

%preun
if [ \$1 -eq 0 ] && [ -x /usr/bin/systemctl ]; then
    systemctl --global disable librepods-next.service >/dev/null 2>&1 || :
fi

%postun
if [ -x /usr/bin/gtk4-update-icon-cache ]; then
    /usr/bin/gtk4-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || :
elif [ -x /usr/bin/gtk-update-icon-cache ]; then
    /usr/bin/gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || :
fi

%files
%{_bindir}/librepods-next-daemon
%{_bindir}/librepods-next
%{_userunitdir}/librepods-next.service
%{_userpresetdir}/80-librepods-next.preset
%{_datadir}/applications/cn.lyme.LibrePodsNext.desktop
%{_datadir}/icons/hicolor/scalable/apps/cn.lyme.LibrePodsNext.svg
%{_datadir}/gnome-shell/extensions/librepods-next@lyme.cn
EOF

rpmbuild -bb \
    --define "_topdir $RPM_TOP" \
    --define "SOURCE0 $RPM_TOP/SOURCES/librepods-next-daemon" \
    --define "SOURCE1 $RPM_TOP/SOURCES/librepods-next.service" \
    --define "SOURCE2 $RPM_TOP/SOURCES/gnome-extension.tar.gz" \
    --define "SOURCE3 $RPM_TOP/SOURCES/80-librepods-next.preset" \
    --define "SOURCE4 $RPM_TOP/SOURCES/librepods-next" \
    --define "SOURCE5 $RPM_TOP/SOURCES/cn.lyme.LibrePodsNext.desktop" \
    --define "SOURCE6 $RPM_TOP/SOURCES/cn.lyme.LibrePodsNext.svg" \
    "$RPM_TOP/SPECS/librepods-next.spec"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"
cp "$RPM_TOP"/RPMS/"$ARCH"/librepods-next-*.rpm "$OUT_DIR/"
(cd "$OUT_DIR" && sha256sum *.rpm > SHA256SUMS)
cat > "$OUT_DIR/BUILD-METADATA.txt" <<EOF
commit=${COMMIT_SHA}
version=${PKG_VER}
arch=${ARCH}
EOF
ls -la "$OUT_DIR"
