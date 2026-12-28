use crate::bluetooth::aacp::{BatteryComponent, BatteryInfo, BatteryStatus};
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::state::{LidOpenedEvent, SharedState};
use crate::utils::{ah, get_devices_path, get_preferences_path};
use aes::cipher::Array;
use aes::cipher::{BlockCipherDecrypt, KeyInit};
use aes::Aes128;
use bluer::monitor::{Monitor, MonitorEvent, Pattern};
use bluer::{Address, Session};
use futures::StreamExt;
use log::{debug, info, warn};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const APPLE_COMPANY_ID: u16 = 0x004C;
const PROXIMITY_PAIRING_PREFIX: u8 = 0x07;
const PROXIMITY_PAIRING_LENGTH: u8 = 0x19;
const PROXIMITY_PAIRING_PAIRED: u8 = 0x01;
const LID_POPUP_COOLDOWN: Duration = Duration::from_secs(4);
const STARTUP_LID_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
struct LidTrackerEntry {
    last_open: bool,
    last_counter: u8,
    last_emitted: Option<Instant>,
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

#[allow(clippy::too_many_arguments)]
async fn process_manufacturer_data(
    data: &HashMap<u16, Vec<u8>>,
    addr_str: &str,
    airpods_mac: &str,
    fallback_name: &str,
    matched_enc_key: Option<[u8; 16]>,
    shared_state: &SharedState,
    connecting_macs: &Arc<Mutex<HashSet<Address>>>,
    lid_tracker: &Arc<Mutex<HashMap<String, LidTrackerEntry>>>,
    monitor_started_at: Instant,
) {
    let Some(apple_data) = data.get(&APPLE_COMPANY_ID) else {
        return;
    };
    if apple_data.len() < 11 || apple_data[0] != PROXIMITY_PAIRING_PREFIX {
        return;
    }

    let model_id = u16::from_be_bytes([apple_data[3], apple_data[4]]);
    let is_headphone = is_airpods_max_model(model_id);
    let status = apple_data[5];
    let primary_left = ((status >> 5) & 0x01) == 1;
    let is_flipped = !primary_left;

    // Coarse 10% unencrypted battery fallback
    let pods_byte = apple_data[6];
    let upper_nibble = (pods_byte >> 4) & 0x0F;
    let lower_nibble = pods_byte & 0x0F;
    let mut left_level = parse_nibble_battery(if primary_left {
        upper_nibble
    } else {
        lower_nibble
    });
    let mut right_level = parse_nibble_battery(if primary_left {
        lower_nibble
    } else {
        upper_nibble
    });
    let mut case_level = parse_nibble_battery((apple_data[7] >> 4) & 0x0F);

    let lid_indicator = apple_data[8];
    let lid_counter = lid_indicator & 0x07;
    let lid_open = ((lid_indicator >> 3) & 0x01) == 0;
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

                if left_info.status != BatteryStatus::Disconnected {
                    left_level = i32::from(left_info.level);
                }
                if right_info.status != BatteryStatus::Disconnected {
                    right_level = i32::from(right_info.level);
                }
                if case_info.status != BatteryStatus::Disconnected {
                    case_level = i32::from(case_info.level);
                }

                decrypted_batteries = Some(vec![left_info, right_info, case_info]);
            }
        }
    }

    // Detect lid-open event for native GNOME Shell OSD notification
    let should_emit_lid = {
        let mut tracker = lid_tracker.lock().await;
        let key = airpods_mac.to_uppercase();
        let now = Instant::now();
        if let Some(entry) = tracker.get_mut(&key) {
            let became_open = !entry.last_open && lid_open;
            let counter_changed = entry.last_open && lid_open && entry.last_counter != lid_counter;
            entry.last_open = lid_open;
            entry.last_counter = lid_counter;
            let cooldown_ok = entry
                .last_emitted
                .map_or(true, |t| now.duration_since(t) >= LID_POPUP_COOLDOWN);
            if (became_open || counter_changed) && cooldown_ok {
                entry.last_emitted = Some(now);
                true
            } else {
                false
            }
        } else {
            let emit_initial = lid_open && monitor_started_at.elapsed() >= STARTUP_LID_GRACE;
            tracker.insert(
                key,
                LidTrackerEntry {
                    last_open: lid_open,
                    last_counter: lid_counter,
                    last_emitted: if emit_initial { Some(now) } else { None },
                },
            );
            emit_initial
        }
    };

    if should_emit_lid {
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
            "BLE lid opened for {} ({}): case={}%, L={}%, R={}%, counter={}",
            display_name, airpods_mac, case_level, left_level, right_level, lid_counter
        );
        shared_state.emit_lid_opened(LidOpenedEvent {
            address: airpods_mac.to_string(),
            name: display_name,
            is_headphone,
            case_battery: case_level,
            left_battery: left_level,
            right_battery: right_level,
            lid_counter,
        });
    }

    if connection_state == 0x00 {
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
            if let Ok(real_address) = Address::from_str(addr_str) {
                let mut cm = connecting_macs.lock().await;
                if cm.insert(real_address) {
                    drop(cm);
                    info!(
                        "BLE detected disconnected AirPods {}, attempting auto-connect",
                        airpods_mac
                    );
                    let _ = tokio::process::Command::new("bluetoothctl")
                        .arg("connect")
                        .arg(airpods_mac)
                        .output()
                        .await;
                    connecting_macs.lock().await.remove(&real_address);
                }
            }
        }
    }

    if let Some(batteries) = decrypted_batteries {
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
    let connecting_macs = Arc::new(Mutex::new(HashSet::<Address>::new()));
    let lid_tracker = Arc::new(Mutex::new(HashMap::<String, LidTrackerEntry>::new()));

    while let Some(mevt) = monitor_handle.next().await {
        match mevt {
            MonitorEvent::DeviceLost(devid) => {
                if let Some(handle) = active_tasks.remove(&devid.device) {
                    handle.abort();
                }
                verified_macs.remove(&devid.device);
                failed_macs.remove(&devid.device);
            }
            MonitorEvent::DeviceFound(devid) => {
                let addr = devid.device;
                if failed_macs.contains(&addr) {
                    continue;
                }
                if active_tasks
                    .get(&addr)
                    .is_some_and(|handle| !handle.is_finished())
                {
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
                            if let Some(DeviceInformation::AirPods(info)) = &device_data.information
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
                                            verified_macs.insert(addr, airpods_mac.clone());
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
                let matched_enc_key: Option<[u8; 16]> =
                    all_devices
                        .get(&airpods_mac)
                        .and_then(|d| match &d.information {
                            Some(DeviceInformation::AirPods(info)) => {
                                hex::decode(&info.le_keys.enc_key)
                                    .ok()
                                    .and_then(|b| b.try_into().ok())
                            }
                            _ => None,
                        });

                let Ok(mut events) = dev.events().await else {
                    continue;
                };

                // Capture the initial advertisement frame already cached on the Device before
                // the PropertyChanged stream starts, so a fresh-RPA lid-open packet is not missed.
                if let Ok(Some(initial_data)) = dev.manufacturer_data().await {
                    process_manufacturer_data(
                        &initial_data,
                        &addr_str,
                        &airpods_mac,
                        &fallback_name,
                        matched_enc_key,
                        &shared_state,
                        &connecting_macs,
                        &lid_tracker,
                        monitor_started_at,
                    )
                    .await;
                }

                if let Some(old_handle) = active_tasks.remove(&addr) {
                    old_handle.abort();
                }

                let shared_state_clone = shared_state.clone();
                let connecting_macs_clone = Arc::clone(&connecting_macs);
                let lid_tracker_clone = Arc::clone(&lid_tracker);

                let handle = tokio::spawn(async move {
                    while let Some(ev) = events.next().await {
                        let bluer::DeviceEvent::PropertyChanged(
                            bluer::DeviceProperty::ManufacturerData(data),
                        ) = ev
                        else {
                            continue;
                        };

                        process_manufacturer_data(
                            &data,
                            &addr_str,
                            &airpods_mac,
                            &fallback_name,
                            matched_enc_key,
                            &shared_state_clone,
                            &connecting_macs_clone,
                            &lid_tracker_clone,
                            monitor_started_at,
                        )
                        .await;
                    }
                });
                active_tasks.insert(addr, handle);
            }
            _ => {}
        }
    }

    for (_, handle) in active_tasks.drain() {
        handle.abort();
    }

    debug!("BLE AirPods AdvertisementMonitor stream ended");
    Ok(())
}
