use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use macaddr::MacAddr6;
use tokio::sync::Notify;

/// A paired phone candidate discovered via BlueZ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedPhone {
    pub mac: MacAddr6,
    pub name: String,
}

/// High-level state of wireless multi-phone selection & connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneConnectStatus {
    /// Waiting for a paired phone or Bluetooth pairing.
    Idle,
    /// Two or more paired phones are in range; waiting for the user to choose.
    Selecting { devices: Vec<PairedPhone> },
    /// Connecting to a specific phone (auto-connected single phone or user-chosen).
    Connecting { mac: MacAddr6, name: String },
}

/// Parses a MAC address from Bonjour `_carplay-ctrl` `id` or AirPlay `InitialSetup.deviceID`.
/// Accepts colon-separated (`AA:BB:CC:DD:EE:FF`), hyphen-separated, or 12 raw hex digits.
pub fn parse_peer_mac(id: &str) -> Option<MacAddr6> {
    let trimmed = id.trim();
    if let Ok(mac) = trimmed.parse::<MacAddr6>() {
        return Some(mac);
    }
    if trimmed.len() == 12 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut bytes = [0u8; 6];
        for i in 0..6 {
            bytes[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16).ok()?;
        }
        return Some(MacAddr6::from(bytes));
    }
    None
}

fn normalize_phone_name(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{02BC}' | '`' => '\'',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn matches_phone(phone: &PairedPhone, device_id: Option<&str>, name: Option<&str>) -> bool {
    if let Some(mac) = device_id.and_then(parse_peer_mac)
        && mac == phone.mac
    {
        return true;
    }
    if let Some(raw_name) = name {
        let norm_candidate = normalize_phone_name(raw_name);
        let norm_phone = normalize_phone_name(&phone.name);
        if !norm_candidate.is_empty() && !norm_phone.is_empty() && norm_candidate == norm_phone {
            return true;
        }
    }
    false
}

struct Inner {
    status: PhoneConnectStatus,
    /// While `true`, unsolicited AirPlay/iAP2 sessions are held back so the user can choose.
    holding: bool,
    /// If `Some(phone)`, only that peer is allowed to establish an iAP2/Wi-Fi CarPlay session.
    allowed_peer: Option<PairedPhone>,
    /// User's chosen phone from the picker (consumed by the wireless connector task).
    chosen_peer: Option<PairedPhone>,
    /// Explicit mid-session phone switch requested from the CarPlay "Switch Phone" app.
    switch_target: Option<PairedPhone>,
    /// Bluetooth MAC of the phone currently connected in CarPlay (if known).
    active_peer: Option<MacAddr6>,
    /// Raw `InitialSetup.deviceID` of the live AirPlay session (re-resolved if `paired_cache` refreshes).
    active_session_id: Option<String>,
    /// Raw `InitialSetup.name` of the live AirPlay session (fallback match when iOS sends Wi-Fi MAC in `deviceID`).
    active_session_name: Option<String>,
    /// Cached list of paired phones from BlueZ so the in-session switcher opens instantaneously.
    paired_cache: Vec<PairedPhone>,
    /// Peers recently seen initiating a Bluetooth connection (proves they are in range).
    seen_peers: HashMap<MacAddr6, Instant>,
    /// Monotonic counter incremented whenever the user cancels an in-progress connection.
    cancel_gen: u64,
    /// Monotonic version counter bumped on every status change.
    version: u64,
}

/// Thread-safe handle shared between `CarPlayWirelessGadget`, `ProdGadget`, and `OverlayPolicyDefault`.
#[derive(Clone)]
pub struct PhoneSelectionHandle {
    inner: Arc<Mutex<Inner>>,
    /// Notified whenever `status` changes (wakes the UI overlay).
    ui_notify: Arc<Notify>,
    /// Notified whenever the user selects a phone or a peer is seen (wakes the BT task).
    bt_notify: Arc<Notify>,
}

impl Default for PhoneSelectionHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl PhoneSelectionHandle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                status: PhoneConnectStatus::Idle,
                holding: false,
                allowed_peer: None,
                chosen_peer: None,
                switch_target: None,
                active_peer: None,
                active_session_id: None,
                active_session_name: None,
                paired_cache: Vec::new(),
                seen_peers: HashMap::new(),
                cancel_gen: 0,
                version: 0,
            })),
            ui_notify: Arc::new(Notify::new()),
            bt_notify: Arc::new(Notify::new()),
        }
    }

    pub fn status(&self) -> PhoneConnectStatus {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).status.clone()
    }

    pub fn version(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).version
    }

    pub fn is_holding(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).holding
    }

    /// Returns `true` if incoming iAP2 / Bonjour invite for `peer` should be blocked right now.
    pub fn is_peer_blocked(&self, peer: MacAddr6) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.holding {
            return true;
        }
        if let Some(ref allowed) = guard.allowed_peer {
            return allowed.mac != peer;
        }
        false
    }

    /// Returns `true` if an incoming AirPlay RTSP `InitialSetup` from `(device_id, name)` should
    /// be rejected right now (e.g. while holding on the startup picker or switching to another phone).
    pub fn is_airplay_peer_blocked(&self, device_id: &str, name: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.holding {
            return true;
        }
        let Some(ref allowed) = guard.allowed_peer else {
            return false;
        };

        let dev_id = (!device_id.is_empty()).then_some(device_id);
        let dev_name = (!name.is_empty()).then_some(name);

        if matches_phone(allowed, dev_id, dev_name) {
            return false;
        }
        if let Some(cached) = guard.paired_cache.iter().find(|p| p.mac == allowed.mac)
            && matches_phone(cached, dev_id, dev_name)
        {
            return false;
        }
        if Self::resolve_mac_locked(&guard, dev_id, dev_name) == Some(allowed.mac) {
            return false;
        }
        true
    }

    /// Called when an incoming BT iAP2 connection arrives from `peer`.
    pub fn note_peer_seen(&self, peer: MacAddr6) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.seen_peers.insert(peer, Instant::now());
        }
        self.bt_notify.notify_waiters();
    }

    /// Returns `true` if `peer` was seen initiating BT within `window`.
    pub fn was_seen_recently(&self, peer: MacAddr6, window: Duration) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .seen_peers
            .get(&peer)
            .is_some_and(|at| at.elapsed() <= window)
    }

    pub fn set_idle(&self) {
        self.update_state(PhoneConnectStatus::Idle, false, None);
    }

    pub fn set_probing_hold(&self, holding: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.holding = holding;
        if holding {
            guard.allowed_peer = None;
        }
    }

    pub fn set_selecting(&self, devices: Vec<PairedPhone>) {
        self.update_state(PhoneConnectStatus::Selecting { devices }, true, None);
    }

    pub fn set_connecting(&self, mac: MacAddr6, name: String) {
        let allowed = PairedPhone {
            mac,
            name: name.clone(),
        };
        self.update_state(PhoneConnectStatus::Connecting { mac, name }, false, Some(allowed));
    }

    pub fn allowed_peer(&self) -> Option<MacAddr6> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allowed_peer
            .as_ref()
            .map(|p| p.mac)
    }

    pub fn set_active_peer(&self, mac: Option<MacAddr6>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_peer = mac;
        if mac.is_none() {
            guard.active_session_id = None;
            guard.active_session_name = None;
        }
    }

    /// Records the authoritative identity of the live AirPlay session from `InitialSetup`.
    pub fn set_active_session(&self, device_id: Option<&str>, name: Option<&str>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::record_active_session_locked(&mut guard, device_id, name);
    }

    /// Confirms the active session's Bluetooth MAC (e.g. from `Command::DisableBluetooth`).
    pub fn confirm_active_bt_mac(&self, mac: MacAddr6) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active_peer = Some(mac);
    }

    /// Clears the active session identity when the AirPlay CarPlay session disconnects.
    pub fn clear_active_session(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_peer = None;
        guard.active_session_id = None;
        guard.active_session_name = None;
    }

    pub fn active_peer(&self) -> Option<MacAddr6> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mac) = guard.active_peer
            && (guard.paired_cache.is_empty() || guard.paired_cache.iter().any(|p| p.mac == mac))
        {
            return Some(mac);
        }
        Self::resolve_mac_locked(
            &guard,
            guard.active_session_id.as_deref(),
            guard.active_session_name.as_deref(),
        )
        .or(guard.active_peer)
    }

    pub fn set_paired_cache(&self, devices: Vec<PairedPhone>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).paired_cache = devices;
    }

    pub fn paired_cache(&self) -> Vec<PairedPhone> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paired_cache
            .clone()
    }

    /// Requests an explicit mid-session switch to `target`.
    /// Locks `allowed_peer` to `target` so the previously connected phone cannot race back in
    /// over Bluetooth or Wi-Fi while the switch is underway.
    pub fn request_switch(&self, target: PairedPhone) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.holding = false;
            guard.allowed_peer = Some(target.clone());
            guard.chosen_peer = None;
            guard.switch_target = Some(target.clone());
            guard.status = PhoneConnectStatus::Connecting {
                mac: target.mac,
                name: target.name,
            };
            guard.version += 1;
        }
        self.ui_notify.notify_waiters();
        self.bt_notify.notify_waiters();
    }

    pub fn take_switch_target(&self) -> Option<PairedPhone> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .switch_target
            .take()
    }

    pub fn has_switch_target(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .switch_target
            .is_some()
    }

    /// Updates active-session identity and clears picker/filter state once CarPlay is live.
    ///
    /// If a mid-session `switch_target` is pending:
    /// - If the live session is still the OLD phone winding down, keep `switch_target`/`allowed_peer`
    ///   and the "Connecting..." overlay intact.
    /// - If the live session IS already the target phone (e.g. target connected directly over Wi-Fi
    ///   before `run_phone_connector` consumed `switch_target`), complete the switch cleanly.
    pub fn clear_for_active_session(&self, device_id: Option<&str>, name: Option<&str>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if device_id.is_some() || name.is_some() {
            Self::record_active_session_locked(&mut guard, device_id, name);
        }

        if let Some(ref target) = guard.switch_target {
            let target_connected = matches_phone(target, device_id, name)
                || Self::resolve_mac_locked(&guard, device_id, name) == Some(target.mac);
            if !target_connected {
                // Old session is still winding down; don't wipe the queued switch.
                return;
            }
            guard.switch_target = None;
        }

        guard.holding = false;
        guard.allowed_peer = None;
        guard.chosen_peer = None;
        if guard.status != PhoneConnectStatus::Idle {
            guard.status = PhoneConnectStatus::Idle;
            guard.version += 1;
            drop(guard);
            self.ui_notify.notify_waiters();
        }
    }

    /// Called by the UI overlay when the user taps/selects a phone index on the `SelectPhone` screen.
    pub fn choose_index(&self, idx: usize) -> Option<PairedPhone> {
        let chosen = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let PhoneConnectStatus::Selecting { ref devices } = guard.status else {
                return None;
            };
            let phone = devices.get(idx)?.clone();
            guard.chosen_peer = Some(phone.clone());
            guard.holding = false;
            guard.allowed_peer = Some(phone.clone());
            guard.status = PhoneConnectStatus::Connecting {
                mac: phone.mac,
                name: phone.name.clone(),
            };
            guard.version += 1;
            phone
        };
        self.ui_notify.notify_waiters();
        self.bt_notify.notify_waiters();
        Some(chosen)
    }

    pub fn take_chosen(&self) -> Option<PairedPhone> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chosen_peer
            .take()
    }

    pub fn cancel_gen(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_gen
    }

    /// Cancels an in-progress connection attempt (from the startup picker, auto-connect,
    /// or mid-session Switch Phone). Immediately returns to `SelectPhone` with `holding = true`
    /// when two or more paired phones are cached, or `Idle` otherwise, and wakes the BT connector
    /// so any in-flight invite or Wi-Fi wait aborts right away.
    pub fn cancel_connecting(&self) -> bool {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(guard.status, PhoneConnectStatus::Connecting { .. }) && guard.switch_target.is_none() {
                return false;
            }
            guard.cancel_gen = guard.cancel_gen.wrapping_add(1);
            guard.switch_target = None;
            guard.chosen_peer = None;
            guard.allowed_peer = None;
            if guard.paired_cache.len() >= 2 {
                guard.holding = true;
                guard.status = PhoneConnectStatus::Selecting {
                    devices: guard.paired_cache.clone(),
                };
            } else {
                guard.holding = false;
                guard.status = PhoneConnectStatus::Idle;
            }
            guard.version += 1;
        }
        self.ui_notify.notify_waiters();
        self.bt_notify.notify_waiters();
        true
    }

    /// Completes as soon as `cancel_connecting()` has been called after `since_gen`.
    pub async fn wait_cancelled(&self, since_gen: u64) {
        loop {
            let notified = self.bt_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.cancel_gen() != since_gen {
                return;
            }
            notified.await;
        }
    }

    pub async fn wait_ui_change(&self) {
        self.ui_notify.notified().await;
    }

    pub async fn wait_bt_event(&self) {
        self.bt_notify.notified().await;
    }

    fn resolve_mac_locked(guard: &Inner, device_id: Option<&str>, name: Option<&str>) -> Option<MacAddr6> {
        let parsed_mac = device_id.and_then(parse_peer_mac);
        if let Some(mac) = parsed_mac
            && guard.paired_cache.iter().any(|p| p.mac == mac)
        {
            return Some(mac);
        }
        if let Some(raw_name) = name {
            let norm = normalize_phone_name(raw_name);
            if !norm.is_empty()
                && let Some(found) = guard
                    .paired_cache
                    .iter()
                    .find(|p| normalize_phone_name(&p.name) == norm)
            {
                return Some(found.mac);
            }
        }
        parsed_mac
    }

    fn record_active_session_locked(guard: &mut Inner, device_id: Option<&str>, name: Option<&str>) {
        guard.active_session_id = device_id.filter(|s| !s.is_empty()).map(str::to_owned);
        guard.active_session_name = name.filter(|s| !s.is_empty()).map(str::to_owned);
        let resolved = Self::resolve_mac_locked(
            guard,
            guard.active_session_id.as_deref(),
            guard.active_session_name.as_deref(),
        );
        if resolved.is_some() {
            guard.active_peer = resolved;
        }
    }

    fn update_state(&self, status: PhoneConnectStatus, holding: bool, allowed_peer: Option<PairedPhone>) {
        let changed = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.holding = holding;
            guard.allowed_peer = allowed_peer;
            if guard.status != status {
                guard.status = status;
                guard.version += 1;
                true
            } else {
                false
            }
        };
        if changed {
            self.ui_notify.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn picker_holds_until_user_chooses_then_allows_only_chosen_peer() {
        let handle = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        let m2 = MacAddr6::from_str("AA:BB:CC:DD:EE:02").unwrap();

        handle.set_selecting(vec![
            PairedPhone { mac: m1, name: "Alex's iPhone".into() },
            PairedPhone { mac: m2, name: "Sam's iPhone".into() },
        ]);

        assert!(handle.is_holding());
        assert!(handle.is_peer_blocked(m1));
        assert!(handle.is_peer_blocked(m2));

        let chosen = handle.choose_index(1).unwrap();
        assert_eq!(chosen.mac, m2);
        assert!(!handle.is_holding());
        assert!(handle.is_peer_blocked(m1));
        assert!(!handle.is_peer_blocked(m2));
        assert_eq!(
            handle.status(),
            PhoneConnectStatus::Connecting {
                mac: m2,
                name: "Sam's iPhone".into()
            }
        );
        assert_eq!(handle.take_chosen().unwrap().mac, m2);
    }

    #[test]
    fn request_switch_locks_allowed_peer_and_survives_active_session_clear() {
        let handle = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        let m2 = MacAddr6::from_str("AA:BB:CC:DD:EE:02").unwrap();

        handle.set_active_peer(Some(m1));
        handle.request_switch(PairedPhone {
            mac: m2,
            name: "Sam's iPhone".into(),
        });

        assert!(handle.has_switch_target());
        assert!(handle.is_peer_blocked(m1));
        assert!(!handle.is_peer_blocked(m2));

        // While old session is still winding down, clear_for_active_session must not clobber the switch
        handle.clear_for_active_session(Some(&m1.to_string()), Some("Alex's iPhone"));
        assert!(handle.has_switch_target());
        assert!(handle.is_peer_blocked(m1));
        assert!(!handle.is_peer_blocked(m2));
        assert!(handle.is_airplay_peer_blocked(&m1.to_string(), "Alex's iPhone"));
        assert!(!handle.is_airplay_peer_blocked(&m2.to_string(), "Sam's iPhone"));
        assert_eq!(
            handle.status(),
            PhoneConnectStatus::Connecting {
                mac: m2,
                name: "Sam's iPhone".into()
            }
        );

        let target = handle.take_switch_target().unwrap();
        assert_eq!(target.mac, m2);
        assert!(!handle.has_switch_target());
    }

    #[test]
    fn airplay_session_resolves_active_peer_even_when_device_id_is_wifi_mac() {
        let handle = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        let m2 = MacAddr6::from_str("AA:BB:CC:DD:EE:02").unwrap();
        let wifi_mac_m2 = "12:34:56:78:9A:BC";

        handle.set_paired_cache(vec![
            PairedPhone { mac: m1, name: "Alex's iPhone".into() },
            PairedPhone { mac: m2, name: "Sam's iPhone".into() },
        ]);

        // Request switch to Sam's iPhone; old phone must be blocked over Wi-Fi, target allowed by name
        // even if iOS sends its Wi-Fi MAC in InitialSetup.deviceID (with curly apostrophe).
        handle.request_switch(PairedPhone {
            mac: m2,
            name: "Sam's iPhone".into(),
        });
        assert!(handle.is_airplay_peer_blocked("AA:BB:CC:DD:EE:01", "Alex\u{2019}s iPhone"));
        assert!(!handle.is_airplay_peer_blocked(wifi_mac_m2, "Sam\u{2019}s iPhone"));

        // Target connects directly over Wi-Fi before run_phone_connector consumes switch_target:
        // clear_for_active_session must complete the switch and resolve active_peer to m2's BT MAC.
        handle.clear_for_active_session(Some(wifi_mac_m2), Some("Sam\u{2019}s iPhone"));
        assert!(!handle.has_switch_target());
        assert_eq!(handle.status(), PhoneConnectStatus::Idle);
        assert_eq!(handle.active_peer(), Some(m2));
    }

    #[test]
    fn cancel_connecting_returns_to_selecting_and_blocks_peers_when_two_cached() {
        let handle = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        let m2 = MacAddr6::from_str("AA:BB:CC:DD:EE:02").unwrap();
        let phones = vec![
            PairedPhone { mac: m1, name: "Alex's iPhone".into() },
            PairedPhone { mac: m2, name: "Sam's iPhone".into() },
        ];
        handle.set_paired_cache(phones.clone());

        let g0 = handle.cancel_gen();
        handle.request_switch(phones[1].clone());
        assert!(handle.has_switch_target());
        assert!(!handle.is_holding());
        assert!(!handle.is_peer_blocked(m2));

        assert!(handle.cancel_connecting());
        assert_ne!(handle.cancel_gen(), g0);
        assert!(!handle.has_switch_target());
        assert!(handle.is_holding());
        assert!(handle.is_peer_blocked(m1));
        assert!(handle.is_peer_blocked(m2));
        assert!(handle.is_airplay_peer_blocked(&m2.to_string(), "Sam's iPhone"));
        assert_eq!(
            handle.status(),
            PhoneConnectStatus::Selecting { devices: phones }
        );
        // Second cancel while already Selecting is a no-op.
        assert!(!handle.cancel_connecting());
    }

    #[test]
    fn cancel_connecting_returns_to_idle_with_single_paired_phone() {
        let handle = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        handle.set_paired_cache(vec![PairedPhone {
            mac: m1,
            name: "Alex's iPhone".into(),
        }]);
        handle.set_connecting(m1, "Alex's iPhone".into());
        assert!(handle.cancel_connecting());
        assert!(!handle.is_holding());
        assert_eq!(handle.allowed_peer(), None);
        assert_eq!(handle.status(), PhoneConnectStatus::Idle);
    }

    #[test]
    fn active_peer_resolves_after_paired_cache_populates_and_disable_bt_confirms() {
        let handle = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        let m2 = MacAddr6::from_str("AA:BB:CC:DD:EE:02").unwrap();
        let wifi_mac_m1 = "02:11:22:33:44:55";

        // Session starts before paired_cache is loaded.
        handle.set_active_session(Some(wifi_mac_m1), Some("Alex\u{2019}s iPhone"));
        // Once paired_cache arrives, active_peer() resolves to Alex's real BT MAC.
        handle.set_paired_cache(vec![
            PairedPhone { mac: m1, name: "Alex's iPhone".into() },
            PairedPhone { mac: m2, name: "Sam's iPhone".into() },
        ]);
        assert_eq!(handle.active_peer(), Some(m1));

        // DisableBluetooth confirmation also pins active_peer directly.
        handle.clear_active_session();
        assert_eq!(handle.active_peer(), None);
        handle.confirm_active_bt_mac(m2);
        assert_eq!(handle.active_peer(), Some(m2));
    }
}
