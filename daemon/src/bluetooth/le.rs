use crate::bluetooth::aacp::{BatteryComponent, BatteryInfo, BatteryStatus};
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::state::{AacpCaseSignal, LidClosedEvent, LidOpenedEvent, SharedState};
use crate::utils::{ah, get_devices_path, get_preferences_path};
use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
use aes::Aes128;
use bluer::monitor::{Monitor, MonitorEvent, Pattern};
use bluer::{Address, Session};
use futures::StreamExt;
use log::{debug, info, warn};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const APPLE_COMPANY_ID: u16 = 0x004C;
const PROXIMITY_PAIRING_PREFIX: u8 = 0x07;
const PROXIMITY_PAIRING_LENGTH: u8 = 0x19;
const PROXIMITY_PAIRING_PAIRED: u8 = 0x01;

/// Minimum interval between two emitted lid-open OSD popups for the same AirPods.
const LID_POPUP_COOLDOWN: Duration = Duration::from_secs(2);

/// Suppress initial lid-open frames briefly right after daemon startup.
const STARTUP_LID_GRACE: Duration = Duration::from_secs(2);

/// When NOT connected via AACP, BlueZ background scanning on hardware-offloaded
/// controllers can space repeat advertisements by ~5-11s while the lid stays open.
/// Use an 18s silence window so a continuously-open lid never falsely expires and
/// re-triggers, while still auto-closing when the lid shuts without a Closed frame.
const LID_SILENCE_CLOSE_TIMEOUT: Duration = Duration::from_secs(18);

/// Brief debounce for AACP `Case: Disconnected` before emitting `LidClosed`,
/// avoiding flicker from transient 100ms reconnect packets while closing within <1s.
const AACP_CASE_CLOSE_DEBOUNCE: Duration = Duration::from_millis(600);

/// Periodic watchdog tick for AACP close debounce and BLE silence close detection.
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(500);

/// Apple-like proximity gate (dBm). Desk / arm's-reach distance is typically
/// -35 to -72 dBm; across-the-room / backpack is typically <= -78 dBm.
/// If RSSI is unavailable (`None`), the gate passes to avoid false negatives.
const LID_POPUP_MIN_RSSI: i16 = -75;

/// Minimum interval between automatic Classic Bluetooth reconnect attempts per device.
const AUTO_CONNECT_COOLDOWN: Duration = Duration::from_secs(8);

/// Throttle D-Bus `ManufacturerData`/`RSSI` re-reads on rapid `DeviceFound` heartbeats.
const RECHECK_MIN_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Debug, Clone)]
struct ProximityFrame {
    is_headphone: bool,
    is_this_pod_in_case: bool,
    raw_lid_open: bool,
    lid_counter: u8,
    connection_state: u8,
    left_level: i32,
    right_level: i32,
    case_level: i32,
    decrypted_batteries: Option<Vec<BatteryInfo>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LidObservation {
    /// Valid in-case open-lid telemetry (or AirPods Max open).
    Open { counter: u8 },
    /// Valid in-case closed-lid telemetry (or AirPods Max closed).
    Closed { counter: u8 },
    /// Out-of-case earbud frame or missing case telemetry; ignore for lid state.
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LidEvalAction {
    None,
    EmitOpened,
    EmitClosed,
}

impl ProximityFrame {
    fn lid_observation(&self) -> LidObservation {
        if self.is_headphone {
            return if self.raw_lid_open {
                LidObservation::Open {
                    counter: self.lid_counter,
                }
            } else {
                LidObservation::Closed {
                    counter: self.lid_counter,
                }
            };
        }

        // For earbuds (AirPods / AirPods Pro), byte 8 only reflects the charging case
        // Hall sensor when the advertising earbud is physically inside the case.
        // Out-of-case earbuds commonly transmit 0x00 (which otherwise looks like
        // lid_open=true, counter=0) and cause false positives / counter ping-pong.
        if !self.is_this_pod_in_case {
            return LidObservation::Ignore;
        }

        if !self.raw_lid_open {
            return LidObservation::Closed {
                counter: self.lid_counter,
            };
        }

        // Require a valid case battery reading (not 0xFF / 0xF disconnected) before
        // treating an open-lid frame as authoritative, filtering out stale or partial
        // wake-up frames without case telemetry.
        if self.case_level >= 0 {
            LidObservation::Open {
                counter: self.lid_counter,
            }
        } else {
            LidObservation::Ignore
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LidTrackerEntry {
    is_open: bool,
    last_counter: u8,
    last_open_seen: Option<Instant>,
    last_emitted: Option<Instant>,
    emitted_for_current_open: bool,
    /// True while AACP confirms the charging case is actively reporting battery
    /// over L2CAP (which guarantees the lid is physically open with >=1 bud in case).
    aacp_case_open: bool,
    /// Timestamp when AACP reported `Case: Disconnected` while `is_open` was true.
    pending_aacp_close_since: Option<Instant>,
}

impl LidTrackerEntry {
    fn close_open_session(&mut self) -> bool {
        let should_emit_closed = self.is_open && self.emitted_for_current_open;
        self.is_open = false;
        self.emitted_for_current_open = false;
        self.last_open_seen = None;
        self.pending_aacp_close_since = None;
        should_emit_closed
    }

    fn expire_if_silent(&mut self, now: Instant) -> bool {
        if !self.is_open || self.aacp_case_open {
            return false;
        }
        if let Some(last_seen) = self.last_open_seen {
            if now.duration_since(last_seen) >= LID_SILENCE_CLOSE_TIMEOUT {
                return self.close_open_session();
            }
        }
        false
    }

    fn record_open_heartbeat(&mut self, now: Instant) -> bool {
        if self.is_open {
            if self.expire_if_silent(now) {
                return true;
            }
            if self.is_open {
                self.last_open_seen = Some(now);
            }
        }
        false
    }

    fn mark_closed_from_device_lost(&mut self) -> bool {
        if self.aacp_case_open {
            return false;
        }
        self.close_open_session()
    }

    fn on_aacp_case_open(&mut self, now: Instant) {
        self.aacp_case_open = true;
        self.pending_aacp_close_since = None;
        if self.is_open {
            self.last_open_seen = Some(now);
        }
    }

    fn on_aacp_case_closed(&mut self, now: Instant) {
        self.aacp_case_open = false;
        if self.is_open && self.pending_aacp_close_since.is_none() {
            self.pending_aacp_close_since = Some(now);
        }
    }

    fn on_aacp_disconnected(&mut self) -> bool {
        self.aacp_case_open = false;
        self.close_open_session()
    }

    fn tick_watchdog(&mut self, now: Instant) -> bool {
        if !self.aacp_case_open {
            if let Some(since) = self.pending_aacp_close_since {
                if now.duration_since(since) >= AACP_CASE_CLOSE_DEBOUNCE {
                    return self.close_open_session();
                }
            }
        }
        self.expire_if_silent(now)
    }

    fn evaluate(
        &mut self,
        obs: LidObservation,
        rssi: Option<i16>,
        now: Instant,
        startup_grace_active: bool,
    ) -> LidEvalAction {
        let expired_closed = self.expire_if_silent(now);

        match obs {
            LidObservation::Ignore => {
                if expired_closed {
                    LidEvalAction::EmitClosed
                } else {
                    LidEvalAction::None
                }
            }
            LidObservation::Closed { counter } => {
                self.last_counter = counter;
                let closed_now = self.close_open_session();
                if expired_closed || closed_now {
                    LidEvalAction::EmitClosed
                } else {
                    LidEvalAction::None
                }
            }
            LidObservation::Open { counter } => {
                let rssi_ok = rssi.map_or(true, |r| r >= LID_POPUP_MIN_RSSI);
                let cooldown_ok = self
                    .last_emitted
                    .map_or(true, |t| now.duration_since(t) >= LID_POPUP_COOLDOWN);

                if !self.is_open {
                    self.is_open = true;
                    self.last_counter = counter;
                    self.last_open_seen = Some(now);
                    self.pending_aacp_close_since = None;

                    if startup_grace_active {
                        self.emitted_for_current_open = true;
                        return LidEvalAction::None;
                    }
                    if !rssi_ok {
                        self.emitted_for_current_open = false;
                        return if expired_closed {
                            LidEvalAction::EmitClosed
                        } else {
                            LidEvalAction::None
                        };
                    }
                    if cooldown_ok {
                        self.emitted_for_current_open = true;
                        self.last_emitted = Some(now);
                        LidEvalAction::EmitOpened
                    } else {
                        self.emitted_for_current_open = true;
                        LidEvalAction::None
                    }
                } else {
                    self.last_open_seen = Some(now);

                    if !self.emitted_for_current_open {
                        if startup_grace_active {
                            self.emitted_for_current_open = true;
                            return LidEvalAction::None;
                        }
                        if rssi_ok && cooldown_ok {
                            self.last_counter = counter;
                            self.emitted_for_current_open = true;
                            self.last_emitted = Some(now);
                            return LidEvalAction::EmitOpened;
                        }
                        return LidEvalAction::None;
                    }

                    // Fast close->reopen where the brief closed frame was missed:
                    // only accept a strict +1 (mod 8) counter step so a stale/secondary
                    // RPA reporting a lower counter cannot cause ping-pong.
                    let forward_delta = (counter + 8 - self.last_counter) & 0x07;
                    if forward_delta == 1 && !startup_grace_active && rssi_ok && cooldown_ok {
                        self.last_counter = counter;
                        self.last_emitted = Some(now);
                        LidEvalAction::EmitOpened
                    } else {
                        LidEvalAction::None
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct RpaRuntimeState {
    airpods_mac: String,
    last_obs_open: bool,
    last_open_frame: Option<ProximityFrame>,
    last_rssi: Option<i16>,
    last_packet_at: Instant,
    last_poll_at: Option<Instant>,
}

fn decrypt(key: &[u8; 16], data: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(&Array::from(*key));
    let mut block = Array::from(*data);
    cipher.decrypt_block(&mut block);
    block.into()
}

fn verify_rpa(addr: &str, irk: &[u8; 16]) -> bool {
    let rpa: Vec<u8> = match addr
        .split(':')
        .map(|s| u8::from_str_radix(s, 16))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(mut v) if v.len() == 6 => {
            v.reverse();
            v
        }
        _ => return false,
    };
    let prand: [u8; 3] = match rpa[3..6].try_into() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let hash: [u8; 3] = match rpa[0..3].try_into() {
        Ok(h) => h,
        Err(_) => return false,
    };
    ah(irk, &prand) == hash
}

fn load_devices() -> HashMap<String, DeviceData> {
    std::fs::read_to_string(get_devices_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn resolve_saved_name(all_devices: &HashMap<String, DeviceData>, airpods_mac: &str) -> String {
    if let Some(dev) = all_devices.get(airpods_mac) {
        if let Some(DeviceInformation::AirPods(info)) = &dev.information {
            if !info.name.trim().is_empty() {
                return info.name.trim().to_string();
            }
        }
        if !dev.name.trim().is_empty() && !dev.name.eq_ignore_ascii_case(airpods_mac) {
            return dev.name.trim().to_string();
        }
    }
    "AirPods".to_string()
}

fn resolve_enc_key(
    all_devices: &HashMap<String, DeviceData>,
    airpods_mac: &str,
) -> Option<[u8; 16]> {
    all_devices
        .get(airpods_mac)
        .and_then(|d| match &d.information {
            Some(DeviceInformation::AirPods(info)) => hex::decode(&info.le_keys.enc_key)
                .ok()
                .and_then(|b| b.try_into().ok()),
            _ => None,
        })
}

fn parse_nibble_battery(nibble: u8) -> i32 {
    match nibble & 0x0F {
        0x0..=0x9 => i32::from(nibble & 0x0F) * 10,
        0xA..=0xE => 100,
        _ => -1,
    }
}

fn parse_ble_battery(component: BatteryComponent, raw: u8) -> BatteryInfo {
    if raw == 0xFF {
        BatteryInfo {
            component,
            level: 0,
            status: BatteryStatus::Disconnected,
        }
    } else {
        BatteryInfo {
            component,
            level: (raw & 0x7F).min(100),
            status: if (raw & 0x80) != 0 {
                BatteryStatus::Charging
            } else {
                BatteryStatus::NotCharging
            },
        }
    }
}

fn is_airpods_max_model(model_id: u16) -> bool {
    matches!(model_id, 0x0A20 | 0x1F20)
}

fn parse_proximity_frame(
    apple_data: &[u8],
    matched_enc_key: Option<[u8; 16]>,
) -> Option<ProximityFrame> {
    if apple_data.len() < 11 || apple_data[0] != PROXIMITY_PAIRING_PREFIX {
        return None;
    }

    let model_id = u16::from_be_bytes([apple_data[3], apple_data[4]]);
    let is_headphone = is_airpods_max_model(model_id);
    let status = apple_data[5];
    let primary_left = ((status >> 5) & 0x01) == 1;
    let is_flipped = !primary_left;
    let is_this_pod_in_case = (status & 0x40) != 0;

    // Coarse 10% unencrypted battery fallback.
    // Byte 6: lower nibble = primary pod, upper nibble = secondary pod
    // (when right is primary / is_flipped, left is upper and right is lower).
    // Byte 7: lower nibble = case battery (0xF = unavailable), upper nibble = charging flags.
    let pods_byte = apple_data[6];
    let left_nibble = if is_flipped {
        (pods_byte >> 4) & 0x0F
    } else {
        pods_byte & 0x0F
    };
    let right_nibble = if is_flipped {
        pods_byte & 0x0F
    } else {
        (pods_byte >> 4) & 0x0F
    };
    let mut left_level = parse_nibble_battery(left_nibble);
    let mut right_level = parse_nibble_battery(right_nibble);
    let mut case_level = parse_nibble_battery(apple_data[7] & 0x0F);

    let lid_indicator = apple_data[8];
    let lid_counter = lid_indicator & 0x07;
    let raw_lid_open = ((lid_indicator >> 3) & 0x01) == 0;
    let connection_state = apple_data[10];

    let mut decrypted_batteries: Option<Vec<BatteryInfo>> = None;
    if let Some(enc_key) = matched_enc_key {
        if apple_data.len() >= 27 {
            if let Ok(last_16) = <[u8; 16]>::try_from(&apple_data[apple_data.len() - 16..]) {
                let decrypted = decrypt(&enc_key, &last_16);
                let left_byte = decrypted[if is_flipped { 2 } else { 1 }];
                let right_byte = decrypted[if is_flipped { 1 } else { 2 }];
                let case_byte = decrypted[3];

                let left_info = parse_ble_battery(BatteryComponent::Left, left_byte);
                let right_info = parse_ble_battery(BatteryComponent::Right, right_byte);
                let case_info = parse_ble_battery(BatteryComponent::Case, case_byte);

                left_level = if left_info.status != BatteryStatus::Disconnected {
                    i32::from(left_info.level)
                } else {
                    -1
                };
                right_level = if right_info.status != BatteryStatus::Disconnected {
                    i32::from(right_info.level)
                } else {
                    -1
                };
                case_level = if case_info.status != BatteryStatus::Disconnected {
                    i32::from(case_info.level)
                } else {
                    -1
                };

                decrypted_batteries = Some(vec![left_info, right_info, case_info]);
            }
        }
    }

    Some(ProximityFrame {
        is_headphone,
        is_this_pod_in_case,
        raw_lid_open,
        lid_counter,
        connection_state,
        left_level,
        right_level,
        case_level,
        decrypted_batteries,
    })
}

fn emit_lid_closed_event(shared_state: &SharedState, airpods_mac: &str, reason: &str) {
    info!("BLE lid closed for {} ({})", airpods_mac, reason);
    shared_state.emit_lid_closed(LidClosedEvent {
        address: airpods_mac.to_string(),
    });
}

async fn maybe_emit_lid_from_frame(
    frame: &ProximityFrame,
    rssi: Option<i16>,
    airpods_mac: &str,
    fallback_name: &str,
    shared_state: &SharedState,
    lid_tracker: &Arc<Mutex<HashMap<String, LidTrackerEntry>>>,
    monitor_started_at: Instant,
) {
    let obs = frame.lid_observation();
    let now = Instant::now();
    let startup_grace_active = monitor_started_at.elapsed() < STARTUP_LID_GRACE;

    let action = {
        let mut tracker = lid_tracker.lock().await;
        let key = airpods_mac.to_uppercase();
        let entry = tracker.entry(key).or_default();
        entry.evaluate(obs, rssi, now, startup_grace_active)
    };

    match action {
        LidEvalAction::EmitOpened => {
            let snap = shared_state.get_snapshot().await;
            let display_name = if snap.connected
                && snap.address.eq_ignore_ascii_case(airpods_mac)
                && !snap.name.trim().is_empty()
            {
                snap.name.trim().to_string()
            } else {
                fallback_name.to_string()
            };

            info!(
                "BLE lid opened for {} ({}): case={}%, L={}%, R={}%, counter={}, rssi={:?}",
                display_name,
                airpods_mac,
                frame.case_level,
                frame.left_level,
                frame.right_level,
                frame.lid_counter,
                rssi
            );
            shared_state.emit_lid_opened(LidOpenedEvent {
                address: airpods_mac.to_string(),
                name: display_name,
                is_headphone: frame.is_headphone,
                case_battery: frame.case_level,
                left_battery: frame.left_level,
                right_battery: frame.right_level,
                lid_counter: frame.lid_counter,
            });
        }
        LidEvalAction::EmitClosed => {
            emit_lid_closed_event(shared_state, airpods_mac, "BLE closed frame");
        }
        LidEvalAction::None => {
            debug!(
                "BLE lid frame for {}: obs={:?}, in_case={}, raw_open={}, case={}%, counter={}, rssi={:?} -> suppressed",
                airpods_mac,
                obs,
                frame.is_this_pod_in_case,
                frame.raw_lid_open,
                frame.case_level,
                frame.lid_counter,
                rssi
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_manufacturer_data(
    data: &HashMap<u16, Vec<u8>>,
    rpa_addr: Address,
    rssi: Option<i16>,
    airpods_mac: &str,
    fallback_name: &str,
    matched_enc_key: Option<[u8; 16]>,
    shared_state: &SharedState,
    auto_connect_cooldown: &Arc<Mutex<HashMap<String, Instant>>>,
    lid_tracker: &Arc<Mutex<HashMap<String, LidTrackerEntry>>>,
    rpa_states: &Arc<Mutex<HashMap<Address, RpaRuntimeState>>>,
    monitor_started_at: Instant,
) {
    let Some(apple_data) = data.get(&APPLE_COMPANY_ID) else {
        return;
    };
    let Some(frame) = parse_proximity_frame(apple_data, matched_enc_key) else {
        return;
    };

    let obs = frame.lid_observation();
    let now = Instant::now();
    {
        let mut states = rpa_states.lock().await;
        let st = states
            .entry(rpa_addr)
            .or_insert_with(|| RpaRuntimeState {
                airpods_mac: airpods_mac.to_string(),
                last_obs_open: false,
                last_open_frame: None,
                last_rssi: rssi,
                last_packet_at: now,
                last_poll_at: None,
            });
        st.last_packet_at = now;
        if rssi.is_some() {
            st.last_rssi = rssi;
        }
        match obs {
            LidObservation::Open { .. } => {
                st.last_obs_open = true;
                st.last_open_frame = Some(frame.clone());
            }
            LidObservation::Closed { .. } | LidObservation::Ignore => {
                st.last_obs_open = false;
                st.last_open_frame = None;
            }
        }
    }

    maybe_emit_lid_from_frame(
        &frame,
        rssi,
        airpods_mac,
        fallback_name,
        shared_state,
        lid_tracker,
        monitor_started_at,
    )
    .await;

    // Trigger non-blocking auto-connect when the buds are awake and disconnected.
    let buds_awake = frame.is_headphone || frame.raw_lid_open || !frame.is_this_pod_in_case;
    if frame.connection_state == 0x00 && buds_awake {
        let already_connected = {
            let snap = shared_state.get_snapshot().await;
            snap.connected && snap.address.eq_ignore_ascii_case(airpods_mac)
        };
        if !already_connected {
            let preferences: HashMap<String, HashMap<String, bool>> =
                std::fs::read_to_string(get_preferences_path())
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
            let auto_connect = preferences
                .get(airpods_mac)
                .and_then(|prefs| prefs.get("autoConnect"))
                .copied()
                .unwrap_or(false);

            if auto_connect {
                let key = airpods_mac.to_uppercase();
                let should_connect = {
                    let mut cd = auto_connect_cooldown.lock().await;
                    let can_attempt = cd
                        .get(&key)
                        .map_or(true, |last| now.duration_since(*last) >= AUTO_CONNECT_COOLDOWN);
                    if can_attempt {
                        cd.insert(key, now);
                        true
                    } else {
                        false
                    }
                };

                if should_connect {
                    let target_mac = airpods_mac.to_string();
                    tokio::spawn(async move {
                        info!(
                            "BLE detected disconnected AirPods {}, attempting auto-connect",
                            target_mac
                        );
                        let _ = tokio::process::Command::new("bluetoothctl")
                            .arg("connect")
                            .arg(&target_mac)
                            .output()
                            .await;
                    });
                }
            }
        }
    }

    if let Some(batteries) = frame.decrypted_batteries {
        let has_any_valid_ble = batteries
            .iter()
            .any(|b| b.status != BatteryStatus::Disconnected);

        // Only mirror BLE battery updates for the currently active/connected device;
        // avoid overwriting valid AACP battery values with an all-disconnected BLE frame.
        shared_state
            .update(|snap| {
                if snap.connected
                    && snap.address.eq_ignore_ascii_case(airpods_mac)
                    && (has_any_valid_ble || snap.battery_primary < 0)
                {
                    snap.apply_battery_info(&batteries);
                }
            })
            .await;
    }
}

pub async fn start_le_monitor(shared_state: SharedState) -> bluer::Result<()> {
    let session = Session::new().await?;
    let adapter = session.default_adapter().await?;
    adapter.set_powered(true).await?;

    let pattern = Pattern {
        data_type: 0xFF,
        start_position: 0,
        // Match Apple (0x004C, LE) Proximity Pairing (0x07) paired AirPods frames (len 0x19, mode 0x01).
        // Even without controller-patterns offload, bluetoothd drops non-matching Apple BLE devices
        // (Nearby Info 0x10, Find My 0x12, iBeacon 0x02, Handoff 0x0C, etc.) before creating D-Bus
        // Device1 objects or broadcasting RSSI PropertiesChanged signals.
        content: vec![
            0x4C,
            0x00,
            PROXIMITY_PAIRING_PREFIX,
            PROXIMITY_PAIRING_LENGTH,
            PROXIMITY_PAIRING_PAIRED,
        ],
    };

    let mm = match adapter.monitor().await {
        Ok(m) => m,
        Err(e) => {
            warn!(
                "BlueZ AdvertisementMonitorManager1 unavailable ({}); skipping BLE lid monitor (enable Experimental = true in /etc/bluetooth/main.conf)",
                e
            );
            return Ok(());
        }
    };

    // Leave BlueZ RSSI threshold/timeout fields unset so BlueZ invokes DeviceFound
    // immediately (0s delay, sampling_period=All) on matching advertisements; we
    // perform proximity RSSI gating and lid-close detection locally using BLE + AACP.
    let mut monitor_handle = match mm
        .register(Monitor {
            monitor_type: bluer::monitor::Type::OrPatterns,
            patterns: Some(vec![pattern]),
            ..Default::default()
        })
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            warn!(
                "Failed to register BlueZ AdvertisementMonitor ({}); skipping BLE lid monitor (enable Experimental = true in /etc/bluetooth/main.conf)",
                e
            );
            return Ok(());
        }
    };

    info!("Started zero-polling BLE AirPods AdvertisementMonitor (pattern 4C00071901)");

    let monitor_started_at = Instant::now();
    let mut verified_macs: HashMap<Address, String> = HashMap::new();
    let mut failed_macs: HashSet<Address> = HashSet::new();
    let mut active_tasks: HashMap<Address, tokio::task::JoinHandle<()>> = HashMap::new();
    let auto_connect_cooldown = Arc::new(Mutex::new(HashMap::<String, Instant>::new()));
    let lid_tracker = Arc::new(Mutex::new(HashMap::<String, LidTrackerEntry>::new()));
    let rpa_states = Arc::new(Mutex::new(HashMap::<Address, RpaRuntimeState>::new()));

    let mut aacp_case_rx = shared_state.subscribe_aacp_case();
    let mut watchdog = tokio::time::interval(WATCHDOG_INTERVAL);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                let now = Instant::now();
                let closed_macs: Vec<String> = {
                    let mut tracker = lid_tracker.lock().await;
                    tracker
                        .iter_mut()
                        .filter_map(|(mac, entry)| {
                            if entry.tick_watchdog(now) {
                                Some(mac.clone())
                            } else {
                                None
                            }
                        })
                        .collect()
                };
                for mac in closed_macs {
                    emit_lid_closed_event(&shared_state, &mac, "lid close watchdog");
                }
            }
            aacp_res = aacp_case_rx.recv() => {
                if let Ok(signal) = aacp_res {
                    let now = Instant::now();
                    match signal {
                        AacpCaseSignal::CaseOpen { address } => {
                            let mut tracker = lid_tracker.lock().await;
                            let entry = tracker.entry(address.to_uppercase()).or_default();
                            entry.on_aacp_case_open(now);
                        }
                        AacpCaseSignal::CaseClosed { address } => {
                            let mut tracker = lid_tracker.lock().await;
                            if let Some(entry) = tracker.get_mut(&address.to_uppercase()) {
                                entry.on_aacp_case_closed(now);
                            }
                        }
                        AacpCaseSignal::Disconnected { address } => {
                            let emitted_closed = {
                                let mut tracker = lid_tracker.lock().await;
                                tracker
                                    .get_mut(&address.to_uppercase())
                                    .is_some_and(|entry| entry.on_aacp_disconnected())
                            };
                            if emitted_closed {
                                emit_lid_closed_event(&shared_state, &address, "AACP/BT disconnected");
                            }
                        }
                    }
                }
            }
            maybe_evt = monitor_handle.next() => {
                let Some(mevt) = maybe_evt else {
                    break;
                };
                match mevt {
                    MonitorEvent::DeviceLost(devid) => {
                        if let Some(handle) = active_tasks.remove(&devid.device) {
                            handle.abort();
                        }
                        let lost_mac = verified_macs.remove(&devid.device);
                        failed_macs.remove(&devid.device);

                        let now = Instant::now();
                        let still_has_open_rpa = {
                            let mut states = rpa_states.lock().await;
                            states.remove(&devid.device);
                            if let Some(ref mac) = lost_mac {
                                states.values().any(|st| {
                                    st.airpods_mac.eq_ignore_ascii_case(mac)
                                        && st.last_obs_open
                                        && now.duration_since(st.last_packet_at)
                                            < LID_SILENCE_CLOSE_TIMEOUT
                                })
                            } else {
                                false
                            }
                        };

                        if let Some(mac) = lost_mac {
                            if !still_has_open_rpa {
                                let emitted_closed = {
                                    let mut tracker = lid_tracker.lock().await;
                                    tracker
                                        .get_mut(&mac.to_uppercase())
                                        .is_some_and(|entry| entry.mark_closed_from_device_lost())
                                };
                                if emitted_closed {
                                    emit_lid_closed_event(&shared_state, &mac, "BLE DeviceLost");
                                }
                            }
                        }
                    }
                    MonitorEvent::DeviceFound(devid) => {
                        let addr = devid.device;
                        if failed_macs.contains(&addr) {
                            continue;
                        }

                        // When RSSI parameters are unset on the BlueZ AdvertisementMonitor, BlueZ
                        // invokes DeviceFound on matching advertisements. Use repeat DeviceFound
                        // events on an already-tracked RPA both as a zero-overhead lid-open
                        // heartbeat and to catch same-RPA lid re-opens whose ManufacturerData
                        // bytes didn't change.
                        if active_tasks
                            .get(&addr)
                            .is_some_and(|handle| !handle.is_finished())
                        {
                            if let Some(airpods_mac) = verified_macs.get(&addr).cloned() {
                                let now = Instant::now();
                                let (gap, last_obs_open, poll_allowed, cached_rssi) = {
                                    let mut states = rpa_states.lock().await;
                                    if let Some(st) = states.get_mut(&addr) {
                                        let gap = now.duration_since(st.last_packet_at);
                                        st.last_packet_at = now;
                                        let poll_allowed = st.last_poll_at.map_or(true, |t| {
                                            now.duration_since(t) >= RECHECK_MIN_INTERVAL
                                        });
                                        if gap >= LID_SILENCE_CLOSE_TIMEOUT {
                                            st.last_obs_open = false;
                                            st.last_open_frame = None;
                                        }
                                        (gap, st.last_obs_open, poll_allowed, st.last_rssi)
                                    } else {
                                        (LID_SILENCE_CLOSE_TIMEOUT, false, true, None)
                                    }
                                };

                                let (needs_recheck, expired_closed) = {
                                    let mut tracker = lid_tracker.lock().await;
                                    let key = airpods_mac.to_uppercase();
                                    if let Some(entry) = tracker.get_mut(&key) {
                                        if gap < LID_SILENCE_CLOSE_TIMEOUT && last_obs_open {
                                            let expired = entry.record_open_heartbeat(now);
                                            (!entry.emitted_for_current_open, expired)
                                        } else {
                                            let expired = entry.expire_if_silent(now);
                                            (!entry.is_open || !entry.emitted_for_current_open, expired)
                                        }
                                    } else {
                                        (true, false)
                                    }
                                };

                                if needs_recheck && poll_allowed {
                                    {
                                        let mut states = rpa_states.lock().await;
                                        if let Some(st) = states.get_mut(&addr) {
                                            st.last_poll_at = Some(now);
                                        }
                                    }
                                    if let Ok(dev) = adapter.device(addr) {
                                        let rssi = dev.rssi().await.ok().flatten().or(cached_rssi);
                                        if let Ok(Some(data)) = dev.manufacturer_data().await {
                                            let all_devices = load_devices();
                                            let fallback_name =
                                                resolve_saved_name(&all_devices, &airpods_mac);
                                            let matched_enc_key =
                                                resolve_enc_key(&all_devices, &airpods_mac);
                                            process_manufacturer_data(
                                                &data,
                                                addr,
                                                rssi,
                                                &airpods_mac,
                                                &fallback_name,
                                                matched_enc_key,
                                                &shared_state,
                                                &auto_connect_cooldown,
                                                &lid_tracker,
                                                &rpa_states,
                                                monitor_started_at,
                                            )
                                            .await;
                                        }
                                    }
                                } else if expired_closed {
                                    emit_lid_closed_event(
                                        &shared_state,
                                        &airpods_mac,
                                        "BLE silence timeout",
                                    );
                                }
                            }
                            continue;
                        }

                        let dev = match adapter.device(addr) {
                            Ok(d) => d,
                            Err(_) => continue,
                        };
                        let addr_str = addr.to_string();
                        let all_devices = load_devices();

                        let matched_airpods_mac = if let Some(mac) = verified_macs.get(&addr) {
                            Some(mac.clone())
                        } else {
                            let mut found_mac = None;
                            let mut has_any_irk = false;
                            for (airpods_mac, device_data) in &all_devices {
                                if device_data.type_ == DeviceType::AirPods {
                                    if let Some(DeviceInformation::AirPods(info)) =
                                        &device_data.information
                                    {
                                        if let Ok(irk_bytes) = hex::decode(&info.le_keys.irk) {
                                            if irk_bytes.len() == 16 {
                                                has_any_irk = true;
                                                let irk: [u8; 16] =
                                                    irk_bytes.as_slice().try_into().unwrap();
                                                if verify_rpa(&addr_str, &irk) {
                                                    info!(
                                                        "Matched BLE RPA {} to AirPods {}",
                                                        addr, airpods_mac
                                                    );
                                                    verified_macs
                                                        .insert(addr, airpods_mac.clone());
                                                    found_mac = Some(airpods_mac.clone());
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if found_mac.is_none() {
                                if has_any_irk {
                                    if failed_macs.len() > 2048 {
                                        failed_macs.clear();
                                    }
                                    failed_macs.insert(addr);
                                }
                                continue;
                            }
                            found_mac
                        };

                        let Some(airpods_mac) = matched_airpods_mac else {
                            continue;
                        };

                        let fallback_name = resolve_saved_name(&all_devices, &airpods_mac);
                        let matched_enc_key = resolve_enc_key(&all_devices, &airpods_mac);

                        let Ok(mut events) = dev.events().await else {
                            continue;
                        };

                        let initial_rssi = dev.rssi().await.ok().flatten();

                        // Capture the initial advertisement frame already cached on the Device before
                        // the PropertyChanged stream starts, so a fresh-RPA lid-open packet is not missed.
                        if let Ok(Some(initial_data)) = dev.manufacturer_data().await {
                            process_manufacturer_data(
                                &initial_data,
                                addr,
                                initial_rssi,
                                &airpods_mac,
                                &fallback_name,
                                matched_enc_key,
                                &shared_state,
                                &auto_connect_cooldown,
                                &lid_tracker,
                                &rpa_states,
                                monitor_started_at,
                            )
                            .await;
                        }

                        if let Some(old_handle) = active_tasks.remove(&addr) {
                            old_handle.abort();
                        }

                        let shared_state_clone = shared_state.clone();
                        let auto_connect_clone = Arc::clone(&auto_connect_cooldown);
                        let lid_tracker_clone = Arc::clone(&lid_tracker);
                        let rpa_states_clone = Arc::clone(&rpa_states);
                        let dev_clone = dev.clone();

                        let handle = tokio::spawn(async move {
                            while let Some(ev) = events.next().await {
                                match ev {
                                    bluer::DeviceEvent::PropertyChanged(
                                        bluer::DeviceProperty::ManufacturerData(data),
                                    ) => {
                                        let cached_rssi = {
                                            let states = rpa_states_clone.lock().await;
                                            states.get(&addr).and_then(|st| st.last_rssi)
                                        };
                                        let rssi =
                                            dev_clone.rssi().await.ok().flatten().or(cached_rssi);
                                        process_manufacturer_data(
                                            &data,
                                            addr,
                                            rssi,
                                            &airpods_mac,
                                            &fallback_name,
                                            matched_enc_key,
                                            &shared_state_clone,
                                            &auto_connect_clone,
                                            &lid_tracker_clone,
                                            &rpa_states_clone,
                                            monitor_started_at,
                                        )
                                        .await;
                                    }
                                    bluer::DeviceEvent::PropertyChanged(
                                        bluer::DeviceProperty::Rssi(rssi),
                                    ) => {
                                        let now = Instant::now();
                                        let (cached_open, silence_expired) = {
                                            let mut states = rpa_states_clone.lock().await;
                                            if let Some(st) = states.get_mut(&addr) {
                                                let gap = now.duration_since(st.last_packet_at);
                                                st.last_rssi = Some(rssi);
                                                st.last_packet_at = now;
                                                if gap >= LID_SILENCE_CLOSE_TIMEOUT {
                                                    st.last_obs_open = false;
                                                    st.last_open_frame = None;
                                                    (None, true)
                                                } else if st.last_obs_open {
                                                    (st.last_open_frame.clone(), false)
                                                } else {
                                                    (None, false)
                                                }
                                            } else {
                                                (None, false)
                                            }
                                        };

                                        if let Some(frame) = cached_open {
                                            maybe_emit_lid_from_frame(
                                                &frame,
                                                Some(rssi),
                                                &airpods_mac,
                                                &fallback_name,
                                                &shared_state_clone,
                                                &lid_tracker_clone,
                                                monitor_started_at,
                                            )
                                            .await;
                                        } else if silence_expired {
                                            if let Ok(Some(data)) =
                                                dev_clone.manufacturer_data().await
                                            {
                                                process_manufacturer_data(
                                                    &data,
                                                    addr,
                                                    Some(rssi),
                                                    &airpods_mac,
                                                    &fallback_name,
                                                    matched_enc_key,
                                                    &shared_state_clone,
                                                    &auto_connect_clone,
                                                    &lid_tracker_clone,
                                                    &rpa_states_clone,
                                                    monitor_started_at,
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        });
                        active_tasks.insert(addr, handle);
                    }
                    _ => {}
                }
            }
        }
    }

    for (_, handle) in active_tasks.drain() {
        handle.abort();
    }

    debug!("BLE AirPods AdvertisementMonitor stream ended");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_unencrypted_frame(
        model: [u8; 2],
        status: u8,
        pods_byte: u8,
        flags_and_case: u8,
        lid_indicator: u8,
    ) -> Vec<u8> {
        vec![
            PROXIMITY_PAIRING_PREFIX,
            PROXIMITY_PAIRING_LENGTH,
            PROXIMITY_PAIRING_PAIRED,
            model[0],
            model[1],
            status,
            pods_byte,
            flags_and_case,
            lid_indicator,
            0x00,
            0x00,
        ]
    }

    #[test]
    fn parses_unencrypted_nibbles_and_ignores_out_of_case_lid() {
        let out_of_case = make_unencrypted_frame([0x14, 0x20], 0x20, 0x97, 0x8F, 0x00);
        let frame = parse_proximity_frame(&out_of_case, None).unwrap();
        assert_eq!(frame.left_level, 70);
        assert_eq!(frame.right_level, 90);
        assert_eq!(frame.case_level, -1);
        assert_eq!(frame.lid_observation(), LidObservation::Ignore);

        let in_case_open = make_unencrypted_frame([0x14, 0x20], 0x75, 0xA9, 0x47, 0x01);
        let frame = parse_proximity_frame(&in_case_open, None).unwrap();
        assert_eq!(frame.case_level, 70);
        assert_eq!(frame.lid_observation(), LidObservation::Open { counter: 1 });

        let in_case_closed = make_unencrypted_frame([0x14, 0x20], 0x75, 0xA9, 0x0F, 0x09);
        let frame = parse_proximity_frame(&in_case_closed, None).unwrap();
        assert_eq!(
            frame.lid_observation(),
            LidObservation::Closed { counter: 1 }
        );
    }

    #[test]
    fn open_lid_never_retriggers_during_11s_scan_gaps_and_closes_on_aacp() {
        let mut entry = LidTrackerEntry::default();
        let t0 = Instant::now();

        // Lid opens
        assert_eq!(
            entry.evaluate(LidObservation::Open { counter: 1 }, Some(-51), t0, false),
            LidEvalAction::EmitOpened
        );
        entry.on_aacp_case_open(t0 + Duration::from_millis(500));

        // 10s, +5s, +11s sparse scan reports while lid stays open -> NEVER re-triggers
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-41),
                t0 + Duration::from_secs(10),
                false
            ),
            LidEvalAction::None
        );
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-41),
                t0 + Duration::from_secs(15),
                false
            ),
            LidEvalAction::None
        );
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-41),
                t0 + Duration::from_secs(26),
                false
            ),
            LidEvalAction::None
        );

        // Lid closes -> AACP reports Case Disconnected -> debounced close emits LidClosed
        let t_close = t0 + Duration::from_secs(37);
        entry.on_aacp_case_closed(t_close);
        assert!(!entry.tick_watchdog(t_close + Duration::from_millis(300)));
        assert!(entry.tick_watchdog(t_close + Duration::from_millis(700)));

        // Re-opening 5s later with SAME counter=1 triggers immediately
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-39),
                t_close + Duration::from_secs(5),
                false
            ),
            LidEvalAction::EmitOpened
        );
    }

    #[test]
    fn silence_resets_open_state_when_disconnected_from_aacp() {
        let mut entry = LidTrackerEntry::default();
        let t0 = Instant::now();

        assert_eq!(
            entry.evaluate(LidObservation::Open { counter: 1 }, Some(-55), t0, false),
            LidEvalAction::EmitOpened
        );
        // 11s scan gap while lid stays open -> still open, does not expire
        assert!(!entry.tick_watchdog(t0 + Duration::from_secs(11)));
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-54),
                t0 + Duration::from_secs(11),
                false
            ),
            LidEvalAction::None
        );
        // 19s silence after closing -> watchdog emits LidClosed
        assert!(entry.tick_watchdog(t0 + Duration::from_secs(30)));
        // Next open with same counter=1 fires cleanly
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-54),
                t0 + Duration::from_secs(41),
                false
            ),
            LidEvalAction::EmitOpened
        );
    }

    #[test]
    fn rssi_proximity_gate_defers_until_close() {
        let mut entry = LidTrackerEntry::default();
        let t0 = Instant::now();

        assert_eq!(
            entry.evaluate(LidObservation::Open { counter: 1 }, Some(-84), t0, false),
            LidEvalAction::None
        );
        assert_eq!(
            entry.evaluate(
                LidObservation::Open { counter: 1 },
                Some(-58),
                t0 + Duration::from_secs(1),
                false
            ),
            LidEvalAction::EmitOpened
        );
        assert_eq!(
            entry.evaluate(
                LidObservation::Closed { counter: 1 },
                Some(-58),
                t0 + Duration::from_secs(3),
                false
            ),
            LidEvalAction::EmitClosed
        );
    }
}
