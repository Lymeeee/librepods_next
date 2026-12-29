use crate::bluetooth::aacp::{
    AACPManager, BatteryComponent, BatteryInfo, BatteryStatus, ControlCommandIdentifiers,
    EarDetectionStatus,
};
use crate::devices::airpods::AirPodsInformation;
use crate::media_controller::MediaController;
use crate::utils::{get_app_settings_path, get_preferences_path};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComponentBattery {
    pub level: i32,
    pub charging: bool,
    pub disconnected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LidOpenedEvent {
    pub address: String,
    pub name: String,
    pub is_headphone: bool,
    pub case_battery: i32,
    pub left_battery: i32,
    pub right_battery: i32,
    pub lid_counter: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LidClosedEvent {
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AacpCaseSignal {
    /// AACP reported a connected charging case battery (lid open with >=1 bud in case).
    CaseOpen { address: String },
    /// AACP reported charging case battery as Disconnected (lid closed or both buds out of case).
    CaseClosed { address: String },
    /// Classic BT / AACP link disconnected remotely (e.g. both buds in closed case).
    Disconnected { address: String },
}

impl Default for ComponentBattery {
    fn default() -> Self {
        Self {
            level: -1,
            charging: false,
            disconnected: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalAppSettings {
    #[serde(default)]
    pub stem_control: bool,
    #[serde(default = "default_true")]
    pub ear_detection_enabled: bool,
    #[serde(default = "default_true")]
    pub disconnect_when_not_wearing: bool,
}

fn default_true() -> bool {
    true
}

impl Default for LocalAppSettings {
    fn default() -> Self {
        Self {
            stem_control: false,
            ear_detection_enabled: true,
            disconnect_when_not_wearing: true,
        }
    }
}

impl LocalAppSettings {
    pub fn load() -> Self {
        std::fs::read_to_string(get_app_settings_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = get_app_settings_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Merge with any existing keys in app_settings.json so we don't clobber upstream fields.
        let mut map = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&s).ok())
            .unwrap_or_default();
        map.insert("stem_control".into(), serde_json::Value::Bool(self.stem_control));
        map.insert(
            "ear_detection_enabled".into(),
            serde_json::Value::Bool(self.ear_detection_enabled),
        );
        map.insert(
            "disconnect_when_not_wearing".into(),
            serde_json::Value::Bool(self.disconnect_when_not_wearing),
        );
        if let Ok(json) = serde_json::to_string_pretty(&map) {
            let _ = std::fs::write(&path, json);
        }
    }
}

pub fn load_auto_connect_pref(mac: &str) -> bool {
    if mac.is_empty() {
        return false;
    }
    let prefs: HashMap<String, HashMap<String, bool>> =
        std::fs::read_to_string(get_preferences_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    prefs
        .get(mac)
        .and_then(|m| m.get("autoConnect"))
        .copied()
        .unwrap_or(false)
}

pub fn save_auto_connect_pref(mac: &str, enabled: bool) {
    if mac.is_empty() {
        return;
    }
    let path = get_preferences_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut prefs: HashMap<String, HashMap<String, bool>> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    prefs
        .entry(mac.to_string())
        .or_default()
        .insert("autoConnect".to_string(), enabled);
    if let Ok(json) = serde_json::to_string_pretty(&prefs) {
        let _ = std::fs::write(&path, json);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AirPodsSnapshot {
    pub connected: bool,
    pub address: String,
    pub name: String,
    pub model: String,
    pub model_number: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub left_serial_number: String,
    pub right_serial_number: String,
    pub firmware_version: String,
    pub version2: String,
    pub version3: String,
    pub hardware_revision: String,
    pub is_headphone: bool,
    pub battery_primary: i32,
    pub primary_charging: bool,
    pub battery_headphone: ComponentBattery,
    pub battery_left: ComponentBattery,
    pub battery_right: ComponentBattery,
    pub battery_case: ComponentBattery,
    /// 0 = unknown, 1 = off, 2 = noise_cancellation, 3 = transparency, 4 = adaptive
    pub listening_mode: u8,
    /// Bitmask: 0x01=Off, 0x02=ANC, 0x04=Transparency, 0x08=Adaptive
    pub listening_mode_cycle_mask: u8,
    pub allow_off_mode: bool,
    pub conversation_awareness: bool,
    pub personalized_volume: bool,
    pub one_bud_anc: bool,
    /// UI scale 0..=100 (wire byte is 100 - level)
    pub adaptive_noise_level: u8,
    /// 0 = Automatic, 1 = Always Right, 2 = Always Left
    pub mic_mode: u8,
    pub volume_swipe: bool,
    pub in_case_tone: bool,
    /// 15..=100
    pub chime_volume: u8,
    pub hearing_aid: bool,
    pub sleep_detection: bool,
    pub stem_control: bool,
    pub ear_detection_enabled: bool,
    pub disconnect_when_not_wearing: bool,
    pub auto_connect: bool,
    pub ear_detection_primary: String,
    pub ear_detection_secondary: String,
    #[serde(default)]
    pub battery_read_failed: bool,
}

impl Default for AirPodsSnapshot {
    fn default() -> Self {
        let local = LocalAppSettings::load();
        Self {
            connected: false,
            address: String::new(),
            name: String::new(),
            model: String::new(),
            model_number: String::new(),
            manufacturer: String::new(),
            serial_number: String::new(),
            left_serial_number: String::new(),
            right_serial_number: String::new(),
            firmware_version: String::new(),
            version2: String::new(),
            version3: String::new(),
            hardware_revision: String::new(),
            is_headphone: false,
            battery_primary: -1,
            primary_charging: false,
            battery_headphone: ComponentBattery::default(),
            battery_left: ComponentBattery::default(),
            battery_right: ComponentBattery::default(),
            battery_case: ComponentBattery::default(),
            listening_mode: 0,
            listening_mode_cycle_mask: 0x06, // ANC + Transparency default
            allow_off_mode: false,
            conversation_awareness: false,
            personalized_volume: false,
            one_bud_anc: false,
            adaptive_noise_level: 50,
            mic_mode: 0,
            volume_swipe: true,
            in_case_tone: true,
            chime_volume: 100,
            hearing_aid: false,
            sleep_detection: false,
            stem_control: local.stem_control,
            ear_detection_enabled: local.ear_detection_enabled,
            disconnect_when_not_wearing: local.disconnect_when_not_wearing,
            auto_connect: false,
            ear_detection_primary: "unknown".to_string(),
            ear_detection_secondary: "unknown".to_string(),
            battery_read_failed: false,
        }
    }
}

impl AirPodsSnapshot {
    /// Returns true when ear detection confirms exactly one earbud is worn
    /// (regardless of whether the other earbud is in the case, out of ear, or disconnected).
    pub fn is_single_bud_worn(&self) -> bool {
        if self.is_headphone {
            return false;
        }
        let p = self.ear_detection_primary.as_str();
        let s = self.ear_detection_secondary.as_str();
        if p == "unknown" || s == "unknown" {
            return false;
        }
        (p == "in_ear") != (s == "in_ear")
    }

    /// Listening mode is locked to Transparency when wearing a single earbud unless One-Bud ANC is enabled.
    pub fn is_listening_mode_locked(&self) -> bool {
        self.is_single_bud_worn() && !self.one_bud_anc
    }

    pub fn recompute_primary_battery(&mut self) {
        if !self.battery_headphone.disconnected && self.battery_headphone.level >= 0 {
            self.is_headphone = true;
            self.battery_primary = self.battery_headphone.level;
            self.primary_charging = self.battery_headphone.charging;
            self.battery_read_failed = false;
            return;
        }

        self.is_headphone = false;
        let mut active_buds: Vec<&ComponentBattery> = Vec::new();
        if !self.battery_left.disconnected && self.battery_left.level >= 0 {
            active_buds.push(&self.battery_left);
        }
        if !self.battery_right.disconnected && self.battery_right.level >= 0 {
            active_buds.push(&self.battery_right);
        }

        if let Some(min_level) = active_buds.iter().map(|b| b.level).min() {
            let lowest_buds: Vec<&&ComponentBattery> =
                active_buds.iter().filter(|b| b.level == min_level).collect();
            self.battery_primary = min_level;
            self.primary_charging = lowest_buds.iter().all(|b| b.charging);
            self.battery_read_failed = false;
        } else {
            self.battery_primary = -1;
            self.primary_charging = false;
        }
    }

    pub fn apply_battery_info(&mut self, infos: &[BatteryInfo]) {
        for b in infos {
            let entry = ComponentBattery {
                level: if b.status == BatteryStatus::Disconnected {
                    -1
                } else {
                    i32::from(b.level.min(100))
                },
                charging: b.status == BatteryStatus::Charging,
                disconnected: b.status == BatteryStatus::Disconnected,
            };
            match b.component {
                BatteryComponent::Headphone => self.battery_headphone = entry,
                BatteryComponent::Left => self.battery_left = entry,
                BatteryComponent::Right => self.battery_right = entry,
                BatteryComponent::Case => self.battery_case = entry,
            }
        }
        self.recompute_primary_battery();
    }

    pub fn apply_info(&mut self, info: &AirPodsInformation) {
        if !info.name.is_empty() {
            self.name = info.name.clone();
        }
        if !info.model_number.is_empty() {
            self.model_number = info.model_number.clone();
            self.model = friendly_model_name(&info.model_number).to_string();
        }
        if !info.manufacturer.is_empty() {
            self.manufacturer = info.manufacturer.clone();
        }
        if !info.serial_number.is_empty() {
            self.serial_number = info.serial_number.clone();
        }
        if !info.left_serial_number.is_empty() {
            self.left_serial_number = info.left_serial_number.clone();
        }
        if !info.right_serial_number.is_empty() {
            self.right_serial_number = info.right_serial_number.clone();
        }
        if !info.version1.is_empty() {
            self.firmware_version = info.version1.clone();
        }
        if !info.version2.is_empty() {
            self.version2 = info.version2.clone();
        }
        if !info.version3.is_empty() {
            self.version3 = info.version3.clone();
        }
        if !info.hardware_revision.is_empty() {
            self.hardware_revision = info.hardware_revision.clone();
        }
    }

    pub fn apply_ear_detection(&mut self, statuses: &[EarDetectionStatus]) {
        let to_str = |s: EarDetectionStatus| match s {
            EarDetectionStatus::InEar => "in_ear",
            EarDetectionStatus::OutOfEar => "out_of_ear",
            EarDetectionStatus::InCase => "in_case",
            EarDetectionStatus::Disconnected => "disconnected",
        };
        if let Some(&s0) = statuses.first() {
            self.ear_detection_primary = to_str(s0).to_string();
        }
        if let Some(&s1) = statuses.get(1) {
            self.ear_detection_secondary = to_str(s1).to_string();
        }
    }

    pub fn apply_control_command(&mut self, id: ControlCommandIdentifiers, value: &[u8]) {
        let v0 = value.first().copied().unwrap_or(0);
        let v1 = value.get(1).copied().unwrap_or(0);
        match id {
            ControlCommandIdentifiers::ListeningMode => {
                if (1..=4).contains(&v0) {
                    self.listening_mode = v0;
                }
            }
            ControlCommandIdentifiers::ListeningModeConfigs => {
                self.listening_mode_cycle_mask = v0 & 0x0F;
            }
            ControlCommandIdentifiers::AllowOffOption => {
                self.allow_off_mode = v0 == 0x01;
            }
            ControlCommandIdentifiers::ConversationDetectConfig => {
                self.conversation_awareness = v0 == 0x01;
            }
            ControlCommandIdentifiers::AdaptiveVolumeConfig => {
                self.personalized_volume = v0 == 0x01;
            }
            ControlCommandIdentifiers::OneBudAncMode => {
                self.one_bud_anc = v0 == 0x01;
            }
            ControlCommandIdentifiers::AutoAncStrength => {
                self.adaptive_noise_level = 100u8.saturating_sub(v0.min(100));
            }
            ControlCommandIdentifiers::MicMode => {
                if v0 <= 2 {
                    self.mic_mode = v0;
                }
            }
            ControlCommandIdentifiers::VolumeSwipeMode => {
                self.volume_swipe = v0 == 0x01;
            }
            ControlCommandIdentifiers::InCaseToneConfig => {
                self.in_case_tone = v0 == 0x01;
            }
            ControlCommandIdentifiers::ChimeVolume => {
                self.chime_volume = v0.clamp(15, 100);
            }
            ControlCommandIdentifiers::HearingAid => {
                self.hearing_aid = v0 == 0x01 && v1 == 0x01;
            }
            ControlCommandIdentifiers::SleepDetectionConfig => {
                self.sleep_detection = v0 == 0x01;
            }
            ControlCommandIdentifiers::EarDetectionConfig => {
                if v0 == 0x01 || v0 == 0x02 {
                    self.ear_detection_enabled = v0 == 0x01;
                }
            }
            _ => {}
        }
    }
}

pub fn friendly_model_name(model_number: &str) -> &str {
    match model_number {
        "A1523" | "A1722" => "AirPods (1st Gen)",
        "A2032" | "A2031" => "AirPods (2nd Gen)",
        "A2565" | "A2564" => "AirPods (3rd Gen)",
        "A3053" | "A3050" | "A3054" => "AirPods 4",
        "A3056" | "A3055" | "A3057" => "AirPods 4 (ANC)",
        "A2084" | "A2083" => "AirPods Pro (1st Gen)",
        "A2931" | "A2699" | "A2698" => "AirPods Pro (2nd Gen)",
        "A3047" | "A3048" | "A3049" => "AirPods Pro (2nd Gen, USB-C)",
        "A2096" => "AirPods Max",
        "A3184" => "AirPods Max (USB-C)",
        other if !other.is_empty() => other,
        _ => "AirPods",
    }
}

#[derive(Clone)]
struct ActiveSession {
    id: u64,
    address: String,
    aacp: AACPManager,
    media_controller: MediaController,
}

#[derive(Clone)]
pub struct SharedState {
    snapshot: Arc<RwLock<AirPodsSnapshot>>,
    active: Arc<RwLock<Option<ActiveSession>>>,
    next_session_id: Arc<AtomicU64>,
    change_tx: broadcast::Sender<AirPodsSnapshot>,
    lid_tx: broadcast::Sender<LidOpenedEvent>,
    lid_closed_tx: broadcast::Sender<LidClosedEvent>,
    aacp_case_tx: broadcast::Sender<AacpCaseSignal>,
}

impl SharedState {
    pub fn new() -> Self {
        let (change_tx, _) = broadcast::channel(64);
        let (lid_tx, _) = broadcast::channel(32);
        let (lid_closed_tx, _) = broadcast::channel(32);
        let (aacp_case_tx, _) = broadcast::channel(64);
        Self {
            snapshot: Arc::new(RwLock::new(AirPodsSnapshot::default())),
            active: Arc::new(RwLock::new(None)),
            next_session_id: Arc::new(AtomicU64::new(1)),
            change_tx,
            lid_tx,
            lid_closed_tx,
            aacp_case_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AirPodsSnapshot> {
        self.change_tx.subscribe()
    }

    pub fn subscribe_lid(&self) -> broadcast::Receiver<LidOpenedEvent> {
        self.lid_tx.subscribe()
    }

    pub fn emit_lid_opened(&self, event: LidOpenedEvent) {
        let _ = self.lid_tx.send(event);
    }

    pub fn subscribe_lid_closed(&self) -> broadcast::Receiver<LidClosedEvent> {
        self.lid_closed_tx.subscribe()
    }

    pub fn emit_lid_closed(&self, event: LidClosedEvent) {
        let _ = self.lid_closed_tx.send(event);
    }

    pub fn subscribe_aacp_case(&self) -> broadcast::Receiver<AacpCaseSignal> {
        self.aacp_case_tx.subscribe()
    }

    pub fn emit_aacp_case(&self, signal: AacpCaseSignal) {
        let _ = self.aacp_case_tx.send(signal);
    }

    pub async fn get_snapshot(&self) -> AirPodsSnapshot {
        self.snapshot.read().await.clone()
    }

    pub async fn update<F>(&self, f: F) -> AirPodsSnapshot
    where
        F: FnOnce(&mut AirPodsSnapshot),
    {
        let mut guard = self.snapshot.write().await;
        let before = guard.clone();
        f(&mut guard);
        let after = guard.clone();
        drop(guard);

        if after != before {
            let _ = self.change_tx.send(after.clone());
        }
        after
    }

    pub async fn force_emit(&self) {
        let snap = self.snapshot.read().await.clone();
        let _ = self.change_tx.send(snap);
    }

    pub async fn set_active_session(
        &self,
        address: String,
        aacp: AACPManager,
        media_controller: MediaController,
    ) -> u64 {
        let id = self.next_session_id.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.active.write().await;
        *guard = Some(ActiveSession {
            id,
            address,
            aacp,
            media_controller,
        });
        id
    }

    pub async fn is_active_session(&self, session_id: u64) -> bool {
        self.active
            .read()
            .await
            .as_ref()
            .map(|s| s.id == session_id)
            .unwrap_or(false)
    }

    pub async fn clear_active_session_if_id(&self, session_id: u64) -> bool {
        let mut guard = self.active.write().await;
        let matches = guard.as_ref().map(|s| s.id == session_id).unwrap_or(false);
        if matches {
            *guard = None;
        }
        matches
    }

    pub async fn clear_active_session(&self) -> bool {
        let mut guard = self.active.write().await;
        guard.take().is_some()
    }

    pub async fn clear_active_aacp_if(&self, address: &str) -> bool {
        let mut guard = self.active.write().await;
        let matches = guard
            .as_ref()
            .map(|s| s.address.eq_ignore_ascii_case(address))
            .unwrap_or(false);
        if matches {
            *guard = None;
        }
        matches
    }

    pub async fn get_active_aacp(&self) -> Option<AACPManager> {
        self.active.read().await.as_ref().map(|s| s.aacp.clone())
    }

    pub async fn get_active_media_controller(&self) -> Option<MediaController> {
        self.active
            .read()
            .await
            .as_ref()
            .map(|s| s.media_controller.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_battery_uses_lowest_active_bud() {
        let mut snap = AirPodsSnapshot::default();
        snap.apply_battery_info(&[
            BatteryInfo {
                component: BatteryComponent::Left,
                level: 85,
                status: BatteryStatus::NotCharging,
            },
            BatteryInfo {
                component: BatteryComponent::Right,
                level: 62,
                status: BatteryStatus::Charging,
            },
            BatteryInfo {
                component: BatteryComponent::Case,
                level: 95,
                status: BatteryStatus::NotCharging,
            },
        ]);

        assert!(!snap.is_headphone);
        assert_eq!(snap.battery_primary, 62);
        assert!(snap.primary_charging);
    }

    #[test]
    fn control_commands_map_wire_bytes_correctly() {
        let mut snap = AirPodsSnapshot::default();
        snap.apply_control_command(ControlCommandIdentifiers::AutoAncStrength, &[30]);
        assert_eq!(snap.adaptive_noise_level, 70);
        snap.apply_control_command(ControlCommandIdentifiers::MicMode, &[2]);
        assert_eq!(snap.mic_mode, 2);
        snap.apply_control_command(ControlCommandIdentifiers::ChimeVolume, &[65, 0x50]);
        assert_eq!(snap.chime_volume, 65);
        snap.apply_control_command(ControlCommandIdentifiers::HearingAid, &[0x01, 0x01]);
        assert!(snap.hearing_aid);
    }
}
