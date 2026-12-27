use crate::bluetooth::aacp::{BatteryComponent, BatteryInfo, BatteryStatus};
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::state::SharedState;
use crate::utils::{ah, get_devices_path, get_preferences_path};
use aes::cipher::Array;
use aes::cipher::{BlockCipherDecrypt, KeyInit};
use aes::Aes128;
use bluer::monitor::{Monitor, MonitorEvent, Pattern};
use bluer::{Address, Session};
use futures::StreamExt;
use log::{debug, info};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Mutex;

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

pub async fn start_le_monitor(shared_state: SharedState) -> bluer::Result<()> {
    let session = Session::new().await?;
    let adapter = session.default_adapter().await?;
    adapter.set_powered(true).await?;

    let mut verified_macs: HashMap<Address, String> = HashMap::new();
    let mut failed_macs: HashSet<Address> = HashSet::new();
    let connecting_macs = Arc::new(Mutex::new(HashSet::<Address>::new()));

    let pattern = Pattern {
        data_type: 0xFF,
        start_position: 0,
        content: vec![0x4C, 0x00], // Apple manufacturer ID (0x004C)
    };

    let mm = adapter.monitor().await?;
    let mut monitor_handle = mm
        .register(Monitor {
            monitor_type: bluer::monitor::Type::OrPatterns,
            patterns: Some(vec![pattern]),
            ..Default::default()
        })
        .await?;

    debug!("Started BLE AirPods monitor");

    while let Some(mevt) = monitor_handle.next().await {
        if let MonitorEvent::DeviceFound(devid) = mevt {
            let dev = match adapter.device(devid.device) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let addr = dev.address();
            let addr_str = addr.to_string();
            let all_devices = load_devices();

            let matched_airpods_mac = if let Some(mac) = verified_macs.get(&addr) {
                Some(mac.clone())
            } else if failed_macs.contains(&addr) {
                continue;
            } else {
                let mut found_mac = None;
                for (airpods_mac, device_data) in &all_devices {
                    if device_data.type_ == DeviceType::AirPods {
                        if let Some(DeviceInformation::AirPods(info)) = &device_data.information {
                            if let Ok(irk_bytes) = hex::decode(&info.le_keys.irk) {
                                if irk_bytes.len() == 16 {
                                    let irk: [u8; 16] = irk_bytes.as_slice().try_into().unwrap();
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
                    failed_macs.insert(addr);
                    continue;
                }
                found_mac
            };

            let Some(airpods_mac) = matched_airpods_mac else {
                continue;
            };

            let matched_enc_key: Option<[u8; 16]> = all_devices
                .get(&airpods_mac)
                .and_then(|d| match &d.information {
                    Some(DeviceInformation::AirPods(info)) => hex::decode(&info.le_keys.enc_key)
                        .ok()
                        .and_then(|b| b.try_into().ok()),
                    _ => None,
                });

            let Ok(mut events) = dev.events().await else {
                continue;
            };
            let shared_state_clone = shared_state.clone();
            let connecting_macs_clone = Arc::clone(&connecting_macs);

            tokio::spawn(async move {
                while let Some(ev) = events.next().await {
                    let bluer::DeviceEvent::PropertyChanged(
                        bluer::DeviceProperty::ManufacturerData(data),
                    ) = ev
                    else {
                        continue;
                    };

                    let Some(enc_key) = matched_enc_key else {
                        continue;
                    };
                    let Some(apple_data) = data.get(&76) else {
                        continue;
                    };
                    if apple_data.len() <= 20 {
                        continue;
                    }

                    let last_16: [u8; 16] =
                        match apple_data[apple_data.len() - 16..].try_into() {
                            Ok(b) => b,
                            Err(_) => continue,
                        };
                    let decrypted = decrypt(&enc_key, &last_16);

                    let connection_state = apple_data[10];
                    if connection_state == 0x00 {
                        let preferences: HashMap<String, HashMap<String, bool>> =
                            std::fs::read_to_string(get_preferences_path())
                                .ok()
                                .and_then(|s| serde_json::from_str(&s).ok())
                                .unwrap_or_default();
                        let auto_connect = preferences
                            .get(&airpods_mac)
                            .and_then(|prefs| prefs.get("autoConnect"))
                            .copied()
                            .unwrap_or(false);

                        if auto_connect {
                            if let Ok(real_address) = Address::from_str(&addr_str) {
                                let mut cm = connecting_macs_clone.lock().await;
                                if cm.insert(real_address) {
                                    drop(cm);
                                    info!(
                                        "BLE detected disconnected AirPods {}, attempting auto-connect",
                                        airpods_mac
                                    );
                                    let _ = tokio::process::Command::new("bluetoothctl")
                                        .arg("connect")
                                        .arg(&airpods_mac)
                                        .output()
                                        .await;
                                    connecting_macs_clone.lock().await.remove(&real_address);
                                }
                            }
                        }
                    }

                    let status = apple_data[5] as usize;
                    let primary_left = (status >> 5) & 0x01 == 1;
                    let is_flipped = !primary_left;
                    let left_byte = decrypted[if is_flipped { 2 } else { 1 }];
                    let right_byte = decrypted[if is_flipped { 1 } else { 2 }];
                    let case_byte = decrypted[3];

                    let parse_ble_battery = |component: BatteryComponent, raw: u8| -> BatteryInfo {
                        if raw == 0xFF {
                            BatteryInfo {
                                component,
                                level: 0,
                                status: BatteryStatus::Disconnected,
                            }
                        } else {
                            BatteryInfo {
                                component,
                                level: raw & 0x7F,
                                status: if (raw & 0x80) != 0 {
                                    BatteryStatus::Charging
                                } else {
                                    BatteryStatus::NotCharging
                                },
                            }
                        }
                    };

                    let batteries = vec![
                        parse_ble_battery(BatteryComponent::Left, left_byte),
                        parse_ble_battery(BatteryComponent::Right, right_byte),
                        parse_ble_battery(BatteryComponent::Case, case_byte),
                    ];

                    let has_any_valid_ble = batteries
                        .iter()
                        .any(|b| b.status != BatteryStatus::Disconnected);

                    // Only mirror BLE battery updates for the currently active/connected device;
                    // avoid overwriting valid AACP battery values with an all-disconnected BLE frame.
                    shared_state_clone
                        .update(|snap| {
                            if snap.connected
                                && snap.address.eq_ignore_ascii_case(&airpods_mac)
                                && (has_any_valid_ble || snap.battery_primary < 0)
                            {
                                snap.apply_battery_info(&batteries);
                            }
                        })
                        .await;
                }
            });
        }
    }

    Ok(())
}
