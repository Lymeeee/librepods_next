use crate::bluetooth::aacp::{AACPManager, ControlCommandIdentifiers, EarDetectionStatus};
use dbus::arg::RefArg;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::Connection;
use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::SinkInfo;
use libpulse_binding::context::{Context, FlagSet as ContextFlagSet};
use libpulse_binding::def::Retval;
use libpulse_binding::mainloop::standard::Mainloop;
use libpulse_binding::operation::State as OperationState;
use libpulse_binding::proplist::Proplist;
use libpulse_binding::volume::{ChannelVolumes, Volume};
use log::{debug, error, info, warn};
use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Clone, Debug)]
struct OwnedCardProfileInfo {
    name: Option<String>,
}

#[derive(Clone, Debug)]
struct OwnedCardInfo {
    index: u32,
    proplist: Proplist,
    profiles: Vec<OwnedCardProfileInfo>,
}

#[derive(Clone, Debug)]
struct OwnedSinkInfo {
    name: Option<String>,
    proplist: Proplist,
    volume: ChannelVolumes,
}

struct MediaControllerState {
    connected_device_mac: String,
    local_mac: String,
    is_playing: bool,
    paused_by_app_services: Vec<String>,
    device_index: Option<u32>,
    cached_a2dp_profile: String,
    old_in_ear_data: Vec<bool>,
    user_played_the_media: bool,
    i_paused_the_media: bool,
    ear_detection_enabled: bool,
    disconnect_when_not_wearing: bool,
    conv_original_volume: Option<u32>,
    conv_conversation_started: bool,
}

impl MediaControllerState {
    fn new(connected_mac: String, local_mac: String) -> Self {
        Self {
            connected_device_mac: connected_mac,
            local_mac,
            is_playing: false,
            paused_by_app_services: Vec::new(),
            device_index: None,
            cached_a2dp_profile: String::new(),
            old_in_ear_data: vec![false, false],
            user_played_the_media: false,
            i_paused_the_media: false,
            ear_detection_enabled: true,
            disconnect_when_not_wearing: true,
            conv_original_volume: None,
            conv_conversation_started: false,
        }
    }
}

#[derive(Clone)]
pub struct MediaController {
    state: Arc<Mutex<MediaControllerState>>,
}

impl MediaController {
    pub fn new(
        connected_mac: String,
        local_mac: String,
        ear_detection_enabled: bool,
        disconnect_when_not_wearing: bool,
    ) -> Self {
        let mut state = MediaControllerState::new(connected_mac, local_mac);
        state.ear_detection_enabled = ear_detection_enabled;
        state.disconnect_when_not_wearing = disconnect_when_not_wearing;
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub async fn set_ear_detection_enabled(&self, enabled: bool) {
        self.state.lock().await.ear_detection_enabled = enabled;
    }

    pub async fn set_disconnect_when_not_wearing(&self, enabled: bool) {
        self.state.lock().await.disconnect_when_not_wearing = enabled;
    }

    pub async fn playback_listener_loop(
        &self,
        aacp_manager: AACPManager,
        control_tx: tokio::sync::mpsc::UnboundedSender<(ControlCommandIdentifiers, Vec<u8>)>,
    ) {
        debug!("Starting playback listener loop");
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;

            let is_playing = tokio::task::spawn_blocking(Self::check_if_playing)
                .await
                .unwrap_or(false);

            let (was_playing, local_mac) = {
                let mut state = self.state.lock().await;
                let was = state.is_playing;
                state.is_playing = is_playing;
                (was, state.local_mac.clone())
            };

            if !was_playing && is_playing {
                let (in_ear, connected_devices) = {
                    let aacp_state = aacp_manager.state.lock().await;
                    (
                        aacp_state
                            .ear_detection_status
                            .contains(&EarDetectionStatus::InEar),
                        aacp_state.connected_devices.clone(),
                    )
                };
                if !in_ear {
                    continue;
                }
                info!("Media playback started, taking ownership and activating A2DP");
                let _ = control_tx.send((ControlCommandIdentifiers::OwnsConnection, vec![0x01]));
                self.activate_a2dp_profile().await;

                for device in connected_devices {
                    if device.mac != local_mac && !local_mac.is_empty() {
                        let _ = aacp_manager
                            .send_media_information(&local_mac, &device.mac, true)
                            .await;
                        let _ = aacp_manager.send_smart_routing_show_ui(&device.mac).await;
                        let _ = aacp_manager.send_hijack_request(&device.mac).await;
                    }
                }
            }
        }
    }

    fn check_if_playing() -> bool {
        let conn = match Connection::new_session() {
            Ok(c) => c,
            Err(_) => return false,
        };
        Self::list_mpris_services(&conn).iter().any(|service| {
            let proxy = conn.with_proxy(service, "/org/mpris/MediaPlayer2", Duration::from_secs(2));
            proxy
                .get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
                .map(|s| s == "Playing")
                .unwrap_or(false)
        })
    }

    fn is_kdeconnect_service(service: &str) -> bool {
        service.starts_with("org.mpris.MediaPlayer2.kdeconnect.mpris_")
    }

    pub async fn handle_ear_detection(
        &self,
        old_statuses: Vec<EarDetectionStatus>,
        new_statuses: Vec<EarDetectionStatus>,
    ) {
        let old_in_ear_data: Vec<bool> = old_statuses
            .iter()
            .map(|s| *s == EarDetectionStatus::InEar)
            .collect();
        let new_in_ear_data: Vec<bool> = new_statuses
            .iter()
            .map(|s| *s == EarDetectionStatus::InEar)
            .collect();

        let in_ear = new_in_ear_data.iter().all(|&b| b);
        let old_all_out = old_in_ear_data.iter().all(|&b| !b);
        let new_has_at_least_one_in = new_in_ear_data.iter().any(|&b| b);
        let new_all_out = new_in_ear_data.iter().all(|&b| !b);

        if !self.state.lock().await.ear_detection_enabled {
            return;
        }

        if new_has_at_least_one_in && old_all_out {
            self.activate_a2dp_profile().await;
            let mut state = self.state.lock().await;
            if state.is_playing {
                state.user_played_the_media = true;
            }
        } else if new_all_out {
            self.pause().await;
            let should_disconnect = self.state.lock().await.disconnect_when_not_wearing;
            if should_disconnect {
                self.deactivate_a2dp_profile().await;
            }
        }

        let reset_user_played = (old_in_ear_data.iter().any(|&b| !b)
            && new_in_ear_data.iter().all(|&b| b))
            || (new_in_ear_data.iter().any(|&b| !b) && old_in_ear_data.iter().all(|&b| b));
        if reset_user_played {
            self.state.lock().await.user_played_the_media = false;
        }

        let mut old_sorted = old_in_ear_data.clone();
        old_sorted.sort();
        let mut new_sorted = new_in_ear_data.clone();
        new_sorted.sort();
        if new_sorted != old_sorted {
            if in_ear {
                self.resume().await;
                self.state.lock().await.i_paused_the_media = false;
            } else if !old_all_out {
                self.pause().await;
                self.state.lock().await.i_paused_the_media = true;
            } else {
                self.resume().await;
                self.state.lock().await.i_paused_the_media = false;
            }
        }

        self.state.lock().await.old_in_ear_data = new_in_ear_data;
    }

    pub async fn activate_a2dp_profile(&self) {
        let (device_index, mac) = {
            let state = self.state.lock().await;
            if state.connected_device_mac.is_empty() {
                return;
            }
            (state.device_index, state.connected_device_mac.clone())
        };

        let mut current_device_index = device_index;
        if current_device_index.is_none() {
            current_device_index = self.get_audio_device_index(&mac).await;
            if let Some(idx) = current_device_index {
                self.state.lock().await.device_index = Some(idx);
            } else {
                return;
            }
        }

        if !self.is_a2dp_profile_available().await {
            if self.restart_wire_plumber().await {
                let idx = self.get_audio_device_index(&mac).await;
                self.state.lock().await.device_index = idx;
                if !self.is_a2dp_profile_available().await {
                    return;
                }
            } else {
                return;
            }
        }

        let preferred_profile = self.get_preferred_a2dp_profile().await;
        if preferred_profile.is_empty() {
            return;
        }

        if let Some(idx) = self.state.lock().await.device_index {
            let profile_name = preferred_profile.clone();
            let success =
                tokio::task::spawn_blocking(move || set_card_profile_sync(idx, &profile_name))
                    .await
                    .unwrap_or(false);
            if success {
                info!("Activated A2DP profile: {}", preferred_profile);
            }
        }
    }

    async fn pause(&self) {
        let paused_services = tokio::task::spawn_blocking(|| {
            let conn = match Connection::new_session() {
                Ok(c) => c,
                Err(_) => return vec![],
            };
            let mut paused = Vec::new();
            for service in Self::list_mpris_services(&conn) {
                let proxy =
                    conn.with_proxy(&service, "/org/mpris/MediaPlayer2", Duration::from_secs(2));
                if let Ok(status) =
                    proxy.get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
                {
                    if status == "Playing"
                        && proxy
                            .method_call::<(), _, &str, &str>(
                                "org.mpris.MediaPlayer2.Player",
                                "Pause",
                                (),
                            )
                            .is_ok()
                    {
                        paused.push(service);
                    }
                }
            }
            paused
        })
        .await
        .unwrap_or_default();

        if !paused_services.is_empty() {
            let mut state = self.state.lock().await;
            state.paused_by_app_services = paused_services;
            state.is_playing = false;
        }
    }

    pub async fn pause_all_media(&self) {
        let paused_count = tokio::task::spawn_blocking(|| {
            let conn = match Connection::new_session() {
                Ok(c) => c,
                Err(_) => return 0,
            };
            let mut count = 0;
            for service in Self::list_mpris_services(&conn) {
                let proxy =
                    conn.with_proxy(&service, "/org/mpris/MediaPlayer2", Duration::from_secs(2));
                if let Ok(status) =
                    proxy.get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
                {
                    if status == "Playing"
                        && proxy
                            .method_call::<(), _, &str, &str>(
                                "org.mpris.MediaPlayer2.Player",
                                "Pause",
                                (),
                            )
                            .is_ok()
                    {
                        count += 1;
                    }
                }
            }
            count
        })
        .await
        .unwrap_or(0);

        if paused_count > 0 {
            self.state.lock().await.is_playing = false;
        }
    }

    async fn resume(&self) {
        let services = self.state.lock().await.paused_by_app_services.clone();
        if services.is_empty() {
            return;
        }

        let resumed_count = tokio::task::spawn_blocking(move || {
            let conn = match Connection::new_session() {
                Ok(c) => c,
                Err(_) => return 0,
            };
            let mut count = 0;
            for service in services {
                let proxy =
                    conn.with_proxy(&service, "/org/mpris/MediaPlayer2", Duration::from_secs(2));
                if proxy
                    .method_call::<(), _, &str, &str>("org.mpris.MediaPlayer2.Player", "Play", ())
                    .is_ok()
                {
                    count += 1;
                }
            }
            count
        })
        .await
        .unwrap_or(0);

        if resumed_count > 0 {
            self.state.lock().await.paused_by_app_services.clear();
        }
    }

    pub async fn next_track(&self) {
        self.mpris_command("Next").await;
    }

    pub async fn previous_track(&self) {
        self.mpris_command("Previous").await;
    }

    async fn is_a2dp_profile_available(&self) -> bool {
        let Some(index) = self.state.lock().await.device_index else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            get_card_info_list_sync()
                .iter()
                .find(|c| c.index == index)
                .map(|card| {
                    card.profiles
                        .iter()
                        .any(|p| p.name.as_ref().is_some_and(|n| n.starts_with("a2dp-sink")))
                })
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    }

    async fn get_preferred_a2dp_profile(&self) -> String {
        let (device_index, cached_profile) = {
            let state = self.state.lock().await;
            (state.device_index, state.cached_a2dp_profile.clone())
        };
        let Some(index) = device_index else {
            return String::new();
        };

        if !cached_profile.is_empty() && self.is_profile_available(index, &cached_profile).await {
            return cached_profile;
        }

        for profile in ["a2dp-sink-sbc_xq", "a2dp-sink-sbc", "a2dp-sink"] {
            if self.is_profile_available(index, profile).await {
                self.state.lock().await.cached_a2dp_profile = profile.to_string();
                return profile.to_string();
            }
        }
        String::new()
    }

    async fn is_profile_available(&self, card_index: u32, profile: &str) -> bool {
        let profile_name = profile.to_string();
        tokio::task::spawn_blocking(move || {
            get_card_info_list_sync()
                .iter()
                .find(|c| c.index == card_index)
                .map(|card| {
                    card.profiles
                        .iter()
                        .any(|p| p.name.as_ref() == Some(&profile_name))
                })
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    }

    async fn restart_wire_plumber(&self) -> bool {
        let result = Command::new("systemctl")
            .args(["--user", "restart", "wireplumber"])
            .output();
        match result {
            Ok(output) if output.status.success() => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                true
            }
            _ => false,
        }
    }

    async fn get_audio_device_index(&self, mac: &str) -> Option<u32> {
        if mac.is_empty() {
            return None;
        }
        let mac_clone = mac.to_string();
        tokio::task::spawn_blocking(move || {
            for card in get_card_info_list_sync() {
                if let Some(device_string) = card.proplist.get_str("device.string") {
                    if device_string.contains(&mac_clone) {
                        return Some(card.index);
                    }
                }
            }
            None
        })
        .await
        .unwrap_or(None)
    }

    pub async fn deactivate_a2dp_profile(&self) {
        let mac = self.state.lock().await.connected_device_mac.clone();
        if mac.is_empty() {
            return;
        }
        let mut device_index = self.state.lock().await.device_index;
        if device_index.is_none() {
            device_index = self.get_audio_device_index(&mac).await;
            self.state.lock().await.device_index = device_index;
        }
        let Some(idx) = device_index else {
            return;
        };

        let _ = tokio::task::spawn_blocking(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                set_card_profile_sync(idx, "off")
            }))
            .unwrap_or(false)
        })
        .await;
    }

    pub async fn handle_conversational_awareness(&self, status: u8) {
        let mac = self.state.lock().await.connected_device_mac.clone();
        if mac.is_empty() {
            return;
        }
        let Some(sink) = get_sink_name_by_mac(&mac).await else {
            warn!("Could not find audio sink for MAC {}", mac);
            return;
        };

        let current_volume_opt = tokio::task::spawn_blocking({
            let sink = sink.clone();
            move || get_sink_volume_percent_by_name_sync(&sink)
        })
        .await
        .unwrap_or(None);

        match status {
            1 => {
                let original = current_volume_opt.unwrap_or(0);
                {
                    let mut state = self.state.lock().await;
                    if !state.conv_conversation_started {
                        state.conv_original_volume = Some(original);
                        state.conv_conversation_started = true;
                    }
                }
                if original > 25 {
                    let sink_clone = sink.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        transition_sink_volume(&sink_clone, 25)
                    })
                    .await;
                }
            }
            2 => {
                if let Some(orig) = self.state.lock().await.conv_original_volume {
                    if orig > 15 {
                        let sink_clone = sink.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            transition_sink_volume(&sink_clone, 15)
                        })
                        .await;
                    }
                }
            }
            3 => {
                let (conv_started, conv_original) = {
                    let state = self.state.lock().await;
                    (state.conv_conversation_started, state.conv_original_volume)
                };
                if !conv_started {
                    return;
                }
                if let Some(orig) = conv_original.or(current_volume_opt) {
                    let target = orig.min(25);
                    let sink_clone = sink.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        transition_sink_volume(&sink_clone, target)
                    })
                    .await;
                }
            }
            4 | 6 | 7 => {
                self.restore_volume_if_needed(&sink).await;
            }
            _ => {}
        }
    }

    async fn mpris_command(&self, command: &'static str) {
        let _ = tokio::task::spawn_blocking(move || {
            let conn = match Connection::new_session() {
                Ok(c) => c,
                Err(_) => return,
            };
            let services = Self::list_mpris_services(&conn);
            let mut playing = None;
            let mut fallback = None;

            for service in &services {
                let proxy =
                    conn.with_proxy(service, "/org/mpris/MediaPlayer2", Duration::from_secs(2));
                if let Ok(status) =
                    proxy.get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
                {
                    if status == "Playing" && playing.is_none() {
                        playing = Some(service);
                    }
                }
                if fallback.is_none() {
                    fallback = Some(service);
                }
            }

            if let Some(service) = playing.or(fallback) {
                let proxy =
                    conn.with_proxy(service, "/org/mpris/MediaPlayer2", Duration::from_secs(2));
                let _ = proxy.method_call::<(), _, &str, &str>(
                    "org.mpris.MediaPlayer2.Player",
                    command,
                    (),
                );
            }
        })
        .await;
    }

    async fn restore_volume_if_needed(&self, sink: &str) {
        let maybe_original = {
            let mut state = self.state.lock().await;
            if state.conv_conversation_started {
                let orig = state.conv_original_volume;
                state.conv_original_volume = None;
                state.conv_conversation_started = false;
                orig
            } else {
                return;
            }
        };

        if let Some(orig) = maybe_original {
            let sink = sink.to_string();
            let _ = tokio::task::spawn_blocking(move || transition_sink_volume(&sink, orig)).await;
        }
    }

    fn list_mpris_services(conn: &Connection) -> Vec<String> {
        let proxy = conn.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            Duration::from_secs(2),
        );
        let (names,): (Vec<String>,) =
            match proxy.method_call("org.freedesktop.DBus", "ListNames", ()) {
                Ok(n) => n,
                Err(_) => return vec![],
            };
        names
            .into_iter()
            .filter(|s| {
                s.starts_with("org.mpris.MediaPlayer2.") && !Self::is_kdeconnect_service(s)
            })
            .collect()
    }
}

fn pulse_connect() -> Option<(Mainloop, Context)> {
    let mut mainloop = Mainloop::new()?;
    let mut context = Context::new(&mainloop, "LibrePodsNext")?;
    context.connect(None, ContextFlagSet::NOAUTOSPAWN, None).ok()?;
    loop {
        mainloop.iterate(false);
        match context.get_state() {
            libpulse_binding::context::State::Ready => break,
            libpulse_binding::context::State::Failed
            | libpulse_binding::context::State::Terminated => return None,
            _ => {}
        }
    }
    Some((mainloop, context))
}

fn get_card_info_list_sync() -> Vec<OwnedCardInfo> {
    let (mut mainloop, context) = match pulse_connect() {
        Some(c) => c,
        None => return vec![],
    };
    let introspector = context.introspect();
    let cards: Rc<RefCell<Vec<OwnedCardInfo>>> = Rc::new(RefCell::new(Vec::new()));
    let op = introspector.get_card_info_list({
        let cards = cards.clone();
        move |result| {
            if let ListResult::Item(item) = result {
                let profiles = item
                    .profiles
                    .iter()
                    .map(|p| OwnedCardProfileInfo {
                        name: p.name.as_ref().map(|n| n.to_string()),
                    })
                    .collect();
                cards.borrow_mut().push(OwnedCardInfo {
                    index: item.index,
                    proplist: item.proplist.clone(),
                    profiles,
                });
            }
        }
    });
    while op.get_state() == OperationState::Running {
        mainloop.iterate(false);
    }
    mainloop.quit(Retval(0));
    Rc::try_unwrap(cards).unwrap().into_inner()
}

fn get_sink_volume_percent_by_name_sync(sink_name: &str) -> Option<u32> {
    let (mut mainloop, context) = pulse_connect()?;
    let introspector = context.introspect();
    let sink_info: Rc<RefCell<Option<OwnedSinkInfo>>> = Rc::new(RefCell::new(None));
    let op = introspector.get_sink_info_by_name(sink_name, {
        let sink_info = sink_info.clone();
        move |result: ListResult<&SinkInfo>| {
            if let ListResult::Item(item) = result {
                *sink_info.borrow_mut() = Some(OwnedSinkInfo {
                    name: item.name.as_ref().map(|s| s.to_string()),
                    proplist: item.proplist.clone(),
                    volume: item.volume,
                });
            }
        }
    });
    while op.get_state() == OperationState::Running {
        mainloop.iterate(false);
    }
    mainloop.quit(Retval(0));

    let borrowed = sink_info.borrow();
    let info = borrowed.as_ref()?;
    let channels = info.volume.len();
    if channels == 0 {
        return None;
    }
    let total: f64 = info.volume.get().iter().map(|v| v.0 as f64).sum();
    let percent = ((total / channels as f64 / Volume::NORMAL.0 as f64) * 100.0).round() as u32;
    Some(percent)
}

fn set_card_profile_sync(card_index: u32, profile_name: &str) -> bool {
    let (mut mainloop, context) = match pulse_connect() {
        Some(c) => c,
        None => return false,
    };
    let mut introspector = context.introspect();
    let op = introspector.set_card_profile_by_index(card_index, profile_name, None);
    while op.get_state() == OperationState::Running {
        mainloop.iterate(false);
    }
    mainloop.quit(Retval(0));
    true
}

pub fn transition_sink_volume(sink_name: &str, target_volume: u32) -> bool {
    let (mut mainloop, context) = match pulse_connect() {
        Some(c) => c,
        None => return false,
    };
    let mut introspector = context.introspect();
    let sink_info: Rc<RefCell<Option<OwnedSinkInfo>>> = Rc::new(RefCell::new(None));
    let op = introspector.get_sink_info_by_name(sink_name, {
        let sink_info = sink_info.clone();
        move |result: ListResult<&SinkInfo>| {
            if let ListResult::Item(item) = result {
                *sink_info.borrow_mut() = Some(OwnedSinkInfo {
                    name: item.name.as_ref().map(|s| s.to_string()),
                    proplist: item.proplist.clone(),
                    volume: item.volume,
                });
            }
        }
    });
    while op.get_state() == OperationState::Running {
        mainloop.iterate(false);
    }

    let result = if let Some(info) = sink_info.borrow().as_ref() {
        let channels = info.volume.len();
        let mut new_volumes = ChannelVolumes::default();
        let raw =
            (((target_volume as f64) / 100.0) * Volume::NORMAL.0.as_f64().unwrap()).round() as u32;
        new_volumes.set(channels, Volume(raw));

        let op = introspector.set_sink_volume_by_name(sink_name, &new_volumes, None);
        while op.get_state() == OperationState::Running {
            mainloop.iterate(false);
        }
        mainloop.quit(Retval(0));
        true
    } else {
        error!("Audio sink not found: {}", sink_name);
        false
    };
    result
}

async fn get_sink_name_by_mac(mac: &str) -> Option<String> {
    if mac.is_empty() {
        return None;
    }
    let mac_clone = mac.to_string();
    tokio::task::spawn_blocking(move || {
        let (mut mainloop, context) = pulse_connect()?;
        let introspector = context.introspect();
        let sink_list: Rc<RefCell<Vec<OwnedSinkInfo>>> = Rc::new(RefCell::new(Vec::new()));
        let op = introspector.get_sink_info_list({
            let sink_list = sink_list.clone();
            move |result: ListResult<&SinkInfo>| {
                if let ListResult::Item(item) = result {
                    sink_list.borrow_mut().push(OwnedSinkInfo {
                        name: item.name.as_ref().map(|s| s.to_string()),
                        proplist: item.proplist.clone(),
                        volume: item.volume,
                    });
                }
            }
        });
        while op.get_state() == OperationState::Running {
            mainloop.iterate(false);
        }
        mainloop.quit(Retval(0));

        for sink in sink_list.borrow().iter() {
            if let Some(device_string) = sink.proplist.get_str("device.string") {
                if device_string
                    .to_uppercase()
                    .contains(&mac_clone.to_uppercase())
                {
                    if let Some(name) = &sink.name {
                        return Some(name.to_string());
                    }
                }
            }
            if let Some(bluez_path) = sink.proplist.get_str("bluez.path") {
                let mac_from_path = bluez_path
                    .split('/')
                    .next_back()
                    .unwrap_or("")
                    .replace("dev_", "")
                    .replace('_', ":");
                if mac_from_path.eq_ignore_ascii_case(&mac_clone) {
                    if let Some(name) = &sink.name {
                        return Some(name.to_string());
                    }
                }
            }
        }
        None
    })
    .await
    .unwrap_or(None)
}
