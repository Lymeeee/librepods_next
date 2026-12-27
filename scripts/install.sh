#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
EXT_UUID="librepods-next@lyme.cn"
BIN_DIR="${HOME}/.local/bin"
UNIT_DIR="${HOME}/.config/systemd/user"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
EXT_DIR="${HOME}/.local/share/gnome-shell/extensions/${EXT_UUID}"

echo "==> Building librepods-next-daemon (release)..."
cargo build --manifest-path "$ROOT_DIR/daemon/Cargo.toml" --release

echo "==> Installing daemon binary to ${BIN_DIR}/librepods-next-daemon"
install -Dm0755 "$ROOT_DIR/daemon/target/release/librepods-next-daemon" "${BIN_DIR}/librepods-next-daemon"

echo "==> Installing Libadwaita settings app to ${BIN_DIR}/librepods-next"
install -Dm0755 "$ROOT_DIR/app/librepods-next" "${BIN_DIR}/librepods-next"
install -Dm0644 "$ROOT_DIR/app/cn.lyme.LibrePodsNext.desktop" "${APP_DIR}/cn.lyme.LibrePodsNext.desktop"
sed -i "s|^Exec=librepods-next|Exec=${BIN_DIR}/librepods-next|" "${APP_DIR}/cn.lyme.LibrePodsNext.desktop"
install -Dm0644 "$ROOT_DIR/app/cn.lyme.LibrePodsNext.svg" "${ICON_DIR}/cn.lyme.LibrePodsNext.svg"

echo "==> Installing systemd user service to ${UNIT_DIR}/librepods-next.service"
mkdir -p "$UNIT_DIR"
sed "s|/usr/bin/librepods-next-daemon|${BIN_DIR}/librepods-next-daemon|g" \
    "$ROOT_DIR/systemd/librepods-next.service" > "${UNIT_DIR}/librepods-next.service"

echo "==> Installing GNOME Shell extension to ${EXT_DIR}"
rm -rf "$EXT_DIR"
mkdir -p "$EXT_DIR"
cp -r "$ROOT_DIR/gnome-extension/${EXT_UUID}/." "$EXT_DIR/"

echo "==> Reloading and starting librepods-next.service"
systemctl --user daemon-reload
systemctl --user enable --now librepods-next.service

if command -v gnome-extensions >/dev/null 2>&1; then
    echo "==> Enabling GNOME Shell extension ${EXT_UUID}"
    gnome-extensions enable "$EXT_UUID" || true
fi

if [ -f /etc/bluetooth/main.conf ] && command -v python3 >/dev/null 2>&1; then
    if ! grep -Eq '^[[:space:]]*Experimental[[:space:]]*=[[:space:]]*true([[:space:]]|$)' /etc/bluetooth/main.conf; then
        echo "==> Enabling BlueZ Experimental = true in /etc/bluetooth/main.conf for BLE lid-open OSD"
        SUDO_CMD=""
        if [ "$(id -u)" -ne 0 ] && command -v sudo >/dev/null 2>&1; then
            SUDO_CMD="sudo"
        fi
        rc=0
        $SUDO_CMD python3 - <<'PYEOF' || rc=$?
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
            $SUDO_CMD systemctl try-restart bluetooth.service || true
        fi
    fi
fi

echo "Done! Remember to ensure /etc/bluetooth/main.conf has:"
echo "  DeviceID = bluetooth:004C:0000:0000"
echo "  Experimental = true"
