use std::{
    fs, io,
    sync::Arc,
    time::{Duration, Instant},
};

use catplay_carplay::carplay_rx::{
    AirPlayReceiverHandleRef, AirPlayReceiverProfile, AirPlayReceiverSink,
    sink::{AirPlayServer, AirPlayServerShared},
};
use catplay_hap::HomekitStorageRef;
use catplay_iap2_bt::{BluetoothError, BluetoothManager, PairedDevice, PeerProbeResult};
use catplay_iap2_usb::{GadgetError, NcmHelper};
use catplay_mfi::MfiDeficeRef;
use catplay_util::{
    AbortOnDropHandle, ArcBox, AsyncShutdown, EventSleeper, Reconcilable, Reconciler, deadline_after, event_select, sleep, spawn,
};
use log::{debug, error, info, trace, warn};
use macaddr::MacAddr6;

use crate::{CarPlayServerSession, CarPlaySessionIdentity, PairedPhone, PhoneConnectStatus, PhoneSelectionHandle, parse_peer_mac};

const MAC_HEALTHCHECK_INTERVAL: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_millis(5500);
const SEEN_RECENTLY_WINDOW: Duration = Duration::from_secs(30);
/// Default minimum BR/EDR RSSI (in dBm) required for a reachable phone to be treated as
/// inside the car rather than inside a nearby house. Overridable via `picker_min_rssi=<dBm>`
/// in `/persist/config.txt`.
const DEFAULT_PICKER_MIN_RSSI: i8 = -68;
const PERSIST_CONFIG_PATH: &str = "/persist/config.txt";

fn parse_picker_min_rssi(contents: &str) -> Option<i8> {
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(val) = line.strip_prefix("picker_min_rssi=") {
            if let Ok(parsed) = val.trim().parse::<i8>() {
                return Some(parsed);
            }
        }
    }
    None
}

fn read_picker_min_rssi() -> i8 {
    fs::read_to_string(PERSIST_CONFIG_PATH)
        .ok()
        .as_deref()
        .and_then(parse_picker_min_rssi)
        .unwrap_or(DEFAULT_PICKER_MIN_RSSI)
}

/// Filters reachable phones for the startup picker using a minimum RSSI threshold (in dBm).
///
/// - Phones with `rssi >= min_rssi` (or unknown `rssi = None`) are considered inside the car.
/// - If at least one phone passes the threshold, only those nearby phones are returned,
///   so a weaker phone inside the house does not trigger the picker on a solo drive.
/// - If no reachable phone passes the threshold (e.g. phone buried in a bag in the boot),
///   fall back to all reachable phones so we never refuse a reachable phone.
fn filter_nearby_phones(probed: &[(PairedPhone, Option<i8>)], min_rssi: i8) -> Vec<PairedPhone> {
    let nearby: Vec<PairedPhone> = probed
        .iter()
        .filter(|(_, rssi)| rssi.is_none_or(|r| r >= min_rssi))
        .map(|(phone, _)| phone.clone())
        .collect();
    if !nearby.is_empty() {
        nearby
    } else {
        probed.iter().map(|(phone, _)| phone.clone()).collect()
    }
}

/// CarPlay HeadUnit (Wireless)
pub struct CarPlayWirelessGadget<T: AirPlayReceiverSink> {
    // AirPlay server
    server: Option<AirPlayServer>,
    // Bluetooth manager
    bluetooth: Option<BluetoothManager>,
    last_bt_peer: Option<MacAddr6>,
    last_synced_bt_peer: Option<MacAddr6>,
    last_bt_peer_task: Option<AbortOnDropHandle<()>>,
    phone_picker: PhoneSelectionHandle,
    name: String,

    hci: String,
    iface: String,
    ssid: String,
    pass: Option<String>,
    channel: Option<u8>,
    wpa: bool,

    // AirPlay shared state
    shared: AirPlayServerShared,

    // Dependencies
    homekit: HomekitStorageRef,
    mfi: Option<MfiDeficeRef>,

    // AirPlay sink
    sink: Arc<dyn Fn() -> T + Send + Sync + 'static>,

    invites_blocked: bool,
    last_mac: Option<MacAddr6>,
    last_mac_check: Option<Instant>,

    // BT "last-connect" cache file
    bt_last_connect_cache_file: Option<String>,
    bt_last_connect_cache_loaded: bool,

    burst_wakeups: bool,
}

impl<T: AirPlayReceiverSink> CarPlayWirelessGadget<T> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        homekit: HomekitStorageRef,
        mfi: Option<MfiDeficeRef>,
        shared: AirPlayServerShared,
        name: &str,

        hci: &str,
        iface: &str,
        ssid: &str,
        pass: Option<&str>,
        wpa: bool,
        channel: Option<u8>,

        bt_last_connect_cache_file: Option<&str>,
        phone_picker: PhoneSelectionHandle,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> Reconciler<Self> {
        Reconciler::new(
            Self {
                last_bt_peer: None,
                last_synced_bt_peer: None,
                last_bt_peer_task: None,
                phone_picker,
                name: name.into(),
                server: None,
                bluetooth: None,

                hci: hci.into(),
                iface: iface.into(),
                ssid: ssid.into(),
                pass: pass.map(|p| p.into()),
                wpa,
                channel,

                homekit,
                mfi,
                shared,
                sink: Arc::new(sink),
                invites_blocked: false,
                last_mac: None,
                last_mac_check: None,
                bt_last_connect_cache_file: bt_last_connect_cache_file.map(|p| p.into()),
                bt_last_connect_cache_loaded: false,
                burst_wakeups: false,
            },
            Ok(LocalState::Initial),
        )
    }
}

#[derive(thiserror::Error, Clone, PartialEq, Debug)]
pub enum CarPlayWirelessGadgetError {
    #[error("AirPlayServer: {0}")]
    AirPlayServer(ArcBox<io::Error>),
    #[error("Bonjour: {0}")]
    Bonjour(ArcBox<io::Error>),
    #[error("Bluetooth: {0}")]
    Bluetooth(ArcBox<BluetoothError>),

    #[error("MacAddressChanged: {prev} vs {current}")]
    MacAddressChanged { prev: MacAddr6, current: MacAddr6 },
    #[error("InterfaceGone: {0}")]
    InterfaceGone(GadgetError),
    #[error("Unexpected state")]
    UnexpectedState,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum CarPlayWirelessGadgetState {
    Initial,
    WaitingForBluetooth { hci: String },
    StartingBluetoothPower { hci: String, mac: MacAddr6 },
    StartingBluetooth { hci: String, mac: MacAddr6 },
    StartingLastConnect { hci: String, mac: MacAddr6, peer_mac: Option<MacAddr6> },

    WaitingForInterface { iface: String },
    WaitingForInterfaceRunning { iface: String, mac: MacAddr6 },
    WaitingForStableMulticast { iface: String, mac: MacAddr6 },
    StartingServer { iface: String, mac: MacAddr6 },

    Inviting,
    Receiving,
    Passive,
}

type LocalResult<T> = Result<T, LocalError>;
type LocalStatus = LocalResult<LocalState>;
type LocalError = CarPlayWirelessGadgetError;
type LocalState = CarPlayWirelessGadgetState;

impl<T> From<LocalError> for LocalResult<T> {
    fn from(value: LocalError) -> Self {
        Err(value)
    }
}

impl From<LocalState> for LocalStatus {
    fn from(value: LocalState) -> Self {
        Ok(value)
    }
}

impl<T: AirPlayReceiverSink> CarPlayWirelessGadget<T> {
    const RESTART_DELAY: Duration = Duration::from_millis(1000);

    pub fn get_bt_last_connect(&mut self) -> Option<MacAddr6> {
        if let Some(bt) = self.bluetooth.as_mut() {
            return bt.get_last_connected();
        }
        None
    }

    pub fn set_bt_last_connect_cache_file(&mut self, file: impl Into<String>) {
        self.bt_last_connect_cache_file.replace(file.into());
        self.bt_last_connect_cache_loaded = false;
    }

    fn load_bt_last_connect(&mut self) {
        if self.bt_last_connect_cache_loaded {
            return;
        }

        let Some(file) = self.bt_last_connect_cache_file.as_ref() else {
            return;
        };

        self.bt_last_connect_cache_loaded = true;

        let Ok(current) = fs::read_to_string(file) else {
            return;
        };

        match current.trim().parse::<MacAddr6>() {
            Ok(mac) => {
                self.last_bt_peer.replace(mac);
                self.last_synced_bt_peer.replace(mac);
            }
            Err(err) => {
                warn!("Failed to parse Bluetooth last-connect cache file {file}: {err:?}");
            }
        }
    }

    fn sync_bt_last_connect(&mut self) {
        let Some(last_connect) = self.get_bt_last_connect() else {
            return;
        };
        if self.last_synced_bt_peer == Some(last_connect) {
            return;
        }
        self.last_bt_peer.replace(last_connect);

        if let Some(file) = self.bt_last_connect_cache_file.as_ref() {
            let mac = last_connect.to_string();
            let content = format!("{mac}\n");
            if let Err(err) = fs::write(file, content) {
                warn!("Failed to sync Bluetooth last-connect cache file {file}: {err:?}");
            } else {
                self.last_synced_bt_peer.replace(last_connect);
            }
        } else {
            self.last_synced_bt_peer.replace(last_connect);
        }
    }

    fn find_active_session(&mut self) -> Option<AirPlayReceiverHandleRef> {
        if let Some(session) = self.shared.borrow()
            && self.iface == session.iface()
        {
            return Some(session);
        }

        None
    }

    pub fn set_invites_blocked(&mut self, blocked: bool) {
        self.invites_blocked = blocked;
    }

    fn effective_invites_blocked(&self) -> bool {
        self.invites_blocked || self.phone_picker.is_holding()
    }
}

/// Orders paired devices with `last_peer` first, then alphabetically by name.
fn sort_paired_devices(mut devices: Vec<PairedDevice>, last_peer: Option<MacAddr6>) -> Vec<PairedDevice> {
    devices.sort_by(|a, b| {
        let a_last = last_peer == Some(a.mac);
        let b_last = last_peer == Some(b.mac);
        b_last
            .cmp(&a_last)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.mac.as_bytes().cmp(b.mac.as_bytes()))
    });
    devices
}

async fn connect_target_peer(
    hci: &str,
    target: &PairedPhone,
    picker: &PhoneSelectionHandle,
    cancel_gen: u64,
    invite_timeout: Duration,
    disconnect_others: &[PairedPhone],
) {
    if picker.cancel_gen() != cancel_gen {
        return;
    }

    for other in disconnect_others {
        if other.mac != target.mac {
            if picker.cancel_gen() != cancel_gen {
                return;
            }
            let _ = BluetoothManager::disconnect_peer(hci, other.mac).await;
        }
    }

    let invited = tokio::select! {
        ok = invite_peer_with_timeout(hci, target.mac, invite_timeout) => ok,
        _ = picker.wait_cancelled(cancel_gen) => {
            info!("User cancelled connecting to {} ({}) during BT invite", target.name, target.mac);
            let hci_owned = hci.to_string();
            let mac = target.mac;
            spawn(async move {
                let _ = BluetoothManager::disconnect_peer(&hci_owned, mac).await;
            })
            .detach();
            return;
        }
    };

    if invited {
        // Wait for the AirPlay Wi-Fi session to come up (CarPlayWirelessGadget aborts this
        // task as soon as the session is active). If Wi-Fi handoff stalls or user cancels,
        // bail out cleanly rather than leaving `allowed_peer` locked.
        tokio::select! {
            _ = sleep(Duration::from_secs(25)) => {
                warn!(
                    "Phone {} ({}) accepted BT invite but did not establish Wi-Fi CarPlay; returning to probe",
                    target.name, target.mac
                );
                if picker.cancel_gen() == cancel_gen {
                    picker.set_idle();
                }
            }
            _ = picker.wait_cancelled(cancel_gen) => {
                info!("User cancelled connecting to {} ({}) while awaiting Wi-Fi CarPlay", target.name, target.mac);
                let hci_owned = hci.to_string();
                let mac = target.mac;
                spawn(async move {
                    let _ = BluetoothManager::disconnect_peer(&hci_owned, mac).await;
                })
                .detach();
            }
        }
        return;
    }

    warn!(
        "Phone {} ({}) did not complete connect within timeout; returning to probe",
        target.name, target.mac
    );
    if picker.cancel_gen() == cancel_gen {
        picker.set_idle();
    }
}

/// Runs the smart Bluetooth auto-connect / multi-phone picker workflow while no CarPlay session is active:
/// - 0 paired phones: wait quietly on the starting screen for Bluetooth pairing.
/// - 1 paired phone: auto-connect directly (same fast/slow retry behaviour as stock).
/// - 2+ paired phones: probe which paired phones are in range; if 1 is in range auto-connect to it,
///   if 2+ are in range show the interactive picker screen and wait for user choice.
async fn run_phone_connector(hci: String, last_peer: Option<MacAddr6>, picker: PhoneSelectionHandle) {
    loop {
        let cancel_gen = picker.cancel_gen();
        if let Some(target) = picker.take_switch_target() {
            info!("Explicit phone switch requested -> {} ({})", target.name, target.mac);

            // Disconnect any other paired phones over Bluetooth so only the chosen phone
            // receives Wi-Fi handoff.
            let others: Vec<PairedPhone> = if let Ok(paired) = BluetoothManager::list_paired_devices(&hci).await {
                let sorted = sort_paired_devices(paired, Some(target.mac));
                let cache: Vec<PairedPhone> = sorted
                    .iter()
                    .map(|d| PairedPhone {
                        mac: d.mac,
                        name: d.name.clone(),
                    })
                    .collect();
                picker.set_paired_cache(cache.clone());
                cache
            } else {
                picker.paired_cache()
            };

            connect_target_peer(&hci, &target, &picker, cancel_gen, Duration::from_secs(25), &others).await;
            continue;
        }

        if let Some(chosen) = picker.take_chosen() {
            info!("User selected phone: {} ({})", chosen.name, chosen.mac);
            let others = picker.paired_cache();
            connect_target_peer(&hci, &chosen, &picker, cancel_gen, Duration::from_secs(25), &others).await;
            continue;
        }

        // If the user cancelled back to the phone picker, hold right there without re-probing
        // until they pick a phone (or a switch target arrives).
        if matches!(picker.status(), PhoneConnectStatus::Selecting { .. }) {
            picker.wait_bt_event().await;
            continue;
        }

        let paired = match BluetoothManager::list_paired_devices(&hci).await {
            Ok(list) => {
                let sorted = sort_paired_devices(list, last_peer);
                picker.set_paired_cache(
                    sorted
                        .iter()
                        .map(|d| PairedPhone {
                            mac: d.mac,
                            name: d.name.clone(),
                        })
                        .collect(),
                );
                sorted
            }
            Err(err) => {
                debug!("Failed to list paired BlueZ devices: {err:?}");
                sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        match paired.len() {
            0 => {
                picker.set_idle();
                tokio::select! {
                    _ = sleep(Duration::from_secs(2)) => {}
                    _ = picker.wait_bt_event() => {}
                }
            }
            1 => {
                let dev = &paired[0];
                info!("Single paired phone ({} / {}), auto-connecting", dev.name, dev.mac);
                // Keep Idle (start screen) while paging until the phone responds or connects.
                picker.set_idle();
                let cancel_gen = picker.cancel_gen();
                connect_single_peer(&hci, dev.mac, Some(&dev.name), &picker).await;
                // Wait for AirPlay Wi-Fi session (task is aborted once live), or bail on cancel/stall.
                tokio::select! {
                    _ = sleep(Duration::from_secs(25)) => {
                        warn!(
                            "Single paired phone {} ({}) accepted BT invite but did not establish Wi-Fi CarPlay; retrying",
                            dev.name, dev.mac
                        );
                        if picker.cancel_gen() == cancel_gen {
                            picker.set_idle();
                        }
                    }
                    _ = picker.wait_cancelled(cancel_gen) => {
                        info!("User cancelled connecting to {} ({})", dev.name, dev.mac);
                        let hci_owned = hci.clone();
                        let mac = dev.mac;
                        spawn(async move {
                            let _ = BluetoothManager::disconnect_peer(&hci_owned, mac).await;
                        })
                        .detach();
                    }
                }
            }
            _ => {
                info!(
                    "Found {} paired phones; probing which are in range",
                    paired.len()
                );
                // Hold unsolicited Wi-Fi/AirPlay handoff during the short reachability probe
                // so a second phone in range doesn't get skipped by a race.
                picker.set_probing_hold(true);

                let min_rssi = read_picker_min_rssi();
                let mut probed: Vec<(PairedPhone, Option<i8>)> = Vec::new();
                for dev in &paired {
                    let result = if dev.connected {
                        let rssi = BluetoothManager::read_peer_rssi(&hci, dev.mac).await;
                        PeerProbeResult { reachable: true, rssi }
                    } else {
                        let res = BluetoothManager::probe_device_in_range(&hci, dev.mac, PROBE_TIMEOUT).await;
                        if res.reachable {
                            res
                        } else if picker.was_seen_recently(dev.mac, SEEN_RECENTLY_WINDOW) {
                            let rssi = BluetoothManager::read_peer_rssi(&hci, dev.mac).await;
                            PeerProbeResult { reachable: true, rssi }
                        } else {
                            res
                        }
                    };
                    info!(
                        "Paired phone {} ({}): in_range={} rssi={:?} (min_rssi={})",
                        dev.name, dev.mac, result.reachable, result.rssi, min_rssi
                    );
                    if result.reachable {
                        probed.push((
                            PairedPhone {
                                mac: dev.mac,
                                name: dev.name.clone(),
                            },
                            result.rssi,
                        ));
                    }
                }
                let in_range = filter_nearby_phones(&probed, min_rssi);
                if in_range.len() < probed.len() {
                    info!(
                        "Filtered {} weak phone(s) below {} dBm; {} nearby",
                        probed.len() - in_range.len(),
                        min_rssi,
                        in_range.len()
                    );
                }

                match in_range.len() {
                    0 => {
                        info!("No paired phones currently in range; waiting on start screen");
                        picker.set_idle();
                        tokio::select! {
                            _ = sleep(Duration::from_secs(4)) => {}
                            _ = picker.wait_bt_event() => {}
                        }
                    }
                    1 => {
                        let only = &in_range[0];
                        info!(
                            "Exactly one paired phone in range ({} / {}), auto-connecting",
                            only.name, only.mac
                        );
                        let cancel_gen = picker.cancel_gen();
                        picker.set_connecting(only.mac, only.name.clone());
                        connect_target_peer(&hci, only, &picker, cancel_gen, Duration::from_secs(20), &[]).await;
                    }
                    _ => {
                        info!(
                            "{} paired phones in range; prompting user to choose",
                            in_range.len()
                        );
                        picker.set_selecting(in_range.clone());

                        // Wait until the user picks a phone on the head unit screen/knob.
                        let (chosen, cancel_gen) = loop {
                            let cg = picker.cancel_gen();
                            if let Some(c) = picker.take_chosen() {
                                break (c, cg);
                            }
                            if picker.has_switch_target() {
                                break (PairedPhone { mac: MacAddr6::nil(), name: String::new() }, cg);
                            }
                            picker.wait_bt_event().await;
                        };
                        if chosen.mac == MacAddr6::nil() && picker.has_switch_target() {
                            continue;
                        }

                        info!("User selected phone: {} ({})", chosen.name, chosen.mac);
                        connect_target_peer(&hci, &chosen, &picker, cancel_gen, Duration::from_secs(25), &in_range).await;
                    }
                }
            }
        }
    }
}

async fn connect_single_peer(hci: &str, peer_mac: MacAddr6, name: Option<&str>, picker: &PhoneSelectionHandle) {
    const INVITE_DEADLINE: Duration = Duration::from_secs(60);
    const INVITE_RETRY: Duration = Duration::from_millis(100);
    const INVITE_RETRY_SLOW: Duration = Duration::from_secs(10);

    let invite_deadline = Instant::now() + INVITE_DEADLINE;
    let mut last_err = None;
    let mut slow = false;

    loop {
        match BluetoothManager::invite_iphone(hci, &peer_mac).await {
            Ok(_) => {
                info!("Successful reconnect to iPhone peer {peer_mac}");
                if let Some(dev_name) = name {
                    picker.set_connecting(peer_mac, dev_name.to_string());
                }
                return;
            }
            Err(err) => {
                last_err.replace(err);
            }
        }

        let remaining = invite_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if !slow {
                slow = true;
                if let Some(err) = last_err.as_ref() {
                    warn!(
                        "Failed to reconnect to iPhone peer {peer_mac} before invite deadline: {err:?}; retrying every {INVITE_RETRY_SLOW:?}"
                    );
                }
            }
            sleep(INVITE_RETRY_SLOW).await;
            continue;
        }

        sleep(remaining.min(INVITE_RETRY)).await;
    }
}

async fn invite_peer_with_timeout(hci: &str, peer_mac: MacAddr6, timeout: Duration) -> bool {
    const RETRY: Duration = Duration::from_millis(250);
    let deadline = Instant::now() + timeout;

    loop {
        match BluetoothManager::invite_iphone(hci, &peer_mac).await {
            Ok(_) => {
                info!("Successfully invited iPhone peer {peer_mac}");
                return true;
            }
            Err(err) => {
                debug!("Invite attempt to {peer_mac} failed: {err:?}");
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        sleep(remaining.min(RETRY)).await;
    }
}

impl<T: AirPlayReceiverSink> AsyncShutdown for CarPlayWirelessGadget<T> {
    async fn shutdown(&mut self) {
        self.server.take().shutdown().await;

        self.bluetooth.take();
        self.last_bt_peer_task.take();
        self.phone_picker.set_idle();
    }
}

impl<T: AirPlayReceiverSink> EventSleeper for CarPlayWirelessGadget<T> {
    async fn sleep(&mut self) -> Option<catplay_util::EventToken> {
        event_select!(deadline_after(if self.burst_wakeups {
            Duration::from_millis(50)
        } else {
            // AirPlay does not provide a callback when a session is released,
            // so we periodically check find_active_session(). This fallback
            // exists primarily to detect that session release.
            Duration::from_millis(500)
        }))
    }
}

impl<T: AirPlayReceiverSink> Reconcilable for CarPlayWirelessGadget<T> {
    type Output = LocalStatus;

    async fn on_update(&mut self, new: LocalStatus) -> LocalStatus {
        match new {
            Ok(ref ok) => info!("Progressing -> {ok:?}"),
            Err(ref err) => error!("Entered error state: {err:?}"),
        };

        if new.is_err() {
            debug!("Cleaning up due to error state");
            if let Some(mut server) = self.server.take() {
                server.shutdown().await;
            }
            self.bluetooth.take();
            self.last_mac.take();
            self.last_mac_check.take();
            self.last_bt_peer_task.take();
            self.phone_picker.set_idle();
        }

        self.burst_wakeups = match new {
            Err(_) => true,
            Ok(LocalState::Inviting | LocalState::Receiving | LocalState::Passive) => false,
            Ok(_) => true,
        };

        new
    }

    async fn render(&mut self, prev: LocalStatus, update: Instant) -> LocalStatus {
        let Ok(_status) = prev.as_ref() else {
            let err = prev.err().unwrap();

            if update.elapsed() > Self::RESTART_DELAY {
                return LocalState::Initial.into();
            }

            return err.into();
        };

        self.load_bt_last_connect();
        self.sync_bt_last_connect();

        // Rate-limited interface MAC healthcheck (audit B3: avoid socket+ioctl every 50 ms).
        if let Some(last_mac) = self.last_mac
            && self
                .last_mac_check
                .is_none_or(|t| t.elapsed() >= MAC_HEALTHCHECK_INTERVAL)
        {
            self.last_mac_check = Some(Instant::now());
            let mac = NcmHelper::find_mac_address(&self.iface);
            match mac {
                Ok(v) if v != last_mac => {
                    return Err(LocalError::MacAddressChanged {
                        prev: last_mac,
                        current: v,
                    });
                }
                Err(err) => {
                    return Err(LocalError::InterfaceGone(err));
                }
                _ => {}
            }
        }

        match _status {
            LocalState::Initial => LocalState::WaitingForBluetooth { hci: self.hci.clone() }.into(),
            LocalState::WaitingForBluetooth { hci } => {
                let mac = match BluetoothManager::query_mac(hci).await {
                    Err(err) => {
                        trace!("BlueZ is down: {err:?}");
                        return LocalState::WaitingForBluetooth { hci: hci.into() }.into();
                    }
                    Ok(v) => v,
                };

                debug!("Discovered Bluetooth MAC: {mac}");
                LocalState::StartingBluetooth { hci: hci.clone(), mac }.into()
            }
            LocalState::StartingBluetooth { hci, mac } => {
                let mfi = self.mfi.clone();
                let identity = CarPlaySessionIdentity {
                    name: self.name.clone(),
                    model_identifier: "WirelessCarPlay".into(),
                    manufacturer: "Wireless CarPlay".into(),
                    display_name: self.name.clone(),
                    ncm_iface: None,
                    bt_mac: Some(*mac),
                    wifi_ssid: Some(self.ssid.clone()),
                    wifi_passphrase: self.pass.clone(),
                    wifi_is_wpa: self.wpa,
                    wifi_channel: self.channel,
                    is_usb_transport: false,
                    has_gps: true,
                    wants_now_playing: false,
                    ..CarPlaySessionIdentity::default()
                };

                let cb = move || CarPlayServerSession::new(mfi.clone(), identity.clone()).0;
                let mut mgr = BluetoothManager::new(false, true, true, hci, cb);
                let picker_for_bt = self.phone_picker.clone();
                mgr.set_peer_filter(Arc::new(move |peer| {
                    picker_for_bt.note_peer_seen(peer);
                    !picker_for_bt.is_peer_blocked(peer)
                }));
                mgr.start()
                    .await
                    .map_err(|e| LocalError::Bluetooth(e.into()))?;

                self.bluetooth.replace(mgr);

                LocalState::StartingBluetoothPower {
                    hci: hci.into(),
                    mac: *mac,
                }
                .into()
            }
            LocalState::StartingBluetoothPower { hci, mac } => {
                // If possible, our app will be the first to set Powered = true;
                // this isn't strictly necessary, but reduces chances of a race where iOS caches SDP profiles without iAP2

                if let Err(err) = BluetoothManager::start_power(hci, &self.name).await {
                    debug!("Could not power-up Bluetooth: {err:?}");

                    // Repeated Powered = true attempts also automate unglitching process of some Realtek chips
                    return LocalState::StartingBluetoothPower {
                        hci: hci.into(),
                        mac: *mac,
                    }
                    .into();
                }

                LocalState::WaitingForInterface { iface: self.iface.clone() }.into()
            }
            LocalState::WaitingForInterface { iface } => {
                let mac = NcmHelper::find_mac_address(iface);
                match mac {
                    Ok(mac) => {
                        self.last_mac.replace(mac);
                        self.last_mac_check = Some(Instant::now());
                        LocalState::WaitingForInterfaceRunning {
                            iface: iface.to_string(),
                            mac,
                        }
                    }
                    .into(),
                    Err(_) => LocalState::WaitingForInterface { iface: iface.to_string() }.into(),
                }
            }
            LocalState::WaitingForInterfaceRunning { iface, mac } => {
                let stable = NcmHelper::is_iface_running(iface);

                match stable {
                    Ok(true) => LocalState::WaitingForStableMulticast {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                    _ => LocalState::WaitingForInterfaceRunning {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                }
            }

            LocalState::WaitingForStableMulticast { iface, mac } => {
                let stable = NcmHelper::is_mdns_v6_stable(iface);

                match stable {
                    Ok(_) => LocalState::StartingServer {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                    Err(_) => LocalState::WaitingForStableMulticast {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                }
            }

            LocalState::StartingServer { iface, mac } => {
                const SERVER_BIND_PORT: u16 = 5000;

                let sink = self.sink.clone();
                let mut server = AirPlayServer::new(
                    SERVER_BIND_PORT,
                    *mac,
                    iface,
                    self.homekit.clone(),
                    self.mfi.clone(),
                    self.shared.clone(),
                    AirPlayReceiverProfile::CarPlay,
                    move || (sink)(),
                );
                let picker_for_invite = self.phone_picker.clone();
                server.set_invite_filter(Arc::new(move |id| {
                    if let Some(peer_mac) = parse_peer_mac(id) {
                        !picker_for_invite.is_peer_blocked(peer_mac)
                    } else {
                        !picker_for_invite.is_holding() && picker_for_invite.allowed_peer().is_none()
                    }
                }));
                let picker_for_session = self.phone_picker.clone();
                server.set_session_filter(Arc::new(move |device_id, name| {
                    !picker_for_session.is_airplay_peer_blocked(device_id, name)
                }));

                self.last_mac.replace(*mac);
                self.last_mac_check = Some(Instant::now());
                server
                    .bind()
                    .await
                    .map_err(|err| LocalError::AirPlayServer(err.into()))?;
                server
                    .start_advertise()
                    .map_err(|err| LocalError::Bonjour(err.into()))?;
                self.server.replace(server);

                LocalState::StartingLastConnect {
                    hci: self.hci.clone(),
                    mac: *mac,
                    peer_mac: self.last_bt_peer,
                }
                .into()
            }
            LocalState::StartingLastConnect { hci, peer_mac, .. } => {
                if self.last_bt_peer_task.is_none() {
                    let hci = hci.clone();
                    let last_peer = *peer_mac;
                    let picker = self.phone_picker.clone();
                    let task = spawn(run_phone_connector(hci, last_peer, picker));
                    self.last_bt_peer_task.replace(task);
                }
                match self.effective_invites_blocked() {
                    true => LocalState::Passive.into(),
                    false => LocalState::Inviting.into(),
                }
            }
            LocalState::Inviting {} => {
                if let Some(session) = self.find_active_session() {
                    self.phone_picker
                        .clear_for_active_session(session.peer_device_id(), session.peer_name());
                    return LocalState::Receiving.into();
                }

                let Some(server) = self.server.as_mut() else {
                    return LocalError::UnexpectedState.into();
                };

                server.start_inviting();

                match self.effective_invites_blocked() {
                    true => LocalState::Passive.into(),
                    false => LocalState::Inviting.into(),
                }
            }
            LocalState::Receiving | LocalState::Passive => {
                let Some(server) = self.server.as_mut() else {
                    return LocalError::UnexpectedState.into();
                };
                server.stop_inviting();

                let active_session = self.find_active_session();
                let session_active = active_session.is_some();

                if _status == &LocalState::Receiving
                    && let Some(ref session) = active_session
                {
                    self.last_bt_peer_task.take(); // Stop connector task while CarPlay is live
                    self.phone_picker
                        .clear_for_active_session(session.peer_device_id(), session.peer_name());
                }

                // The session just ended (e.g. phone Wi-Fi dropped or user tapped Switch Phone).
                // Re-enter the smart phone connector so we either switch directly to the requested
                // phone, auto-reconnect (1 phone in range), or re-prompt (2+ paired phones in range).
                if _status == &LocalState::Receiving
                    && !session_active
                    && let Some(mac) = self.last_mac
                {
                    self.phone_picker.clear_active_session();
                    let peer_mac = self.get_bt_last_connect().or(self.last_bt_peer);
                    info!("Session ended, restarting phone discovery/reconnect (last={peer_mac:?})");
                    return LocalState::StartingLastConnect {
                        hci: self.hci.clone(),
                        mac,
                        peer_mac,
                    }
                    .into();
                }

                match session_active {
                    false if self.effective_invites_blocked() => LocalState::Passive.into(),
                    false => LocalState::Inviting.into(),
                    true => LocalState::Receiving.into(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone(mac: [u8; 6], name: &str) -> PairedPhone {
        PairedPhone {
            mac: MacAddr6::from(mac),
            name: name.to_string(),
        }
    }

    #[test]
    fn filter_nearby_drops_weak_house_phone() {
        let milo = phone([0xAC, 0xDF, 0xA1, 0x07, 0xB0, 0x08], "Milo");
        let lily = phone([0x68, 0xEF, 0xDC, 0xE2, 0x22, 0x4E], "Lily");
        let res = filter_nearby_phones(&[(milo.clone(), Some(-45)), (lily, Some(-78))], -68);
        assert_eq!(res, vec![milo]);
    }

    #[test]
    fn filter_nearby_keeps_both_when_both_in_car() {
        let milo = phone([0xAC, 0xDF, 0xA1, 0x07, 0xB0, 0x08], "Milo");
        let lily = phone([0x68, 0xEF, 0xDC, 0xE2, 0x22, 0x4E], "Lily");
        let res = filter_nearby_phones(&[(milo.clone(), Some(-48)), (lily.clone(), Some(-56))], -68);
        assert_eq!(res, vec![milo, lily]);
    }

    #[test]
    fn filter_nearby_falls_back_when_all_below_threshold() {
        let milo = phone([0xAC, 0xDF, 0xA1, 0x07, 0xB0, 0x08], "Milo");
        let res = filter_nearby_phones(&[(milo.clone(), Some(-75))], -68);
        assert_eq!(res, vec![milo]);
    }

    #[test]
    fn filter_nearby_fails_open_when_rssi_unknown() {
        let milo = phone([0xAC, 0xDF, 0xA1, 0x07, 0xB0, 0x08], "Milo");
        let lily = phone([0x68, 0xEF, 0xDC, 0xE2, 0x22, 0x4E], "Lily");
        let res = filter_nearby_phones(&[(milo.clone(), Some(-45)), (lily.clone(), None)], -68);
        assert_eq!(res, vec![milo, lily]);
    }

    #[test]
    fn parse_picker_min_rssi_reads_override() {
        let cfg = "wifi_name=Wireless CarPlay\n# picker_min_rssi=-50\npicker_min_rssi=-62\n";
        assert_eq!(parse_picker_min_rssi(cfg), Some(-62));
        assert_eq!(parse_picker_min_rssi("wifi_name=Wireless CarPlay\n"), None);
    }
}
