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

echo "Done! Remember to ensure /etc/bluetooth/main.conf has:"
echo "  DeviceID = bluetooth:004C:0000:0000"
