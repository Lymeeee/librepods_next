use crate::bluetooth::aacp::{
    AACPEvent, AACPManager, AirPodsLEKeys, BatteryComponent, BatteryStatus,
    ControlCommandIdentifiers, ProximityKeyType, StemPressType,
};
use crate::media_controller::MediaController;
use crate::state::{load_auto_connect_pref, AacpCaseSignal, LocalAppSettings, SharedState};
use bluer::Address;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;
use tokio::time::{sleep, Duration};

pub type AutoRecoverTx = mpsc::UnboundedSender<(u64, Address)>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AirPodsInformation {
    pub name: String,
    pub model_number: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub version1: String,
    pub version2: String,
    pub hardware_revision: String,
    pub updater_identifier: String,
    pub left_serial_number: String,
    pub right_serial_number: String,
    pub version3: String,
    pub le_keys: AirPodsLEKeys,
}

pub struct AirPodsDevice {
    pub mac_address: Address,
    pub aacp_manager: AACPManager,
    tasks: Arc<Mutex<JoinSet<()>>>,
}

async fn connect_aacp_with_retry(aacp_manager: &mut AACPManager, mac_address: Address) -> bool {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 1..=MAX_ATTEMPTS {
        let started = std::time::Instant::now();
        if aacp_manager.connect(mac_address).await {
            return true;
        }
        if started.elapsed() >= Duration::from_secs(5) || attempt == MAX_ATTEMPTS {
            break;
        }
        warn!(
            "L2CAP connect attempt {}/{} to {} failed quickly; retrying in 500ms...",
            attempt, MAX_ATTEMPTS, mac_address
        );
        sleep(Duration::from_millis(500)).await;
    }
    false
}

async fn run_handshake(aacp_manager: &AACPManager, stem_control: bool) {
    if let Err(e) = aacp_manager.send_handshake().await {
        error!("Failed to send handshake: {}", e);
    }
    sleep(Duration::from_millis(300)).await;

    if let Err(e) = aacp_manager.send_set_feature_flags_packet().await {
        error!("Failed to set feature flags: {}", e);
    }
    sleep(Duration::from_millis(300)).await;

    if let Err(e) = aacp_manager.send_notification_request().await {
        error!("Failed to request notifications: {}", e);
    }
    sleep(Duration::from_millis(100)).await;

    if let Err(e) = aacp_manager.send_some_packet().await {
        error!("Failed to send init packet: {}", e);
    }
    if let Err(e) = aacp_manager
        .send_proximity_keys_request(vec![ProximityKeyType::Irk, ProximityKeyType::EncKey])
        .await
    {
        error!("Failed to request proximity keys: {}", e);
    }

    if stem_control {
        if let Err(e) = aacp_manager
            .send_control_command(ControlCommandIdentifiers::StemConfig, &[0x06])
            .await
        {
            error!("Failed to enable stem press detection: {}", e);
        }
    }
}

impl AirPodsDevice {
    pub async fn connect(
        mac_address: Address,
        initial_name: String,
        shared_state: SharedState,
        auto_recover_tx: Option<AutoRecoverTx>,
    ) -> Option<Self> {
        info!("Initializing AirPodsDevice for {} ({})", mac_address, initial_name);
        let mut aacp_manager = AACPManager::new();
        if !connect_aacp_with_retry(&mut aacp_manager, mac_address).await {
            error!("Failed to establish L2CAP connection to {}", mac_address);
            return None;
        }

        let addr_str = mac_address.to_string();
        let local_settings = LocalAppSettings::load();
        let auto_connect = load_auto_connect_pref(&addr_str);

        let local_mac = match bluer::Session::new().await {
            Ok(session) => match session.default_adapter().await {
                Ok(adapter) => adapter
                    .address()
                    .await
                    .map(|a| a.to_string())
                    .unwrap_or_default(),
                Err(_) => String::new(),
            },
            Err(_) => String::new(),
        };

        let media_controller = MediaController::new(
            addr_str.clone(),
            local_mac.clone(),
            local_settings.ear_detection_enabled,
            local_settings.disconnect_when_not_wearing,
        );

        let session_id = shared_state
            .set_active_session(
                addr_str.clone(),
                aacp_manager.clone(),
                media_controller.clone(),
            )
            .await;

        shared_state
            .update(|snap| {
                *snap = Default::default();
                snap.connected = true;
                snap.address = addr_str.clone();
                snap.name = initial_name.clone();
                snap.model = "AirPods".to_string();
                snap.stem_control = local_settings.stem_control;
                snap.ear_detection_enabled = local_settings.ear_detection_enabled;
                snap.disconnect_when_not_wearing = local_settings.disconnect_when_not_wearing;
                snap.auto_connect = auto_connect;
            })
            .await;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (command_tx, mut command_rx) =
            tokio::sync::mpsc::unbounded_channel::<(ControlCommandIdentifiers, Vec<u8>)>();
        aacp_manager.set_event_channel(tx).await;

        let tasks = Arc::new(Mutex::new(JoinSet::new()));

        // Control command writer task
        {
            let aacp_clone = aacp_manager.clone();
            tasks.lock().await.spawn(async move {
                while let Some((id, value)) = command_rx.recv().await {
                    if let Err(e) = aacp_clone.send_control_command(id, &value).await {
                        error!("Failed to send control command {:?}: {}", id, e);
                    }
                }
            });
        }

        // Playback takeover listener task
        {
            let mc_clone = media_controller.clone();
            let aacp_clone = aacp_manager.clone();
            let cmd_tx = command_tx.clone();
            tasks.lock().await.spawn(async move {
                mc_clone.playback_listener_loop(aacp_clone, cmd_tx).await;
            });
        }

        // OwnsConnection watcher
        {
            let (owns_tx, mut owns_rx) = tokio::sync::mpsc::unbounded_channel();
            aacp_manager
                .subscribe_to_control_command(ControlCommandIdentifiers::OwnsConnection, owns_tx)
                .await;
            let mc_clone = media_controller.clone();
            tasks.lock().await.spawn(async move {
                while let Some(value) = owns_rx.recv().await {
                    let owns = value.first().copied().unwrap_or(0) != 0;
                    if !owns {
                        info!("Lost connection ownership, pausing media");
                        mc_clone.pause_all_media().await;
                        mc_clone.deactivate_a2dp_profile().await;
                    }
                }
            });
        }

        // Main AACP event processor (started before handshake so replies apply immediately)
        {
            let aacp_clone = aacp_manager.clone();
            let mc_clone = media_controller.clone();
            let state_clone = shared_state.clone();
            let cmd_tx = command_tx.clone();
            let local_mac_events = local_mac.clone();
            let addr_events = addr_str.clone();
            tasks.lock().await.spawn(async move {
                while let Some(event) = rx.recv().await {
                    if !state_clone.is_active_session(session_id).await {
                        break;
                    }
                    match event {
                        AACPEvent::BatteryInfo(battery_info) => {
                            if let Some(case_info) = battery_info
                                .iter()
                                .find(|b| b.component == BatteryComponent::Case)
                            {
                                if case_info.status == BatteryStatus::Disconnected {
                                    state_clone.emit_aacp_case(AacpCaseSignal::CaseClosed {
                                        address: addr_events.clone(),
                                    });
                                } else {
                                    state_clone.emit_aacp_case(AacpCaseSignal::CaseOpen {
                                        address: addr_events.clone(),
                                    });
                                }
                            }
                            state_clone
                                .update(|snap| {
                                    snap.apply_battery_info(&battery_info);
                                })
                                .await;
                        }
                        AACPEvent::ControlCommand(status) => {
                            state_clone
                                .update(|snap| {
                                    snap.apply_control_command(status.identifier, &status.value);
                                })
                                .await;
                        }
                        AACPEvent::Information(info) => {
                            state_clone
                                .update(|snap| {
                                    snap.apply_info(&info);
                                })
                                .await;
                        }
                        AACPEvent::EarDetection(old_status, new_status) => {
                            state_clone
                                .update(|snap| {
                                    snap.apply_ear_detection(&new_status);
                                })
                                .await;
                            mc_clone.handle_ear_detection(old_status, new_status).await;
                        }
                        AACPEvent::ConversationalAwareness(status) => {
                            mc_clone.handle_conversational_awareness(status).await;
                        }
                        AACPEvent::ConnectedDevices(old_devices, new_devices) => {
                            if local_mac_events.is_empty() {
                                continue;
                            }
                            let new_devices_filtered = new_devices.iter().filter(|new_device| {
                                old_devices.iter().all(|o| o.mac != new_device.mac)
                                    && new_device.mac != local_mac_events
                            });
                            for device in new_devices_filtered {
                                let aacp_inner = aacp_clone.clone();
                                let local_mac_inner = local_mac_events.clone();
                                let device_mac_inner = device.mac.clone();
                                tokio::spawn(async move {
                                    let _ = aacp_inner
                                        .send_media_information_new_device(
                                            &local_mac_inner,
                                            &device_mac_inner,
                                        )
                                        .await;
                                    let _ = aacp_inner
                                        .send_add_tipi_device(&local_mac_inner, &device_mac_inner)
                                        .await;
                                });
                            }
                        }
                        AACPEvent::OwnershipToFalseRequest => {
                            let _ = cmd_tx
                                .send((ControlCommandIdentifiers::OwnsConnection, vec![0x00]));
                            mc_clone.pause_all_media().await;
                            mc_clone.deactivate_a2dp_profile().await;
                        }
                        AACPEvent::StemPress(press_type, _bud_type) => {
                            let enabled = state_clone.get_snapshot().await.stem_control;
                            if enabled {
                                match press_type {
                                    StemPressType::DoublePress => mc_clone.next_track().await,
                                    StemPressType::TriplePress => {
                                        mc_clone.previous_track().await
                                    }
                                    _ => {}
                                }
                            }
                        }
                        AACPEvent::Disconnected => {
                            info!("AACP link disconnected for {}", addr_events);
                            if state_clone.clear_active_session_if_id(session_id).await {
                                state_clone.emit_aacp_case(AacpCaseSignal::Disconnected {
                                    address: addr_events.clone(),
                                });
                                state_clone
                                    .update(|snap| {
                                        *snap = Default::default();
                                    })
                                    .await;
                            }
                            break;
                        }
                        other => {
                            debug!("Unhandled AACP event: {:?}", other);
                        }
                    }
                }
            });
        }

        // Perform AAP handshake sequence
        run_handshake(&aacp_manager, local_settings.stem_control).await;

        // Post-connect refresh / battery telemetry watchdog:
        // 1) For an initial connection (auto_recover_tx is Some), wait briefly for ACL/profile
        //    negotiation to settle and then unconditionally trigger a one-shot full L2CAP + AAP
        //    session refresh — even if battery telemetry already arrived (BLE or partial AACP
        //    can populate battery while ear detection / listening mode state is still stale).
        // 2) For the refreshed session (auto_recover_tx is None), keep the battery telemetry
        //    watchdog: retry handshake after 2s if missing, and mark battery_read_failed after
        //    2.5s more so the UI offers manual refresh.
        {
            let aacp_clone = aacp_manager.clone();
            let state_clone = shared_state.clone();
            let stem_ctrl = local_settings.stem_control;
            tasks.lock().await.spawn(async move {
                sleep(Duration::from_secs(2)).await;
                if !state_clone.is_active_session(session_id).await {
                    return;
                }
                let snap = state_clone.get_snapshot().await;

                if let Some(tx) = auto_recover_tx {
                    info!(
                        "Triggering unconditional post-connect full state refresh for {}",
                        snap.address
                    );
                    let _ = tx.send((session_id, mac_address));
                    return;
                }

                if snap.battery_primary >= 0 {
                    return;
                }

                warn!(
                    "No AirPods battery telemetry received within 2s for {}; re-running AAP handshake",
                    snap.address
                );
                run_handshake(&aacp_clone, stem_ctrl).await;

                sleep(Duration::from_millis(2500)).await;
                if !state_clone.is_active_session(session_id).await {
                    return;
                }
                let snap = state_clone.get_snapshot().await;
                if snap.battery_primary >= 0 {
                    return;
                }

                warn!(
                    "Battery telemetry still unavailable for {} after recovery; marking battery_read_failed",
                    snap.address
                );
                state_clone
                    .update(|s| {
                        if s.connected && s.battery_primary < 0 {
                            s.battery_read_failed = true;
                        }
                    })
                    .await;
            });
        }

        Some(Self {
            mac_address,
            aacp_manager,
            tasks,
        })
    }

    pub async fn shutdown(&self) {
        info!("Shutting down AirPodsDevice for {}", self.mac_address);
        // Abort internal event tasks before closing L2CAP so a local reconnect/refresh
        // shutdown never emits a spurious remote AACPEvent::Disconnected signal.
        self.tasks.lock().await.shutdown().await;
        self.aacp_manager.disconnect().await;
    }
}
