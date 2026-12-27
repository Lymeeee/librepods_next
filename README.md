# LibrePods NEXT

基于 [librepods-org/librepods](https://github.com/librepods-org/librepods) (`linux/rust`) 的蓝牙 AAP 协议代码重构的原生 GNOME AirPods 套件：由 **Rust 后台守护进程 + 原生 Libadwaita GTK4 设置应用 + GNOME Shell 顶栏电量圆环插件** 三部分组成，面向 **Fedora 45 与 Debian（ARM64 / AMD64）**。

## 特性

- **轻量 Rust 后台服务 (`librepods-next-daemon`)**：纯后台 systemd 用户服务，负责 BlueZ L2CAP (`PSM 0x1001`) AAP 协议通信、BLE 广播电量解密、入耳检测自动暂停/恢复与 A2DP 切换、对话感知自动压低音量，并通过 Session D-Bus 统一暴露全部状态与控制接口。
- **GNOME Shell 顶栏电量圆环插件 (`librepods-next@lyme.cn`)**：
  - 顶栏使用 Cairo 绘制 GNOME 风格矢量圆环电量指示器（充电绿闪电、低电量黄/红提示，适配高分屏与明暗主题，断开时自动隐藏）
  - 点击圆环弹出原生风格快捷面板：耳机名称、左/右/充电盒（或头戴式）圆环电量、**关闭 / 通透 / 降噪 / 自适应** 一键切换，以及右上角快速打开完整设置应用按钮
- **原生 Libadwaita (GTK4) 设置应用 (`librepods-next`)**：
  - 严格遵循 GNOME HIG / Libadwaita 设计规范（`AdwApplicationWindow`、`AdwPreferencesPage`、`AdwPreferencesGroup`、`AdwSwitchRow`、`AdwComboRow`、`AdwEntryRow`、`AdwStatusPage`、`AdwToastOverlay`）
  - 涵盖全部可读取与可调整参数：
    - 电量圆环卡片与实时入耳状态
    - 聆听模式（关闭 / 通透 / 降噪 / 自适应）、允许「关闭」模式、单耳降噪、自适应降噪强度滑块、长按循环模式选择
    - 对话感知、个性化音量、充电盒提示音、提示音音量滑块、助听器 / 听力辅助、入睡自动暂停
    - 麦克风模式（自动 / 始终右耳 / 始终左耳）、耳柄滑动调音量、耳柄按压切歌（MPRIS）、自动入耳检测、摘下释放 A2DP、BLE 靠近自动重连
    - 重命名耳机，以及型号 / 固件版本 / 蓝牙地址 / 主左右耳序列号（一键复制）/ 硬件修订版查看

## 架构

```text
AirPods (BlueZ L2CAP PSM 0x1001 + BLE)
        │
        ▼
librepods-next-daemon  (systemd --user, headless Rust)
        │  Session D-Bus: cn.lyme.LibrePodsNext.Daemon (/cn/lyme/LibrePodsNext/Daemon)
        ├──▶ librepods-next@lyme.cn  (GNOME Shell 45–51 top bar ring + quick popup)
        └──▶ librepods-next          (GTK4 + Libadwaita full settings app)
```

## 前置要求（BlueZ DeviceID）

AirPods 需要主机向其宣告 Apple Vendor ID (`0x004C`) 才会开放完整 AAP 功能。确认 `/etc/bluetooth/main.conf` 的 `[General]` 段包含：

```ini
[General]
DeviceID = bluetooth:004C:0000:0000
```

修改后执行 `sudo systemctl restart bluetooth.service`。

## 目标平台与安装

面向 **Fedora 45**（`aarch64` / `x86_64` RPM）与 **Debian (Trixie / Bookworm)**（`arm64` / `amd64` DEB）：

### 编译依赖
- **Fedora 45 (`aarch64` / `x86_64`)**：
  ```bash
  sudo dnf install rust cargo gcc pkgconf-pkg-config dbus-devel pulseaudio-libs-devel python3-gobject python3-cairo gtk4 libadwaita
  ```
- **Debian (`arm64` / `amd64`)**：
  ```bash
  sudo apt install gcc pkg-config libdbus-1-dev libpulse-dev curl python3-gi python3-gi-cairo gir1.2-gtk-4.0 gir1.2-adw-1
  # 若系统 rustc 低于 1.85，请通过 rustup 安装稳定版 Rust
  ```

### 一键本地安装
```bash
chmod +x scripts/install.sh
./scripts/install.sh
```

### 打包 RPM / DEB
- Fedora 45 RPM（自动识别 `aarch64` / `x86_64`）：
  ```bash
  bash packaging/build-rpm.sh
  ```
- Debian DEB（自动识别 `arm64` / `amd64`）：
  ```bash
  bash packaging/build-deb.sh
  ```

## Session D-Bus 接口

- Bus Name: `cn.lyme.LibrePodsNext.Daemon`
- Object Path: `/cn/lyme/LibrePodsNext/Daemon`
- Interface: `cn.lyme.LibrePodsNext.Daemon`

```bash
busctl --user call cn.lyme.LibrePodsNext.Daemon /cn/lyme/LibrePodsNext/Daemon cn.lyme.LibrePodsNext.Daemon GetStateJson
# 模式: 1=关闭, 2=降噪, 3=通透, 4=自适应
busctl --user call cn.lyme.LibrePodsNext.Daemon /cn/lyme/LibrePodsNext/Daemon cn.lyme.LibrePodsNext.Daemon SetListeningMode y 2
```

## License

GPL-3.0-or-later (inherited from upstream LibrePods).
