// SPDX-License-Identifier: GPL-3.0-or-later

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Pango from 'gi://Pango';
import PangoCairo from 'gi://PangoCairo';
import St from 'gi://St';
import cairo from 'cairo';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const DBUS_NAME = 'cn.lyme.LibrePodsNext.Daemon';
const DBUS_PATH = '/cn/lyme/LibrePodsNext/Daemon';
const DBUS_IFACE = 'cn.lyme.LibrePodsNext.Daemon';

const MODE_OFF = 1;
const MODE_ANC = 2;
const MODE_TRANSPARENCY = 3;
const MODE_ADAPTIVE = 4;

// Renew native GNOME Shell OSD before its 1500ms HIDE_TIMEOUT expires while
// the AirPods case lid remains open and uninterrupted.
const LID_OSD_KEEPALIVE_MS = 900;

const IS_ZH = GLib.get_language_names().some(lang => lang.startsWith('zh'));

const STRINGS = IS_ZH
    ? {
        listeningMode: '降噪模式',
        modeOff: '关闭',
        modeTransparency: '通透',
        modeAnc: '降噪',
        modeAdaptive: '自适应',
        left: '左耳',
        right: '右耳',
        caseLabel: '充电盒',
        headphone: '头戴式耳机',
        defaultName: 'AirPods',
        openSettings: '打开完整设置',
        refreshConnection: '刷新连接',
    }
    : {
        listeningMode: 'Noise Control',
        modeOff: 'Off',
        modeTransparency: 'Transparency',
        modeAnc: 'ANC',
        modeAdaptive: 'Adaptive',
        left: 'Left',
        right: 'Right',
        caseLabel: 'Case',
        headphone: 'Headphones',
        defaultName: 'AirPods',
        openSettings: 'Open Settings',
        refreshConnection: 'Refresh Connection',
    };

const MODE_OPTIONS = [
    {id: MODE_OFF, label: STRINGS.modeOff},
    {id: MODE_TRANSPARENCY, label: STRINGS.modeTransparency},
    {id: MODE_ANC, label: STRINGS.modeAnc},
    {id: MODE_ADAPTIVE, label: STRINGS.modeAdaptive},
];

function boxOrientation(vertical) {
    if (GObject.Object.find_property.call(St.BoxLayout, 'orientation')) {
        return {
            orientation: vertical
                ? Clutter.Orientation.VERTICAL
                : Clutter.Orientation.HORIZONTAL,
        };
    }
    return {vertical};
}

function getForegroundRgba(actor) {
    try {
        const themeNode = actor.get_theme_node();
        const color = themeNode.get_foreground_color();
        return [
            color.red / 255,
            color.green / 255,
            color.blue / 255,
            color.alpha / 255,
        ];
    } catch {
        return [1.0, 1.0, 1.0, 1.0];
    }
}

function getRingAccentColor(level, charging, fg) {
    if (charging)
        return [0.20, 0.82, 0.48, 1.0]; // GNOME Adwaita green (#33d17a)
    if (level >= 0 && level <= 10)
        return [0.88, 0.11, 0.14, 1.0]; // GNOME Adwaita red (#e01b24)
    if (level >= 0 && level <= 20)
        return [0.96, 0.83, 0.18, 1.0]; // GNOME Adwaita amber (#f6d32d)
    return fg;
}

function drawBatteryRing(area, level, charging, disconnected, options = {}) {
    const {
        strokeRatio = 0.115,
        minStroke = 2.0,
        insetRatio = 0.03,
        showText = false,
    } = options;

    const cr = area.get_context();
    const [w, h] = area.get_surface_size();
    const size = Math.min(w, h);
    if (size <= 0) {
        cr.$dispose();
        return;
    }

    const cx = w / 2;
    const cy = h / 2;
    const stroke = Math.max(minStroke, size * strokeRatio);
    const radius = (size - stroke) / 2 - size * insetRatio;
    const fg = getForegroundRgba(area);

    cr.setOperator(cairo.Operator.CLEAR);
    cr.paint();
    cr.setOperator(cairo.Operator.OVER);

    // Track ring
    cr.setLineWidth(stroke);
    cr.setSourceRGBA(fg[0], fg[1], fg[2], disconnected ? 0.16 : 0.28);
    cr.arc(cx, cy, radius, 0, 2 * Math.PI);
    cr.stroke();

    // Active progress arc
    if (!disconnected && level >= 0) {
        const clamped = Math.max(0, Math.min(100, level));
        const fraction = clamped / 100;
        if (fraction > 0) {
            const accent = getRingAccentColor(clamped, charging, fg);
            cr.setSourceRGBA(accent[0], accent[1], accent[2], accent[3]);
            cr.setLineCap(cairo.LineCap.ROUND);
            cr.setLineWidth(stroke);
            const start = -Math.PI / 2;
            const end = start + 2 * Math.PI * fraction;
            cr.arc(cx, cy, radius, start, end);
            cr.stroke();
        }
    }

    if (showText) {
        const pct = Math.max(0, Math.min(100, level));
        const text = disconnected || level < 0
            ? '--'
            : `${pct}%${charging ? '+' : ''}`;
        const layout = PangoCairo.create_layout(cr);
        let desc;
        try {
            desc = area.get_theme_node().get_font().copy();
        } catch {
            desc = Pango.FontDescription.from_string('Sans');
        }
        desc.set_weight(Pango.Weight.BOLD);
        const fontRatio = text.length >= 5
            ? 0.195
            : text.length === 4
                ? 0.220
                : 0.255;
        desc.set_absolute_size(size * fontRatio * Pango.SCALE);
        layout.set_font_description(desc);
        layout.set_text(text, -1);

        // Center using ink extents (not logical line height) so digits sit dead-center inside the ring
        const [ink] = layout.get_extents();
        const x = cx - (ink.x + ink.width / 2) / Pango.SCALE;
        const y = cy - (ink.y + ink.height / 2) / Pango.SCALE;

        cr.save();
        cr.setSourceRGBA(fg[0], fg[1], fg[2], fg[3]);
        cr.moveTo(x, y);
        PangoCairo.show_layout(cr, layout);
        cr.restore();
    }

    cr.$dispose();
}

function getPanelRingBattery(state) {
    if (!state || !state.connected)
        return {level: -1, charging: false, disconnected: true};

    if (state.is_headphone) {
        const hp = state.battery_headphone;
        if (hp && !hp.disconnected && hp.level >= 0) {
            return {
                level: hp.level,
                charging: Boolean(hp.charging),
                disconnected: false,
            };
        }
        return {level: -1, charging: false, disconnected: true};
    }

    const activeBuds = [];
    if (state.battery_left && !state.battery_left.disconnected && state.battery_left.level >= 0)
        activeBuds.push(state.battery_left);
    if (state.battery_right && !state.battery_right.disconnected && state.battery_right.level >= 0)
        activeBuds.push(state.battery_right);

    if (activeBuds.length === 0)
        return {level: -1, charging: false, disconnected: true};

    const minLevel = Math.min(...activeBuds.map(b => b.level));
    const lowestBuds = activeBuds.filter(b => b.level === minLevel);
    return {
        level: minLevel,
        charging: lowestBuds.every(b => Boolean(b.charging)),
        disconnected: false,
    };
}

function defaultState() {
    return {
        connected: false,
        address: '',
        name: '',
        model: '',
        is_headphone: false,
        battery_primary: -1,
        primary_charging: false,
        battery_headphone: {level: -1, charging: false, disconnected: true},
        battery_left: {level: -1, charging: false, disconnected: true},
        battery_right: {level: -1, charging: false, disconnected: true},
        battery_case: {level: -1, charging: false, disconnected: true},
        listening_mode: 0,
        allow_off_mode: false,
        one_bud_anc: false,
        ear_detection_primary: 'unknown',
        ear_detection_secondary: 'unknown',
        battery_read_failed: false,
    };
}

function isSingleBudWorn(state) {
    if (!state || state.is_headphone)
        return false;
    const primary = state.ear_detection_primary || 'unknown';
    const secondary = state.ear_detection_secondary || 'unknown';
    if (primary === 'unknown' || secondary === 'unknown')
        return false;
    return (primary === 'in_ear') !== (secondary === 'in_ear');
}

function isListeningModeLocked(state) {
    return isSingleBudWorn(state) && !state.one_bud_anc;
}

export default class LibrePodsNextExtension extends Extension {
    enable() {
        this._state = defaultState();
        this._watchId = 0;
        this._signalSubId = 0;
        this._lidSignalSubId = 0;
        this._lidClosedSignalSubId = 0;
        this._refreshing = false;
        this._modeButtons = new Map();
        this._batteryWidgets = {};
        this._lidOsdKeepaliveId = 0;
        this._lidOsdActive = false;
        this._lidOsdInterrupted = false;
        this._lidOsdPayload = null;
        this._showingLidOsd = false;
        this._inManualVolumeScroll = false;
        this._volumeShowOsdPatch = null;
        this._volumeScrollPatch = null;
        this._osdShowPatch = null;
        this._osdHideAllPatch = null;

        this._installOsdGuards();
        this._buildIndicator();
        this._buildMenu();
        this._applyState();

        this._watchId = Gio.bus_watch_name(
            Gio.BusType.SESSION,
            DBUS_NAME,
            Gio.BusNameWatcherFlags.NONE,
            () => this._onDaemonAppeared(),
            () => this._onDaemonVanished()
        );
    }

    disable() {
        this._dismissLidOsd(false);
        this._restoreOsdGuards();
        if (this._signalSubId) {
            Gio.DBus.session.signal_unsubscribe(this._signalSubId);
            this._signalSubId = 0;
        }
        if (this._lidSignalSubId) {
            Gio.DBus.session.signal_unsubscribe(this._lidSignalSubId);
            this._lidSignalSubId = 0;
        }
        if (this._lidClosedSignalSubId) {
            Gio.DBus.session.signal_unsubscribe(this._lidClosedSignalSubId);
            this._lidClosedSignalSubId = 0;
        }
        if (this._watchId) {
            Gio.bus_unwatch_name(this._watchId);
            this._watchId = 0;
        }
        this._modeButtons.clear();
        this._batteryWidgets = {};

        if (this._indicator) {
            this._indicator.destroy();
            this._indicator = null;
        }
        this._panelRing = null;
        this._headerIcon = null;
        this._earbudsGIcon = null;
        this._maxGIcon = null;
        this._nameLabel = null;
        this._subtitleLabel = null;
        this._refreshBtn = null;
        this._earbudsRow = null;
        this._headphoneRow = null;
        this._modeStrip = null;
        this._state = defaultState();
    }

    _buildIndicator() {
        this._indicator = new PanelMenu.Button(0.5, this.metadata.name, false);
        this._indicator.visible = false;

        const container = new St.BoxLayout({
            ...boxOrientation(false),
            style_class: 'librepods-panel-box',
            y_align: Clutter.ActorAlign.CENTER,
        });

        this._panelRing = new St.DrawingArea({
            style_class: 'librepods-panel-ring',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._panelRing.connect('repaint', area => {
            const ring = getPanelRingBattery(this._state);
            drawBatteryRing(
                area,
                ring.level,
                ring.charging,
                ring.disconnected,
                {
                    strokeRatio: 0.155,
                    minStroke: 2.0,
                    insetRatio: 0.05,
                }
            );
        });

        container.add_child(this._panelRing);
        this._indicator.add_child(container);
        Main.panel.addToStatusArea(this.uuid, this._indicator);
    }

    _buildMenu() {
        const menu = this._indicator.menu;
        menu.removeAll();
        menu.connect('open-state-changed', (_menu, isOpen) => {
            if (isOpen && this._lidOsdActive)
                this._dismissLidOsd(true);
        });

        const rootItem = new PopupMenu.PopupBaseMenuItem({
            activate: false,
            reactive: false,
            can_focus: false,
            style_class: 'librepods-menu-item',
        });

        const rootBox = new St.BoxLayout({
            ...boxOrientation(true),
            style_class: 'librepods-popup-root',
            x_expand: true,
        });

        // Header: icon badge + device name + subtitle
        const headerRow = new St.BoxLayout({
            ...boxOrientation(false),
            style_class: 'librepods-header-row',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });

        this._earbudsGIcon = Gio.icon_new_for_string(
            GLib.build_filenamev([this.path, 'icons', 'airpods-earbuds-symbolic.svg'])
        );
        this._maxGIcon = Gio.icon_new_for_string(
            GLib.build_filenamev([this.path, 'icons', 'airpods-max-symbolic.svg'])
        );

        this._headerIcon = new St.Icon({
            gicon: this._earbudsGIcon,
            style_class: 'librepods-header-icon',
        });

        const iconBadge = new St.Bin({
            style_class: 'librepods-icon-badge',
            y_align: Clutter.ActorAlign.CENTER,
            child: this._headerIcon,
        });

        const titleCol = new St.BoxLayout({
            ...boxOrientation(true),
            style_class: 'librepods-title-col',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });

        this._nameLabel = new St.Label({
            text: STRINGS.defaultName,
            style_class: 'librepods-device-name',
        });
        this._subtitleLabel = new St.Label({
            text: '',
            style_class: 'librepods-device-subtitle',
            visible: false,
        });

        this._refreshBtn = new St.Button({
            style_class: 'librepods-settings-btn',
            can_focus: true,
            visible: false,
            y_align: Clutter.ActorAlign.CENTER,
            accessible_name: STRINGS.refreshConnection,
            child: new St.Icon({
                icon_name: 'view-refresh-symbolic',
                style_class: 'librepods-settings-icon',
            }),
        });
        this._refreshBtn.connect('clicked', () => this._onRefreshClicked());

        const settingsBtn = new St.Button({
            style_class: 'librepods-settings-btn',
            can_focus: true,
            y_align: Clutter.ActorAlign.CENTER,
            accessible_name: STRINGS.openSettings,
            child: new St.Icon({
                icon_name: 'emblem-system-symbolic',
                style_class: 'librepods-settings-icon',
            }),
        });
        settingsBtn.connect('clicked', () => {
            this._indicator.menu.close();
            try {
                GLib.spawn_command_line_async('librepods-next');
            } catch (e) {
                console.error('[librepods-next] Failed to launch librepods-next app:', e);
            }
        });

        titleCol.add_child(this._nameLabel);
        titleCol.add_child(this._subtitleLabel);
        headerRow.add_child(iconBadge);
        headerRow.add_child(titleCol);
        headerRow.add_child(this._refreshBtn);
        headerRow.add_child(settingsBtn);
        rootBox.add_child(headerRow);

        // Battery section: Earbuds (Left / Right / Case)
        this._earbudsRow = new St.BoxLayout({
            ...boxOrientation(false),
            style_class: 'librepods-battery-row',
            x_expand: true,
        });
        this._batteryWidgets.left = this._createBatteryTile(STRINGS.left);
        this._batteryWidgets.right = this._createBatteryTile(STRINGS.right);
        this._batteryWidgets.case = this._createBatteryTile(STRINGS.caseLabel);
        this._earbudsRow.add_child(this._batteryWidgets.left.actor);
        this._earbudsRow.add_child(this._batteryWidgets.right.actor);
        this._earbudsRow.add_child(this._batteryWidgets.case.actor);
        rootBox.add_child(this._earbudsRow);

        // Battery section: Headphone (AirPods Max)
        this._headphoneRow = new St.BoxLayout({
            ...boxOrientation(false),
            style_class: 'librepods-battery-row',
            x_expand: true,
            visible: false,
        });
        this._batteryWidgets.headphone = this._createBatteryTile(STRINGS.headphone);
        this._headphoneRow.add_child(this._batteryWidgets.headphone.actor);
        rootBox.add_child(this._headphoneRow);

        // Subtle separator
        rootBox.add_child(new St.Widget({
            style_class: 'librepods-separator',
            x_expand: true,
        }));

        // Noise control section
        const modeHeaderRow = new St.BoxLayout({
            ...boxOrientation(false),
            style_class: 'librepods-section-header',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });
        const modeTitle = new St.Label({
            text: STRINGS.listeningMode,
            style_class: 'librepods-section-title',
            x_expand: true,
        });
        modeHeaderRow.add_child(modeTitle);
        rootBox.add_child(modeHeaderRow);

        this._modeStrip = new St.BoxLayout({
            ...boxOrientation(false),
            style_class: 'librepods-mode-strip',
            x_expand: true,
        });

        this._modeButtons.clear();
        for (const opt of MODE_OPTIONS) {
            const btn = new St.Button({
                label: opt.label,
                style_class: 'librepods-mode-btn',
                can_focus: true,
                x_expand: true,
            });
            btn.connect('clicked', () => this._onModeClicked(opt.id));
            this._modeButtons.set(opt.id, btn);
            this._modeStrip.add_child(btn);
        }
        rootBox.add_child(this._modeStrip);

        rootItem.add_child(rootBox);
        menu.addMenuItem(rootItem);
    }

    _createBatteryTile(title) {
        const stateRef = {level: -1, charging: false, disconnected: true};

        const tile = new St.BoxLayout({
            ...boxOrientation(true),
            style_class: 'librepods-battery-tile',
            x_expand: true,
            x_align: Clutter.ActorAlign.FILL,
        });

        const ring = new St.DrawingArea({
            style_class: 'librepods-tile-ring',
            x_align: Clutter.ActorAlign.CENTER,
            y_align: Clutter.ActorAlign.CENTER,
        });
        ring.connect('repaint', area => {
            drawBatteryRing(area, stateRef.level, stateRef.charging, stateRef.disconnected, {
                showText: true,
            });
        });

        const captionLabel = new St.Label({
            text: title,
            style_class: 'librepods-tile-label',
            x_align: Clutter.ActorAlign.CENTER,
        });

        tile.add_child(ring);
        tile.add_child(captionLabel);

        return {
            actor: tile,
            ring,
            captionLabel,
            baseTitle: title,
            stateRef,
        };
    }

    _updateBatteryTile(widget, data) {
        const disconnected = !data || data.disconnected || data.level < 0;
        widget.stateRef.level = disconnected ? -1 : data.level;
        widget.stateRef.charging = !disconnected && Boolean(data.charging);
        widget.stateRef.disconnected = disconnected;

        widget.captionLabel.text = widget.baseTitle;
        if (disconnected)
            widget.actor.add_style_class_name('librepods-battery-tile-dim');
        else
            widget.actor.remove_style_class_name('librepods-battery-tile-dim');
        widget.ring.queue_repaint();
    }

    _applyState() {
        if (!this._indicator)
            return;

        const s = this._state;
        this._indicator.visible = Boolean(s.connected);
        if (this._panelRing)
            this._panelRing.queue_repaint();

        if (!s.connected) {
            if (this._indicator.menu.isOpen)
                this._indicator.menu.close();
            return;
        }

        const displayName = s.name && s.name.trim().length > 0
            ? s.name.trim()
            : STRINGS.defaultName;
        this._nameLabel.text = displayName;

        const modelPart = s.model && s.model !== displayName ? s.model : '';
        this._subtitleLabel.text = modelPart;
        this._subtitleLabel.visible = modelPart.length > 0;

        if (this._refreshBtn) {
            const showRefresh = Boolean(s.battery_read_failed) || s.battery_primary < 0;
            this._refreshBtn.visible = showRefresh;
            this._refreshBtn.reactive = !this._refreshing;
            this._refreshBtn.opacity = this._refreshing ? 120 : 255;
        }

        if (s.is_headphone) {
            this._headerIcon.icon_name = null;
            this._headerIcon.gicon = this._maxGIcon;
            this._earbudsRow.visible = false;
            this._headphoneRow.visible = true;
            this._updateBatteryTile(this._batteryWidgets.headphone, s.battery_headphone);
        } else {
            this._headerIcon.icon_name = null;
            this._headerIcon.gicon = this._earbudsGIcon;
            this._earbudsRow.visible = true;
            this._headphoneRow.visible = false;
            this._updateBatteryTile(this._batteryWidgets.left, s.battery_left);
            this._updateBatteryTile(this._batteryWidgets.right, s.battery_right);
            this._updateBatteryTile(this._batteryWidgets.case, s.battery_case);
        }

        const modeLocked = isListeningModeLocked(s);
        const effectiveMode = modeLocked ? MODE_TRANSPARENCY : s.listening_mode;

        for (const [modeId, btn] of this._modeButtons.entries()) {
            const isLockedOut = modeLocked && modeId !== MODE_TRANSPARENCY;
            btn.reactive = !modeLocked;
            btn.can_focus = !modeLocked;
            if (isLockedOut)
                btn.add_style_class_name('librepods-mode-btn-disabled');
            else
                btn.remove_style_class_name('librepods-mode-btn-disabled');
            if (effectiveMode === modeId)
                btn.add_style_class_name('librepods-mode-btn-active');
            else
                btn.remove_style_class_name('librepods-mode-btn-active');
        }

        this._syncActiveLidOsdFromState(s);
    }

    _onDaemonAppeared() {
        if (!this._signalSubId) {
            this._signalSubId = Gio.DBus.session.signal_subscribe(
                DBUS_NAME,
                DBUS_IFACE,
                'StateChanged',
                DBUS_PATH,
                null,
                Gio.DBusSignalFlags.NONE,
                (_conn, _sender, _path, _iface, _signal, params) => {
                    try {
                        const [json] = params.deepUnpack();
                        this._ingestJson(json);
                    } catch (e) {
                        console.error('[librepods-next] Failed to unpack StateChanged:', e);
                    }
                }
            );
        }
        if (!this._lidSignalSubId) {
            this._lidSignalSubId = Gio.DBus.session.signal_subscribe(
                DBUS_NAME,
                DBUS_IFACE,
                'LidOpened',
                DBUS_PATH,
                null,
                Gio.DBusSignalFlags.NONE,
                (_conn, _sender, _path, _iface, _signal, params) => {
                    try {
                        const [json] = params.deepUnpack();
                        this._onLidOpenedJson(json);
                    } catch (e) {
                        console.error('[librepods-next] Failed to unpack LidOpened:', e);
                    }
                }
            );
        }
        if (!this._lidClosedSignalSubId) {
            this._lidClosedSignalSubId = Gio.DBus.session.signal_subscribe(
                DBUS_NAME,
                DBUS_IFACE,
                'LidClosed',
                DBUS_PATH,
                null,
                Gio.DBusSignalFlags.NONE,
                (_conn, _sender, _path, _iface, _signal, params) => {
                    try {
                        const [json] = params.deepUnpack();
                        this._onLidClosedJson(json);
                    } catch (e) {
                        console.error('[librepods-next] Failed to unpack LidClosed:', e);
                    }
                }
            );
        }
        this._fetchInitialState();
    }

    _onDaemonVanished() {
        this._dismissLidOsd(false);
        this._lidOsdInterrupted = false;
        if (this._signalSubId) {
            Gio.DBus.session.signal_unsubscribe(this._signalSubId);
            this._signalSubId = 0;
        }
        if (this._lidSignalSubId) {
            Gio.DBus.session.signal_unsubscribe(this._lidSignalSubId);
            this._lidSignalSubId = 0;
        }
        if (this._lidClosedSignalSubId) {
            Gio.DBus.session.signal_unsubscribe(this._lidClosedSignalSubId);
            this._lidClosedSignalSubId = 0;
        }
        this._state = defaultState();
        this._applyState();
    }

    _buildLidOsdPayload(address, name, isHeadphone, battery) {
        const icon = isHeadphone ? this._maxGIcon : this._earbudsGIcon;
        const displayName = name && name.trim().length > 0
            ? name.trim()
            : STRINGS.defaultName;
        const clamped = Number.isFinite(battery) && battery >= 0
            ? Math.max(0, Math.min(100, Math.round(battery)))
            : -1;
        return {
            address: address || '',
            name: displayName,
            isHeadphone: Boolean(isHeadphone),
            icon,
            label: clamped >= 0 ? `${displayName} ${clamped}%` : displayName,
            level: clamped >= 0 ? clamped / 100 : null,
            maxLevel: clamped >= 0 ? 1 : null,
        };
    }

    _onLidOpenedJson(json) {
        let evt;
        try {
            evt = JSON.parse(json);
        } catch (e) {
            console.error('[librepods-next] Failed to parse LidOpened JSON:', e);
            return;
        }

        let battery = -1;
        if (evt.is_headphone) {
            const buds = [evt.left_battery, evt.right_battery]
                .filter(v => Number.isFinite(v) && v >= 0);
            if (buds.length > 0)
                battery = Math.min(...buds);
            else if (Number.isFinite(evt.case_battery) && evt.case_battery >= 0)
                battery = evt.case_battery;
        } else if (Number.isFinite(evt.case_battery) && evt.case_battery >= 0) {
            battery = evt.case_battery;
        }

        const payload = this._buildLidOsdPayload(
            evt.address,
            evt.name,
            evt.is_headphone,
            battery
        );
        this._startLidOsd(payload);
    }

    _onLidClosedJson(json) {
        let evt = null;
        try {
            evt = JSON.parse(json);
        } catch (e) {
            console.error('[librepods-next] Failed to parse LidClosed JSON:', e);
        }

        if (
            evt?.address &&
            this._lidOsdPayload?.address &&
            evt.address.toUpperCase() !== this._lidOsdPayload.address.toUpperCase()
        ) {
            return;
        }

        this._lidOsdInterrupted = false;
        this._dismissLidOsd(false);
    }

    _syncActiveLidOsdFromState(state) {
        if (!this._lidOsdActive || this._lidOsdInterrupted || !this._lidOsdPayload)
            return;
        if (!state || !state.connected || !state.address || !this._lidOsdPayload.address)
            return;
        if (state.address.toUpperCase() !== this._lidOsdPayload.address.toUpperCase())
            return;

        const component = state.is_headphone ? state.battery_headphone : state.battery_case;
        if (!component || component.disconnected || component.level < 0)
            return;

        const next = this._buildLidOsdPayload(
            state.address,
            state.name || this._lidOsdPayload.name,
            state.is_headphone,
            component.level
        );
        if (
            next.label !== this._lidOsdPayload.label ||
            next.level !== this._lidOsdPayload.level
        ) {
            this._lidOsdPayload = next;
            this._renderLidOsd();
        }
    }

    _startLidOsdKeepalive() {
        this._clearLidOsdKeepalive();
        this._lidOsdKeepaliveId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT,
            LID_OSD_KEEPALIVE_MS,
            () => {
                if (!this._lidOsdActive || this._lidOsdInterrupted || !this._lidOsdPayload) {
                    this._lidOsdKeepaliveId = 0;
                    return GLib.SOURCE_REMOVE;
                }
                this._renderLidOsd();
                return GLib.SOURCE_CONTINUE;
            }
        );
    }

    _clearLidOsdKeepalive() {
        if (this._lidOsdKeepaliveId) {
            GLib.source_remove(this._lidOsdKeepaliveId);
            this._lidOsdKeepaliveId = 0;
        }
    }

    _interruptLidOsd() {
        this._clearLidOsdKeepalive();
        this._lidOsdActive = false;
        this._lidOsdInterrupted = true;
        this._lidOsdPayload = null;
    }

    _dismissLidOsd(markInterrupted) {
        const wasActive = this._lidOsdActive;
        this._clearLidOsdKeepalive();
        this._lidOsdActive = false;
        this._lidOsdPayload = null;
        if (markInterrupted)
            this._lidOsdInterrupted = true;

        if (wasActive) {
            const osd = Main.osdWindowManager;
            if (osd && typeof osd.hideAll === 'function') {
                this._showingLidOsd = true;
                try {
                    osd.hideAll();
                } catch (e) {
                    console.error('[librepods-next] Failed to hide OSD:', e);
                } finally {
                    this._showingLidOsd = false;
                }
            }
        }
    }

    _patchMethod(obj, prop, makeWrapper) {
        if (!obj || typeof obj[prop] !== 'function')
            return null;
        const hadOwn = Object.prototype.hasOwnProperty.call(obj, prop);
        const orig = obj[prop];
        const wrapper = makeWrapper(orig);
        obj[prop] = wrapper;
        return {obj, prop, orig, hadOwn, wrapper};
    }

    _restorePatch(patch) {
        if (!patch)
            return;
        const {obj, prop, orig, hadOwn, wrapper} = patch;
        try {
            if (obj[prop] === wrapper) {
                if (hadOwn)
                    obj[prop] = orig;
                else
                    delete obj[prop];
            }
        } catch (e) {
            console.error(`[librepods-next] Failed to restore ${prop}:`, e);
        }
    }

    _installOsdGuards() {
        const self = this;

        // Suppress automatic headphone/sink-switch volume OSD triggered by
        // OutputStreamSlider._portChanged() -> showOSD() while the lid-open
        // battery OSD is active. Manual panel volume scrolling goes through
        // _handleScroll() -> showOSD(), so let it pass through and interrupt.
        const volumeOutput = Main.panel?.statusArea?.quickSettings?._volumeOutput;
        const volumeSlider = volumeOutput?._output;
        if (volumeOutput && volumeSlider && volumeSlider !== this._volumeShowOsdPatch?.obj) {
            this._restorePatch(this._volumeShowOsdPatch);
            this._restorePatch(this._volumeScrollPatch);
            this._volumeShowOsdPatch = null;
            this._volumeScrollPatch = null;

            this._volumeScrollPatch = this._patchMethod(
                volumeOutput,
                '_handleScroll',
                orig => function (...args) {
                    const prev = self._inManualVolumeScroll;
                    self._inManualVolumeScroll = true;
                    try {
                        return orig.apply(this, args);
                    } finally {
                        self._inManualVolumeScroll = prev;
                    }
                }
            );

            this._volumeShowOsdPatch = this._patchMethod(
                volumeSlider,
                'showOSD',
                orig => function (...args) {
                    if (self._lidOsdActive && !self._inManualVolumeScroll)
                        return;
                    return orig.apply(this, args);
                }
            );
        }

        // Stop holding the lid-open OSD immediately when any other OSD is shown
        // (e.g. manual volume keys via gsd-media-keys -> ShowOSD, manual volume
        // scroll, brightness keys) or when OSDs are explicitly hidden, and do not
        // re-show while the lid remains open.
        const osd = Main.osdWindowManager;
        if (osd && osd !== this._osdShowPatch?.obj) {
            this._restorePatch(this._osdShowPatch);
            this._restorePatch(this._osdHideAllPatch);
            this._osdShowPatch = null;
            this._osdHideAllPatch = null;

            const showProp = typeof osd._showOsdWindow === 'function'
                ? '_showOsdWindow'
                : typeof osd.showAll === 'function'
                    ? 'showAll'
                    : 'show';

            this._osdShowPatch = this._patchMethod(
                osd,
                showProp,
                orig => function (...args) {
                    if (!self._showingLidOsd && self._lidOsdActive)
                        self._interruptLidOsd();
                    return orig.apply(this, args);
                }
            );

            if (typeof osd.hideAll === 'function') {
                this._osdHideAllPatch = this._patchMethod(
                    osd,
                    'hideAll',
                    orig => function (...args) {
                        if (!self._showingLidOsd && self._lidOsdActive)
                            self._interruptLidOsd();
                        return orig.apply(this, args);
                    }
                );
            }
        }
    }

    _restoreOsdGuards() {
        this._clearLidOsdKeepalive();
        this._restorePatch(this._volumeShowOsdPatch);
        this._restorePatch(this._volumeScrollPatch);
        this._restorePatch(this._osdShowPatch);
        this._restorePatch(this._osdHideAllPatch);
        this._volumeShowOsdPatch = null;
        this._volumeScrollPatch = null;
        this._osdShowPatch = null;
        this._osdHideAllPatch = null;
        this._lidOsdActive = false;
        this._lidOsdInterrupted = false;
        this._lidOsdPayload = null;
        this._showingLidOsd = false;
        this._inManualVolumeScroll = false;
    }

    _startLidOsd(payload) {
        const osd = Main.osdWindowManager;
        if (!osd)
            return;

        this._installOsdGuards();
        this._lidOsdPayload = payload;
        this._lidOsdActive = true;
        this._lidOsdInterrupted = false;
        this._renderLidOsd();
        if (this._lidOsdActive)
            this._startLidOsdKeepalive();
    }

    _renderLidOsd() {
        const osd = Main.osdWindowManager;
        const payload = this._lidOsdPayload;
        if (!osd || !payload)
            return;

        this._showingLidOsd = true;
        try {
            if (typeof osd.showAll === 'function')
                osd.showAll(payload.icon, payload.label, payload.level, payload.maxLevel);
            else if (typeof osd.show === 'function')
                osd.show(-1, payload.icon, payload.label, payload.level, payload.maxLevel);
        } catch (e) {
            this._clearLidOsdKeepalive();
            this._lidOsdActive = false;
            this._lidOsdPayload = null;
            console.error('[librepods-next] Failed to show OSD:', e);
        } finally {
            this._showingLidOsd = false;
        }
    }

    _fetchInitialState() {
        Gio.DBus.session.call(
            DBUS_NAME,
            DBUS_PATH,
            DBUS_IFACE,
            'GetStateJson',
            null,
            GLib.VariantType.new('(s)'),
            Gio.DBusCallFlags.NONE,
            2000,
            null,
            (conn, res) => {
                try {
                    const reply = conn.call_finish(res);
                    const [json] = reply.deepUnpack();
                    this._ingestJson(json);
                } catch (e) {
                    console.error('[librepods-next] GetStateJson failed:', e.message);
                }
            }
        );
    }

    _ingestJson(json) {
        try {
            const parsed = JSON.parse(json);
            this._state = {...defaultState(), ...parsed};
            this._applyState();
        } catch (e) {
            console.error('[librepods-next] Failed to parse state JSON:', e);
        }
    }

    _onRefreshClicked() {
        if (this._refreshing)
            return;
        this._refreshing = true;
        this._applyState();

        Gio.DBus.session.call(
            DBUS_NAME,
            DBUS_PATH,
            DBUS_IFACE,
            'RefreshConnection',
            null,
            GLib.VariantType.new('(b)'),
            Gio.DBusCallFlags.NONE,
            15000,
            null,
            (conn, res) => {
                this._refreshing = false;
                try {
                    conn.call_finish(res);
                } catch (e) {
                    console.error('[librepods-next] RefreshConnection failed:', e.message);
                }
                this._fetchInitialState();
            }
        );
    }

    _onModeClicked(modeId) {
        if (!this._state.connected || isListeningModeLocked(this._state))
            return;

        // Optimistic highlight so UI responds immediately
        this._state.listening_mode = modeId;
        this._applyState();

        Gio.DBus.session.call(
            DBUS_NAME,
            DBUS_PATH,
            DBUS_IFACE,
            'SetListeningMode',
            new GLib.Variant('(y)', [modeId]),
            null,
            Gio.DBusCallFlags.NONE,
            3000,
            null,
            (conn, res) => {
                try {
                    conn.call_finish(res);
                } catch (e) {
                    console.error(`[librepods-next] SetListeningMode(${modeId}) failed:`, e.message);
                    this._fetchInitialState();
                }
            }
        );
    }
}
