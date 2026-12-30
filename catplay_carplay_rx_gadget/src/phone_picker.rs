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

struct Inner {
    status: PhoneConnectStatus,
    /// While `true`, unsolicited AirPlay/iAP2 sessions are held back so the user can choose.
    holding: bool,
    /// If `Some(mac)`, only that peer is allowed to establish an iAP2/Wi-Fi handoff.
    allowed_peer: Option<MacAddr6>,
    /// User's chosen phone from the picker (consumed by the wireless connector task).
    chosen_peer: Option<PairedPhone>,
    /// Explicit mid-session phone switch requested from the CarPlay "Switch Phone" app.
    switch_target: Option<PairedPhone>,
    /// Bluetooth MAC of the phone currently connected in CarPlay (if known).
    active_peer: Option<MacAddr6>,
    /// Cached list of paired phones from BlueZ so the in-session switcher opens instantaneously.
    paired_cache: Vec<PairedPhone>,
    /// Peers recently seen initiating a Bluetooth connection (proves they are in range).
    seen_peers: HashMap<MacAddr6, Instant>,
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
                paired_cache: Vec::new(),
                seen_peers: HashMap::new(),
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

    /// Returns `true` if incoming iAP2 Wi-Fi handoff for `peer` should be blocked right now.
    pub fn is_peer_blocked(&self, peer: MacAddr6) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.holding {
            return true;
        }
        if let Some(allowed) = guard.allowed_peer {
            return allowed != peer;
        }
        false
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
        self.update_state(PhoneConnectStatus::Connecting { mac, name }, false, Some(mac));
    }

    pub fn allowed_peer(&self) -> Option<MacAddr6> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).allowed_peer
    }

    pub fn set_active_peer(&self, mac: Option<MacAddr6>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active_peer = mac;
    }

    pub fn active_peer(&self) -> Option<MacAddr6> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active_peer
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
    /// Locks `allowed_peer` to `target.mac` so the previously connected phone cannot race back in
    /// over Bluetooth or Wi-Fi while the switch is underway.
    pub fn request_switch(&self, target: PairedPhone) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.holding = false;
            guard.allowed_peer = Some(target.mac);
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

    pub fn clear_for_active_session(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.switch_target.is_some() {
            // A mid-session phone switch is already queued; don't wipe its target/filter
            // before the old AirPlay RTSP session finishes tearing down.
            return;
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
            guard.allowed_peer = Some(phone.mac);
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

    pub async fn wait_ui_change(&self) {
        self.ui_notify.notified().await;
    }

    pub async fn wait_bt_event(&self) {
        self.bt_notify.notified().await;
    }

    fn update_state(&self, status: PhoneConnectStatus, holding: bool, allowed_peer: Option<MacAddr6>) {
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
            PairedPhone { mac: m1, name: "Milo's iPhone".into() },
            PairedPhone { mac: m2, name: "Lil's iPhone".into() },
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
                name: "Lil's iPhone".into()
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
            name: "Lil's iPhone".into(),
        });

        assert!(handle.has_switch_target());
        assert!(handle.is_peer_blocked(m1));
        assert!(!handle.is_peer_blocked(m2));

        // While old session is still winding down, clear_for_active_session must not clobber the switch
        handle.clear_for_active_session();
        assert!(handle.has_switch_target());
        assert!(handle.is_peer_blocked(m1));
        assert!(!handle.is_peer_blocked(m2));
        assert_eq!(
            handle.status(),
            PhoneConnectStatus::Connecting {
                mac: m2,
                name: "Lil's iPhone".into()
            }
        );

        let target = handle.take_switch_target().unwrap();
        assert_eq!(target.mac, m2);
        assert!(!handle.has_switch_target());
    }
}
