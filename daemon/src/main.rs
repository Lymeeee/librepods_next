mod bluetooth;
mod dbus_service;
mod devices;
mod media_controller;
mod state;
mod utils;

use crate::bluetooth::discovery::{find_connected_airpods, AIRPODS_AAP_UUID};
use crate::bluetooth::le::start_le_monitor;
use crate::dbus_service::start_dbus_service;
use crate::devices::airpods::AirPodsDevice;
use crate::state::{AacpCaseSignal, SharedState};
use bluer::Address;
use clap::Parser;
use dbus::arg::{RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::Connection;
use dbus::message::MatchRule;
use log::{error, info, warn};
use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};

#[derive(Parser)]
#[command(name = "librepods-next-daemon", version, about = "Headless AirPods D-Bus daemon for Linux")]
struct Args {
    /// Enable debug logging
    #[arg(long, short = 'd')]
    debug: bool,

    /// Enable verbose Bluetooth LE debug logging
    #[arg(long)]
    le_debug: bool,
}

enum BluetoothLifecycleEvent {
    Connected { address: Address, name: String },
    Disconnected { address: Address },
}

#[tokio::main]
async fn main() {
    let args = Args::parse();

    let log_level = if args.debug { "debug" } else { "info" };
    if env::var("RUST_LOG").is_err() {
        env::set_var(
            "RUST_LOG",
            format!(
                "{},zbus=warn,librepods_next_daemon::bluetooth::le={}",
                log_level,
                if args.le_debug { "debug" } else { "info" }
            ),
        );
    }
    env_logger::init();

    info!(
        "Starting librepods-next-daemon v{}",
        env!("CARGO_PKG_VERSION")
    );

    let shared_state = SharedState::new();
    let (refresh_tx, mut refresh_rx) =
        mpsc::unbounded_channel::<oneshot::Sender<Result<bool, String>>>();
    let (auto_recover_tx, mut auto_recover_rx) = mpsc::unbounded_channel::<(u64, Address)>();

    // Start Session D-Bus service first so GNOME Shell extension can bind immediately.
    let _dbus_conn = match start_dbus_service(shared_state.clone(), refresh_tx).await {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to start session D-Bus service: {}", e);
            std::process::exit(1);
        }
    };

    // Start BLE monitor in background for battery / optional auto-connect.
    {
        let le_state = shared_state.clone();
        tokio::spawn(async move {
            if let Err(e) = start_le_monitor(le_state).await {
                warn!("BLE monitor stopped: {}", e);
            }
        });
    }

    let active_devices: Arc<Mutex<HashMap<String, AirPodsDevice>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Check already-connected AirPods at daemon startup.
    match bluer::Session::new().await {
        Ok(session) => match session.default_adapter().await {
            Ok(adapter) => {
                let _ = adapter.set_powered(true).await;
                if let Ok(device) = find_connected_airpods(&adapter).await {
                    let addr = device.address();
                    let name = resolve_device_name(&device).await;
                    info!("Found already-connected AirPods: {} ({})", name, addr);
                    if let Some(airpods) = AirPodsDevice::connect(
                        addr,
                        name,
                        shared_state.clone(),
                        Some(auto_recover_tx.clone()),
                    )
                    .await
                    {
                        active_devices
                            .lock()
                            .await
                            .insert(addr.to_string(), airpods);
                    }
                } else {
                    info!("No AirPods currently connected; waiting for Bluetooth events.");
                }
            }
            Err(e) => warn!("No default Bluetooth adapter available yet: {}", e),
        },
        Err(e) => warn!("Failed to open BlueZ session: {}", e),
    }

    let (bt_tx, mut bt_rx) = mpsc::unbounded_channel::<BluetoothLifecycleEvent>();

    // Blocking system D-Bus watcher on a dedicated OS thread for BlueZ Device1 Connected changes.
    std::thread::spawn(move || {
        watch_bluez_connections(bt_tx);
    });

    // Process Bluetooth lifecycle events asynchronously.
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Received interrupt signal, shutting down.");
                break;
            }
            Some(evt) = bt_rx.recv() => {
                match evt {
                    BluetoothLifecycleEvent::Connected { address, name } => {
                        let key = address.to_string();
                        let old = active_devices.lock().await.remove(&key);
                        if let Some(old) = old {
                            old.shutdown().await;
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                        if let Some(airpods) = AirPodsDevice::connect(
                            address,
                            name,
                            shared_state.clone(),
                            Some(auto_recover_tx.clone()),
                        )
                        .await
                        {
                            active_devices.lock().await.insert(key, airpods);
                        }
                    }
                    BluetoothLifecycleEvent::Disconnected { address } => {
                        let key = address.to_string();
                        let old = active_devices.lock().await.remove(&key);
                        if let Some(old) = old {
                            old.shutdown().await;
                        }
                        shared_state.emit_aacp_case(AacpCaseSignal::Disconnected {
                            address: key.clone(),
                        });
                        let cleared_session = shared_state.clear_active_aacp_if(&key).await;
                        shared_state
                            .update(|snap| {
                                if cleared_session || snap.address.eq_ignore_ascii_case(&key) {
                                    *snap = Default::default();
                                }
                            })
                            .await;
                    }
                }
            }
            Some((session_id, addr)) = auto_recover_rx.recv() => {
                handle_auto_recover(session_id, addr, &active_devices, &shared_state).await;
            }
            Some(reply_tx) = refresh_rx.recv() => {
                let result = handle_refresh_connection(&active_devices, &shared_state).await;
                let _ = reply_tx.send(result);
            }
        }
    }

    let mut devices = active_devices.lock().await;
    for (_, dev) in devices.drain() {
        dev.shutdown().await;
    }
}

async fn resolve_device_name(device: &bluer::Device) -> String {
    if let Ok(Some(n)) = device.name().await {
        if !n.is_empty() {
            return n;
        }
    }
    if let Ok(alias) = device.alias().await {
        if !alias.is_empty() {
            return alias;
        }
    }
    "AirPods".to_string()
}

async fn handle_refresh_connection(
    active_devices: &Arc<Mutex<HashMap<String, AirPodsDevice>>>,
    shared_state: &SharedState,
) -> Result<bool, String> {
    info!("Manual connection refresh requested via D-Bus");

    let session = bluer::Session::new()
        .await
        .map_err(|e| format!("Failed to open BlueZ session: {}", e))?;
    let adapter = session
        .default_adapter()
        .await
        .map_err(|e| format!("No default Bluetooth adapter available: {}", e))?;

    if !adapter.is_powered().await.unwrap_or(false) {
        let _ = adapter.set_powered(true).await;
    }

    match find_connected_airpods(&adapter).await {
        Ok(device) => {
            let addr = device.address();
            let key = addr.to_string();
            let name = resolve_device_name(&device).await;
            info!(
                "Refresh found connected AirPods in BlueZ: {} ({}); re-establishing AAP session",
                name, addr
            );

            let drained: Vec<AirPodsDevice> = {
                let mut map = active_devices.lock().await;
                map.drain().map(|(_, d)| d).collect()
            };
            let had_existing = !drained.is_empty();
            for old in drained {
                old.shutdown().await;
            }

            if had_existing {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }

            if let Some(airpods) =
                AirPodsDevice::connect(addr, name.clone(), shared_state.clone(), None).await
            {
                active_devices.lock().await.insert(key, airpods);
                shared_state.force_emit().await;
                Ok(true)
            } else {
                shared_state.clear_active_session().await;
                shared_state
                    .update(|snap| {
                        *snap = Default::default();
                        snap.connected = true;
                        snap.address = key;
                        snap.name = name;
                        snap.battery_read_failed = true;
                    })
                    .await;
                shared_state.force_emit().await;
                Err(format!(
                    "AirPods connected in Bluetooth, but failed to establish AAP channel ({})",
                    addr
                ))
            }
        }
        Err(_) => {
            info!("Refresh found no connected AirPods in BlueZ; clearing any stale state");
            let drained: Vec<AirPodsDevice> = {
                let mut map = active_devices.lock().await;
                map.drain().map(|(_, d)| d).collect()
            };
            for old in drained {
                old.shutdown().await;
            }
            shared_state.clear_active_session().await;
            shared_state
                .update(|snap| {
                    *snap = Default::default();
                })
                .await;
            shared_state.force_emit().await;
            Ok(false)
        }
    }
}

async fn handle_auto_recover(
    session_id: u64,
    addr: Address,
    active_devices: &Arc<Mutex<HashMap<String, AirPodsDevice>>>,
    shared_state: &SharedState,
) {
    if !shared_state.is_active_session(session_id).await {
        return;
    }
    let snap = shared_state.get_snapshot().await;
    if !snap.connected {
        return;
    }

    let key = addr.to_string();
    let fallback_name = if snap.name.is_empty() {
        "AirPods".to_string()
    } else {
        snap.name.clone()
    };

    info!(
        "Performing unconditional post-connect full state refresh for {} ({})",
        fallback_name, addr
    );

    if let Some(old) = active_devices.lock().await.remove(&key) {
        old.shutdown().await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Verify the device is still connected in BlueZ before rebuilding L2CAP.
    let (still_connected, resolved_name) = match bluer::Session::new().await {
        Ok(session) => match session.default_adapter().await {
            Ok(adapter) => match adapter.device(addr) {
                Ok(dev) => {
                    let connected = dev.is_connected().await.unwrap_or(true);
                    let name = if connected {
                        resolve_device_name(&dev).await
                    } else {
                        fallback_name.clone()
                    };
                    (connected, name)
                }
                Err(_) => (false, fallback_name.clone()),
            },
            Err(_) => (true, fallback_name.clone()),
        },
        Err(_) => (true, fallback_name.clone()),
    };

    if !still_connected {
        info!(
            "AirPods {} disconnected from BlueZ during post-connect refresh; clearing state",
            addr
        );
        shared_state.clear_active_session().await;
        shared_state
            .update(|s| {
                *s = Default::default();
            })
            .await;
        return;
    }

    // Pass None for auto_recover_tx so the unconditional refresh runs exactly once per connection.
    if let Some(airpods) =
        AirPodsDevice::connect(addr, resolved_name.clone(), shared_state.clone(), None).await
    {
        active_devices.lock().await.insert(key, airpods);
        shared_state.force_emit().await;
    } else {
        warn!(
            "Post-connect refresh failed to re-establish L2CAP channel for {}; marking battery_read_failed",
            addr
        );
        shared_state.clear_active_session().await;
        shared_state
            .update(|s| {
                *s = Default::default();
                s.connected = true;
                s.address = key;
                s.name = resolved_name;
                s.battery_read_failed = true;
            })
            .await;
        shared_state.force_emit().await;
    }
}

fn watch_bluez_connections(tx: mpsc::UnboundedSender<BluetoothLifecycleEvent>) {
    let conn = match Connection::new_system() {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to connect to system D-Bus for BlueZ watcher: {}", e);
            return;
        }
    };

    let rule = MatchRule::new_signal("org.freedesktop.DBus.Properties", "PropertiesChanged")
        .with_sender("org.bluez")
        .with_namespaced_path("/org/bluez");
    let tx_cb = tx.clone();
    if let Err(e) = conn.add_match(rule, move |_: (), conn, msg| {
        let Some(path) = msg.path() else {
            return true;
        };
        if !path.contains("/org/bluez/hci") || !path.contains("/dev_") {
            return true;
        }
        let Ok((iface, changed, _)) =
            msg.read3::<String, HashMap<String, Variant<Box<dyn RefArg>>>, Vec<String>>()
        else {
            return true;
        };
        if iface != "org.bluez.Device1" {
            return true;
        }
        let Some(connected_var) = changed.get("Connected") else {
            return true;
        };
        let Some(is_connected) = connected_var.0.as_ref().as_u64() else {
            return true;
        };

        let proxy = conn.with_proxy("org.bluez", path, Duration::from_secs(3));
        let Ok(addr_str) = proxy.get::<String>("org.bluez.Device1", "Address") else {
            return true;
        };
        let Ok(address) = addr_str.parse::<Address>() else {
            return true;
        };

        if is_connected == 0 {
            let _ = tx_cb.send(BluetoothLifecycleEvent::Disconnected { address });
            return true;
        }

        let Ok(uuids) = proxy.get::<Vec<String>>("org.bluez.Device1", "UUIDs") else {
            return true;
        };
        if !uuids
            .iter()
            .any(|u| u.eq_ignore_ascii_case(AIRPODS_AAP_UUID))
        {
            return true;
        }

        let name = proxy
            .get::<String>("org.bluez.Device1", "Alias")
            .or_else(|_| proxy.get::<String>("org.bluez.Device1", "Name"))
            .unwrap_or_else(|_| "AirPods".to_string());

        info!("BlueZ detected AirPods connected: {} ({})", name, address);
        let _ = tx_cb.send(BluetoothLifecycleEvent::Connected { address, name });
        true
    }) {
        error!("Failed to add BlueZ PropertiesChanged match rule: {}", e);
        return;
    }

    info!("Watching BlueZ Bluetooth connection events on system D-Bus...");
    loop {
        if let Err(e) = conn.process(Duration::from_millis(1000)) {
            warn!("System D-Bus process error: {}", e);
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}
