use crate::bluetooth::aacp::ControlCommandIdentifiers;
use crate::devices::enums::AirPodsNoiseControlMode;
use crate::state::{save_auto_connect_pref, LocalAppSettings, SharedState};
use log::{info, warn};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, Duration};
use zbus::object_server::SignalEmitter;
use zbus::{connection, interface, Connection};

pub const DBUS_BUS_NAME: &str = "cn.lyme.LibrePodsNext.Daemon";
pub const DBUS_OBJECT_PATH: &str = "/cn/lyme/LibrePodsNext/Daemon";

pub type RefreshTx = mpsc::UnboundedSender<oneshot::Sender<Result<bool, String>>>;

pub struct LibrePodsManagerInterface {
    state: SharedState,
    refresh_tx: RefreshTx,
}

#[interface(name = "cn.lyme.LibrePodsNext.Daemon")]
impl LibrePodsManagerInterface {
    /// Returns the full AirPods state snapshot serialized as JSON.
    async fn get_state_json(&self) -> String {
        let snap = self.state.get_snapshot().await;
        serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string())
    }

    /// Re-scans BlueZ for connected AirPods and performs a fresh L2CAP + AAP handshake.
    /// Returns true if connected AirPods were found and refreshed, false if none are connected.
    async fn refresh_connection(&self) -> zbus::fdo::Result<bool> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.refresh_tx
            .send(reply_tx)
            .map_err(|_| zbus::fdo::Error::Failed("Daemon event loop unavailable".to_string()))?;

        match reply_rx.await {
            Ok(Ok(connected)) => Ok(connected),
            Ok(Err(msg)) => Err(zbus::fdo::Error::Failed(msg)),
            Err(_) => Err(zbus::fdo::Error::Failed(
                "Refresh request cancelled".to_string(),
            )),
        }
    }

    /// Sets AirPods listening mode:
    /// 1 = Off, 2 = Noise Cancellation, 3 = Transparency, 4 = Adaptive
    async fn set_listening_mode(&self, mode: u8) -> zbus::fdo::Result<()> {
        let Some(parsed) = AirPodsNoiseControlMode::from_byte(mode) else {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Invalid listening mode {}; expected 1..=4",
                mode
            )));
        };

        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };

        let snap = self.state.get_snapshot().await;
        if snap.is_listening_mode_locked() && parsed != AirPodsNoiseControlMode::Transparency {
            return Err(zbus::fdo::Error::Failed(
                "Listening mode is locked to Transparency while wearing one earbud".to_string(),
            ));
        }

        // AirPods Pro 2 / AirPods 4 newer firmware blocks Off mode unless AllowOffOption is enabled.
        if parsed == AirPodsNoiseControlMode::Off {
            if !snap.allow_off_mode {
                info!("Enabling AllowOffOption before switching to Off listening mode");
                if let Err(e) = aacp
                    .send_control_command(ControlCommandIdentifiers::AllowOffOption, &[0x01])
                    .await
                {
                    warn!("Failed to enable AllowOffOption: {}", e);
                } else {
                    self.state
                        .update(|s| {
                            s.allow_off_mode = true;
                        })
                        .await;
                    sleep(Duration::from_millis(60)).await;
                }
            }
        }

        aacp.send_control_command(ControlCommandIdentifiers::ListeningMode, &[parsed.to_byte()])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set listening mode: {}", e)))?;

        self.state
            .update(|s| {
                s.listening_mode = parsed.to_byte();
            })
            .await;

        Ok(())
    }

    /// Bitmask of modes cycled by press-and-hold:
    /// 0x01=Off, 0x02=ANC, 0x04=Transparency, 0x08=Adaptive
    async fn set_listening_mode_cycle_mask(&self, mask: u8) -> zbus::fdo::Result<()> {
        let sanitized = mask & 0x0F;
        if sanitized.count_ones() < 2 {
            return Err(zbus::fdo::Error::InvalidArgs(
                "At least two listening modes must remain enabled in cycle".to_string(),
            ));
        }
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        aacp.send_control_command(ControlCommandIdentifiers::ListeningModeConfigs, &[sanitized])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set mode cycle: {}", e)))?;
        self.state
            .update(|s| {
                s.listening_mode_cycle_mask = sanitized;
            })
            .await;
        Ok(())
    }

    async fn set_allow_off_mode(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::AllowOffOption, &[byte])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set allow off mode: {}", e)))?;
        self.state
            .update(|s| {
                s.allow_off_mode = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_conversation_awareness(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::ConversationDetectConfig, &[byte])
            .await
            .map_err(|e| {
                zbus::fdo::Error::Failed(format!("Failed to set conversation awareness: {}", e))
            })?;
        self.state
            .update(|s| {
                s.conversation_awareness = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_personalized_volume(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::AdaptiveVolumeConfig, &[byte])
            .await
            .map_err(|e| {
                zbus::fdo::Error::Failed(format!("Failed to set personalized volume: {}", e))
            })?;
        self.state
            .update(|s| {
                s.personalized_volume = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_one_bud_anc(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::OneBudAncMode, &[byte])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set one-bud ANC: {}", e)))?;
        self.state
            .update(|s| {
                s.one_bud_anc = enabled;
            })
            .await;
        Ok(())
    }

    /// UI level 0..=100 (wire byte is inverted: 100 - level)
    async fn set_adaptive_noise_level(&self, level: u8) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let clamped = level.min(100);
        let wire = 100u8.saturating_sub(clamped);
        aacp.send_control_command(ControlCommandIdentifiers::AutoAncStrength, &[wire])
            .await
            .map_err(|e| {
                zbus::fdo::Error::Failed(format!("Failed to set adaptive noise level: {}", e))
            })?;
        self.state
            .update(|s| {
                s.adaptive_noise_level = clamped;
            })
            .await;
        Ok(())
    }

    /// 0 = Automatic, 1 = Always Right, 2 = Always Left
    async fn set_mic_mode(&self, mode: u8) -> zbus::fdo::Result<()> {
        if mode > 2 {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Invalid mic mode {}; expected 0..=2",
                mode
            )));
        }
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        aacp.send_control_command(ControlCommandIdentifiers::MicMode, &[mode])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set mic mode: {}", e)))?;
        self.state
            .update(|s| {
                s.mic_mode = mode;
            })
            .await;
        Ok(())
    }

    async fn set_volume_swipe(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::VolumeSwipeMode, &[byte])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set volume swipe: {}", e)))?;
        self.state
            .update(|s| {
                s.volume_swipe = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_in_case_tone(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::InCaseToneConfig, &[byte])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set in-case tone: {}", e)))?;
        self.state
            .update(|s| {
                s.in_case_tone = enabled;
            })
            .await;
        Ok(())
    }

    /// 15..=100 (wire bytes: [level, 0x50])
    async fn set_chime_volume(&self, volume: u8) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let clamped = volume.clamp(15, 100);
        aacp.send_control_command(ControlCommandIdentifiers::ChimeVolume, &[clamped, 0x50])
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set chime volume: {}", e)))?;
        self.state
            .update(|s| {
                s.chime_volume = clamped;
            })
            .await;
        Ok(())
    }

    async fn set_hearing_aid(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let aid_val: [u8; 2] = if enabled { [0x01, 0x01] } else { [0x01, 0x02] };
        let assist_val: u8 = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::HearingAid, &aid_val)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to set hearing aid: {}", e)))?;
        let _ = aacp
            .send_control_command(ControlCommandIdentifiers::HearingAssistConfig, &[assist_val])
            .await;
        self.state
            .update(|s| {
                s.hearing_aid = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_sleep_detection(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        let byte = if enabled { 0x01 } else { 0x02 };
        aacp.send_control_command(ControlCommandIdentifiers::SleepDetectionConfig, &[byte])
            .await
            .map_err(|e| {
                zbus::fdo::Error::Failed(format!("Failed to set sleep detection: {}", e))
            })?;
        self.state
            .update(|s| {
                s.sleep_detection = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_stem_control(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let mut settings = LocalAppSettings::load();
        settings.stem_control = enabled;
        settings.save();

        if let Some(aacp) = self.state.get_active_aacp().await {
            let mask = if enabled { 0x06 } else { 0x00 };
            if let Err(e) = aacp
                .send_control_command(ControlCommandIdentifiers::StemConfig, &[mask])
                .await
            {
                warn!("Failed to update StemConfig on AirPods: {}", e);
            }
        }
        self.state
            .update(|s| {
                s.stem_control = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_ear_detection_enabled(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let mut settings = LocalAppSettings::load();
        settings.ear_detection_enabled = enabled;
        settings.save();

        if let Some(mc) = self.state.get_active_media_controller().await {
            mc.set_ear_detection_enabled(enabled).await;
        }
        if let Some(aacp) = self.state.get_active_aacp().await {
            let byte = if enabled { 0x01 } else { 0x02 };
            let _ = aacp
                .send_control_command(ControlCommandIdentifiers::EarDetectionConfig, &[byte])
                .await;
        }
        self.state
            .update(|s| {
                s.ear_detection_enabled = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_disconnect_when_not_wearing(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let mut settings = LocalAppSettings::load();
        settings.disconnect_when_not_wearing = enabled;
        settings.save();

        if let Some(mc) = self.state.get_active_media_controller().await {
            mc.set_disconnect_when_not_wearing(enabled).await;
        }
        self.state
            .update(|s| {
                s.disconnect_when_not_wearing = enabled;
            })
            .await;
        Ok(())
    }

    async fn set_auto_connect(&self, enabled: bool) -> zbus::fdo::Result<()> {
        let snap = self.state.get_snapshot().await;
        if snap.address.is_empty() {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        }
        save_auto_connect_pref(&snap.address, enabled);
        self.state
            .update(|s| {
                s.auto_connect = enabled;
            })
            .await;
        Ok(())
    }

    async fn rename(&self, name: String) -> zbus::fdo::Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "Name must not be empty".to_string(),
            ));
        }
        let Some(aacp) = self.state.get_active_aacp().await else {
            return Err(zbus::fdo::Error::Failed("No AirPods connected".to_string()));
        };
        aacp.send_rename_packet(trimmed)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("Failed to rename AirPods: {}", e)))?;
        self.state
            .update(|s| {
                s.name = trimmed.to_string();
            })
            .await;
        Ok(())
    }

    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.state.get_snapshot().await.connected
    }

    #[zbus(property)]
    async fn address(&self) -> String {
        self.state.get_snapshot().await.address
    }

    #[zbus(property)]
    async fn name(&self) -> String {
        self.state.get_snapshot().await.name
    }

    #[zbus(property)]
    async fn model(&self) -> String {
        self.state.get_snapshot().await.model
    }

    #[zbus(property)]
    async fn battery_primary(&self) -> i32 {
        self.state.get_snapshot().await.battery_primary
    }

    #[zbus(property)]
    async fn primary_charging(&self) -> bool {
        self.state.get_snapshot().await.primary_charging
    }

    #[zbus(property)]
    async fn battery_left(&self) -> i32 {
        self.state.get_snapshot().await.battery_left.level
    }

    #[zbus(property)]
    async fn battery_right(&self) -> i32 {
        self.state.get_snapshot().await.battery_right.level
    }

    #[zbus(property)]
    async fn battery_case(&self) -> i32 {
        self.state.get_snapshot().await.battery_case.level
    }

    #[zbus(property)]
    async fn battery_headphone(&self) -> i32 {
        self.state.get_snapshot().await.battery_headphone.level
    }

    #[zbus(property)]
    async fn listening_mode(&self) -> u8 {
        self.state.get_snapshot().await.listening_mode
    }

    #[zbus(property)]
    async fn allow_off_mode(&self) -> bool {
        self.state.get_snapshot().await.allow_off_mode
    }

    #[zbus(property)]
    async fn conversation_awareness(&self) -> bool {
        self.state.get_snapshot().await.conversation_awareness
    }

    #[zbus(property)]
    async fn personalized_volume(&self) -> bool {
        self.state.get_snapshot().await.personalized_volume
    }

    #[zbus(signal)]
    async fn state_changed(emitter: &SignalEmitter<'_>, state_json: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn lid_opened(emitter: &SignalEmitter<'_>, event_json: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn lid_closed(emitter: &SignalEmitter<'_>, event_json: &str) -> zbus::Result<()>;
}

pub async fn start_dbus_service(
    shared_state: SharedState,
    refresh_tx: RefreshTx,
) -> zbus::Result<Connection> {
    let iface = LibrePodsManagerInterface {
        state: shared_state.clone(),
        refresh_tx,
    };
    let conn = connection::Builder::session()?
        .name(DBUS_BUS_NAME)?
        .serve_at(DBUS_OBJECT_PATH, iface)?
        .build()
        .await?;

    info!(
        "Session D-Bus service active at {} ({})",
        DBUS_BUS_NAME, DBUS_OBJECT_PATH
    );

    let conn_clone = conn.clone();
    let mut rx = shared_state.subscribe();
    tokio::spawn(async move {
        while let Ok(snapshot) = rx.recv().await {
            let Ok(iface_ref) = conn_clone
                .object_server()
                .interface::<_, LibrePodsManagerInterface>(DBUS_OBJECT_PATH)
                .await
            else {
                continue;
            };
            let emitter = iface_ref.signal_emitter();
            if let Ok(json) = serde_json::to_string(&snapshot) {
                if let Err(e) = LibrePodsManagerInterface::state_changed(emitter, &json).await {
                    warn!("Failed to emit StateChanged D-Bus signal: {}", e);
                }
            }
        }
    });

    let conn_lid = conn.clone();
    let mut lid_rx = shared_state.subscribe_lid();
    tokio::spawn(async move {
        while let Ok(event) = lid_rx.recv().await {
            let Ok(iface_ref) = conn_lid
                .object_server()
                .interface::<_, LibrePodsManagerInterface>(DBUS_OBJECT_PATH)
                .await
            else {
                continue;
            };
            let emitter = iface_ref.signal_emitter();
            if let Ok(json) = serde_json::to_string(&event) {
                if let Err(e) = LibrePodsManagerInterface::lid_opened(emitter, &json).await {
                    warn!("Failed to emit LidOpened D-Bus signal: {}", e);
                }
            }
        }
    });

    let conn_lid_closed = conn.clone();
    let mut lid_closed_rx = shared_state.subscribe_lid_closed();
    tokio::spawn(async move {
        while let Ok(event) = lid_closed_rx.recv().await {
            let Ok(iface_ref) = conn_lid_closed
                .object_server()
                .interface::<_, LibrePodsManagerInterface>(DBUS_OBJECT_PATH)
                .await
            else {
                continue;
            };
            let emitter = iface_ref.signal_emitter();
            if let Ok(json) = serde_json::to_string(&event) {
                if let Err(e) = LibrePodsManagerInterface::lid_closed(emitter, &json).await {
                    warn!("Failed to emit LidClosed D-Bus signal: {}", e);
                }
            }
        }
    });

    Ok(conn)
}
