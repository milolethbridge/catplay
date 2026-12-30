use crate::{
    proxy_rpc::{HidUiEvent, OverlayPeerState, OverlayPolicy},
    ui::{
        PhoneOption, SwitchPhoneHit, SwitchPhoneOption, UiState, hit_test_connecting_cancel, hit_test_phone_card,
        hit_test_switch_phone,
    },
};
use catplay_bt::BluezManager;
use catplay_carplay_rx_gadget::{PairedPhone, PhoneConnectStatus, PhoneSelectionHandle};
use catplay_util::{EventReconciler, EventSleeper, EventToken, LazyAsync, deadline_after, event_select};
use log::{debug, info, warn};
use macaddr::MacAddr6;
use std::time::{Duration, Instant};

const CONNECTING_TICK_INTERVAL: Duration = Duration::from_millis(600);

/// High-level action requested by the UI overlay that `CarManager` must carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    /// Tear down the current iPhone CarPlay session and connect directly to `PairedPhone`.
    SwitchPhone(PairedPhone),
    /// Forward the real `RequestUI` command to the car head unit (exit to VW menu).
    ReturnToCarUi,
}

pub struct OverlayPolicyDefault {
    bluez: LazyAsync<BluezManager>,
    phone_picker: PhoneSelectionHandle,
    width: u32,
    height: u32,
    dpi: f32,
    peer: OverlayPeerState,
    overlay: Option<UiState>,
    selected_idx: usize,
    connecting_ticks: usize,
    last_connecting_tick: Instant,

    // In-session "Switch Phone" app overlay state
    switcher_open: bool,
    switcher_devices: Vec<PairedPhone>,
    switcher_selected: usize,
    switcher_refresh: Option<LazyAsync<Vec<PairedPhone>>>,
    pending_action: Option<OverlayAction>,
}

impl OverlayPolicyDefault {
    pub fn new(width: u32, height: u32, dpi: f32, phone_picker: PhoneSelectionHandle) -> Self {
        Self {
            bluez: LazyAsync::new(Self::start_pin_agent),
            phone_picker,
            width,
            height,
            dpi,
            peer: OverlayPeerState::Unconnected,
            overlay: None,
            selected_idx: 0,
            connecting_ticks: 0,
            last_connecting_tick: Instant::now(),
            switcher_open: false,
            switcher_devices: Vec::new(),
            switcher_selected: 0,
            switcher_refresh: None,
            pending_action: None,
        }
    }

    /// Opens the in-session Switch Phone overlay over the active CarPlay screen.
    pub fn open_phone_switcher(&mut self) {
        let active_mac = self.phone_picker.active_peer();
        let mut devices = self.phone_picker.paired_cache();
        Self::sort_switcher_devices(&mut devices, active_mac);
        self.switcher_selected = Self::default_switcher_focus(&devices, active_mac);
        self.switcher_devices = devices;
        self.switcher_open = true;
        self.switcher_refresh = Some(LazyAsync::new(Self::fetch_paired_devices));
        info!(
            "Opened in-session Switch Phone overlay ({} cached paired phones)",
            self.switcher_devices.len()
        );
    }

    /// Closes the in-session Switch Phone overlay (returns to live CarPlay).
    pub fn close_phone_switcher(&mut self) {
        if self.switcher_open {
            self.switcher_open = false;
            self.switcher_refresh = None;
        }
    }

    pub fn take_action(&mut self) -> Option<OverlayAction> {
        self.pending_action.take()
    }

    fn sort_switcher_devices(devices: &mut [PairedPhone], active_mac: Option<MacAddr6>) {
        devices.sort_by(|a, b| {
            let a_active = active_mac == Some(a.mac);
            let b_active = active_mac == Some(b.mac);
            b_active
                .cmp(&a_active)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.mac.as_bytes().cmp(b.mac.as_bytes()))
        });
    }

    fn default_switcher_focus(devices: &[PairedPhone], active_mac: Option<MacAddr6>) -> usize {
        let visible = devices.len().min(4);
        if let Some(idx) = devices.iter().take(visible).position(|d| active_mac != Some(d.mac)) {
            idx
        } else {
            // Only the active phone is paired: default knob focus to "Back to CarPlay"
            visible
        }
    }

    async fn fetch_paired_devices() -> Vec<PairedPhone> {
        match BluezManager::new().list_paired_devices("hci0").await {
            Ok(list) => list
                .into_iter()
                .map(|d| PairedPhone {
                    mac: d.mac,
                    name: d.name,
                })
                .collect(),
            Err(err) => {
                debug!("Failed to refresh paired devices for Switch Phone overlay: {err}");
                Vec::new()
            }
        }
    }

    fn activate_switcher_index(&mut self, focus_idx: usize) {
        let visible = self.switcher_devices.len().min(4);
        let active_mac = self.phone_picker.active_peer();

        if focus_idx < visible {
            let chosen = self.switcher_devices[focus_idx].clone();
            if active_mac == Some(chosen.mac) {
                info!("Switch Phone: active phone {} tapped; returning to CarPlay", chosen.name);
                self.close_phone_switcher();
            } else {
                info!("Switch Phone: switching to {} ({})", chosen.name, chosen.mac);
                self.close_phone_switcher();
                self.pending_action = Some(OverlayAction::SwitchPhone(chosen));
            }
        } else if focus_idx == visible {
            info!("Switch Phone: Back to CarPlay selected");
            self.close_phone_switcher();
        } else if focus_idx == visible + 1 {
            info!("Switch Phone: VW Menu selected");
            self.close_phone_switcher();
            self.pending_action = Some(OverlayAction::ReturnToCarUi);
        }
    }

    async fn start_pin_agent() -> BluezManager {
        loop {
            let mut mgr = BluezManager::new();
            match mgr.register_pin_agent().await {
                Ok(()) => {
                    if let Err(err) = mgr.set_discoverable("hci0", true).await {
                        warn!("Failed to set BlueZ adapter discoverable: {err}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    if let Err(err) = mgr.set_pairable("hci0", true).await {
                        warn!("Failed to set BlueZ adapter pairable: {err}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    return mgr;
                }
                Err(err) => {
                    debug!("BlueZ agent not available: {err}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

impl OverlayPolicy for OverlayPolicyDefault {
    fn overlay(&mut self) -> Option<UiState> {
        // 1. Bluetooth pairing prompt takes priority even over an active session so a second phone
        // can be paired cleanly without unplugging or disconnecting the first phone.
        if let Some(req) = self
            .bluez
            .as_ref()
            .as_ref()
            .and_then(|bluez| bluez.get_pairing_request())
        {
            return Some(UiState::Pairing {
                device: req.remote_name.unwrap_or("iPhone".into()),
                pin: format!("{:06}", req.passkey),
            });
        }

        // 2. If a mid-session phone switch was just triggered, immediately hold the Connecting
        // screen while the old RTSP session winds down (prevents flashing back to CarPlay).
        if self.phone_picker.has_switch_target()
            && let PhoneConnectStatus::Connecting { name, .. } = self.phone_picker.status()
        {
            if self.last_connecting_tick.elapsed() >= CONNECTING_TICK_INTERVAL {
                self.connecting_ticks = self.connecting_ticks.wrapping_add(1);
                self.last_connecting_tick = Instant::now();
            }
            return Some(UiState::Connecting {
                device: name,
                ticks: self.connecting_ticks,
            });
        }

        // 3. In-session Switch Phone app overlay (triggered from CarPlay's "Switch Phone" icon).
        if self.peer != OverlayPeerState::Unconnected {
            if !self.switcher_open {
                return None;
            }
            let active_mac = self.phone_picker.active_peer();
            let visible = self.switcher_devices.len().min(4);
            let total_focus = visible + 2;
            if self.switcher_selected >= total_focus {
                self.switcher_selected = Self::default_switcher_focus(&self.switcher_devices, active_mac);
            }
            let ui_devices = self
                .switcher_devices
                .iter()
                .take(visible)
                .map(|d| SwitchPhoneOption {
                    mac: d.mac.to_string(),
                    name: d.name.clone(),
                    active: active_mac == Some(d.mac),
                })
                .collect();
            return Some(UiState::SwitchPhone {
                devices: ui_devices,
                selected: self.switcher_selected,
            });
        }

        match self.phone_picker.status() {
            PhoneConnectStatus::Selecting { devices } if !devices.is_empty() => {
                if self.selected_idx >= devices.len() {
                    self.selected_idx = 0;
                }
                let ui_devices = devices
                    .into_iter()
                    .map(|d| PhoneOption {
                        mac: d.mac.to_string(),
                        name: d.name,
                    })
                    .collect();
                Some(UiState::SelectPhone {
                    devices: ui_devices,
                    selected: self.selected_idx,
                })
            }
            PhoneConnectStatus::Connecting { name, .. } => {
                if self.last_connecting_tick.elapsed() >= CONNECTING_TICK_INTERVAL {
                    self.connecting_ticks = self.connecting_ticks.wrapping_add(1);
                    self.last_connecting_tick = Instant::now();
                }
                Some(UiState::Connecting {
                    device: name,
                    ticks: self.connecting_ticks,
                })
            }
            _ => Some(UiState::WaitingForConnection),
        }
    }

    fn on_hid_event(&mut self, event: HidUiEvent) -> bool {
        // 1. Active Bluetooth pairing prompt: accept on tap release or select/button press.
        if let Some(req) = self
            .bluez
            .as_ref()
            .as_ref()
            .and_then(|bluez| bluez.get_pairing_request())
        {
            if matches!(
                event,
                HidUiEvent::TouchUp { .. } | HidUiEvent::SelectPress | HidUiEvent::AnyButton
            ) {
                info!("Accepting Bluetooth pairing via HID event: {event:?}");
                req.accept();
            }
            return false;
        }

        // 1b. Active Connecting screen (unconnected or mid-session switch winding down):
        // allow tapping the Cancel button or pressing the rotary knob to abort immediately.
        let showing_connecting = matches!(self.phone_picker.status(), PhoneConnectStatus::Connecting { .. })
            && (self.peer == OverlayPeerState::Unconnected || self.phone_picker.has_switch_target());
        if showing_connecting {
            match event {
                HidUiEvent::TouchUp { x, y } => {
                    if hit_test_connecting_cancel(x, y, self.width, self.height, self.dpi) {
                        info!("Connecting screen: Cancel tapped");
                        self.phone_picker.cancel_connecting();
                    }
                }
                HidUiEvent::SelectPress => {
                    info!("Connecting screen: Cancel triggered via knob");
                    self.phone_picker.cancel_connecting();
                }
                HidUiEvent::TouchDown { .. } | HidUiEvent::DialDelta(_) | HidUiEvent::AnyButton => {}
            }
            return false;
        }

        // 2. Active in-session Switch Phone overlay: consume touch & rotary knob events.
        if self.peer != OverlayPeerState::Unconnected {
            if !self.switcher_open {
                return true;
            }
            let visible = self.switcher_devices.len().min(4);
            let total_focus = visible + 2;
            match event {
                HidUiEvent::TouchDown { x, y } => {
                    if let Some(hit) = hit_test_switch_phone(visible, x, y, self.width, self.height, self.dpi) {
                        self.switcher_selected = match hit {
                            SwitchPhoneHit::Card(idx) => idx,
                            SwitchPhoneHit::BackToCarPlay => visible,
                            SwitchPhoneHit::VwMenu => visible + 1,
                        };
                    }
                }
                HidUiEvent::TouchUp { x, y } => {
                    if let Some(hit) = hit_test_switch_phone(visible, x, y, self.width, self.height, self.dpi) {
                        let focus_idx = match hit {
                            SwitchPhoneHit::Card(idx) => idx,
                            SwitchPhoneHit::BackToCarPlay => visible,
                            SwitchPhoneHit::VwMenu => visible + 1,
                        };
                        self.switcher_selected = focus_idx;
                        self.activate_switcher_index(focus_idx);
                    }
                }
                HidUiEvent::DialDelta(delta) => {
                    let len = total_focus as isize;
                    let step = if delta > 0 { 1 } else { -1 };
                    self.switcher_selected = ((self.switcher_selected as isize + step).rem_euclid(len)) as usize;
                }
                HidUiEvent::SelectPress => {
                    let idx = self.switcher_selected.min(total_focus.saturating_sub(1));
                    self.activate_switcher_index(idx);
                }
                HidUiEvent::AnyButton => {}
            }
            return false;
        }

        // 3. Unconnected multi-phone selection screen: touchscreen tap or rotary knob scroll/confirm.
        if let PhoneConnectStatus::Selecting { devices } = self.phone_picker.status()
            && !devices.is_empty()
        {
            match event {
                HidUiEvent::TouchDown { x, y } => {
                    if let Some(idx) = hit_test_phone_card(devices.len(), x, y, self.width, self.height, self.dpi) {
                        self.selected_idx = idx;
                    }
                }
                HidUiEvent::TouchUp { x, y } => {
                    if let Some(idx) = hit_test_phone_card(devices.len(), x, y, self.width, self.height, self.dpi) {
                        self.selected_idx = idx;
                        if let Some(chosen) = self.phone_picker.choose_index(idx) {
                            info!("Phone picker touch selected [{}]: {}", idx, chosen.name);
                        }
                    }
                }
                HidUiEvent::DialDelta(delta) => {
                    let len = devices.len() as isize;
                    let step = if delta > 0 { 1 } else { -1 };
                    self.selected_idx = ((self.selected_idx as isize + step).rem_euclid(len)) as usize;
                }
                HidUiEvent::SelectPress => {
                    let idx = self.selected_idx.min(devices.len() - 1);
                    if let Some(chosen) = self.phone_picker.choose_index(idx) {
                        info!("Phone picker knob selected [{}]: {}", idx, chosen.name);
                    }
                }
                HidUiEvent::AnyButton => {}
            }
            return false;
        }

        true
    }

    fn set_peer_state(&mut self, state: OverlayPeerState) {
        if state == OverlayPeerState::Unconnected {
            self.switcher_open = false;
            self.switcher_refresh = None;
        }
        self.peer = state;
    }
}

impl EventReconciler for OverlayPolicyDefault {
    type Error = ();

    async fn reconcile(&mut self) -> Result<(), Self::Error> {
        if let Some(refresh) = self.switcher_refresh.as_mut()
            && let Some(mut fresh) = refresh.take()
        {
            self.switcher_refresh = None;
            if !fresh.is_empty() {
                self.phone_picker.set_paired_cache(fresh.clone());
                let active_mac = self.phone_picker.active_peer();
                let was_empty = self.switcher_devices.is_empty();
                Self::sort_switcher_devices(&mut fresh, active_mac);
                self.switcher_devices = fresh;
                if was_empty {
                    self.switcher_selected = Self::default_switcher_focus(&self.switcher_devices, active_mac);
                }
            }
        }
        self.overlay = self.overlay();
        Ok(())
    }
}

impl EventSleeper for OverlayPolicyDefault {
    async fn sleep(&mut self) -> Option<EventToken> {
        let picker = self.phone_picker.clone();
        let is_connecting = matches!(picker.status(), PhoneConnectStatus::Connecting { .. });
        if is_connecting {
            event_select!(
                self.bluez,
                self.switcher_refresh,
                deadline_after(CONNECTING_TICK_INTERVAL)
            )
        } else {
            event_select!(self.bluez, self.switcher_refresh)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn sample_picker() -> (PhoneSelectionHandle, MacAddr6, MacAddr6) {
        let picker = PhoneSelectionHandle::new();
        let m1 = MacAddr6::from_str("AA:BB:CC:DD:EE:01").unwrap();
        let m2 = MacAddr6::from_str("AA:BB:CC:DD:EE:02").unwrap();
        picker.set_paired_cache(vec![
            PairedPhone { mac: m1, name: "Alex's iPhone".into() },
            PairedPhone { mac: m2, name: "Sam's iPhone".into() },
        ]);
        picker.set_active_peer(Some(m1));
        (picker, m1, m2)
    }

    #[tokio::test]
    async fn switch_phone_overlay_selects_other_phone_and_supports_back_and_vw_menu() {
        let (picker, m1, m2) = sample_picker();
        let dpi = 800.0 / (174.0 / 25.4);
        let mut policy = OverlayPolicyDefault::new(800, 480, dpi, picker.clone());
        policy.set_peer_state(OverlayPeerState::Connected);

        // Closed by default during CarPlay; HID passes through.
        assert_eq!(policy.overlay(), None);
        assert!(policy.on_hid_event(HidUiEvent::SelectPress));

        // Open Switch Phone overlay -> defaults focus to first non-active phone (Sam's iPhone at idx 1).
        policy.open_phone_switcher();
        match policy.overlay() {
            Some(UiState::SwitchPhone { devices, selected }) => {
                assert_eq!(devices.len(), 2);
                assert!(devices[0].active);
                assert_eq!(devices[0].mac, m1.to_string());
                assert!(!devices[1].active);
                assert_eq!(devices[1].mac, m2.to_string());
                assert_eq!(selected, 1);
            }
            other => panic!("expected SwitchPhone overlay, got {other:?}"),
        }

        // Pressing Select switches to Sam's iPhone and closes switcher.
        assert!(!policy.on_hid_event(HidUiEvent::SelectPress));
        assert_eq!(
            policy.take_action(),
            Some(OverlayAction::SwitchPhone(PairedPhone {
                mac: m2,
                name: "Sam's iPhone".into()
            }))
        );
        assert_eq!(policy.overlay(), None);

        // Re-open, dial to Back to CarPlay (idx 2), press Select -> closes with no action.
        policy.open_phone_switcher();
        assert!(!policy.on_hid_event(HidUiEvent::DialDelta(1)));
        assert!(!policy.on_hid_event(HidUiEvent::SelectPress));
        assert_eq!(policy.take_action(), None);
        assert_eq!(policy.overlay(), None);

        // Re-open, dial twice to VW Menu (idx 3), press Select -> emits ReturnToCarUi.
        policy.open_phone_switcher();
        assert!(!policy.on_hid_event(HidUiEvent::DialDelta(1)));
        assert!(!policy.on_hid_event(HidUiEvent::DialDelta(1)));
        assert!(!policy.on_hid_event(HidUiEvent::SelectPress));
        assert_eq!(policy.take_action(), Some(OverlayAction::ReturnToCarUi));
        assert_eq!(policy.overlay(), None);
    }

    #[tokio::test]
    async fn connecting_cancel_button_returns_immediately_to_phone_picker() {
        let (picker, _m1, m2) = sample_picker();
        let dpi = 800.0 / (174.0 / 25.4);
        let mut policy = OverlayPolicyDefault::new(800, 480, dpi, picker.clone());
        policy.set_peer_state(OverlayPeerState::Unconnected);

        picker.set_connecting(m2, "Sam's iPhone".into());
        assert!(matches!(policy.overlay(), Some(UiState::Connecting { .. })));

        // Tapping outside the Cancel pill (e.g. near top logo) must not cancel.
        assert!(!policy.on_hid_event(HidUiEvent::TouchUp { x: 400, y: 120 }));
        assert!(matches!(policy.overlay(), Some(UiState::Connecting { .. })));

        // Tapping the Cancel pill (centered at 50%, 84.5% -> 400, 406) cancels immediately to SelectPhone.
        assert!(!policy.on_hid_event(HidUiEvent::TouchUp { x: 400, y: 406 }));
        assert!(matches!(policy.overlay(), Some(UiState::SelectPhone { devices, .. }) if devices.len() == 2));

        // Rotary knob SelectPress on Connecting also cancels immediately.
        picker.set_connecting(m2, "Sam's iPhone".into());
        assert!(matches!(policy.overlay(), Some(UiState::Connecting { .. })));
        assert!(!policy.on_hid_event(HidUiEvent::SelectPress));
        assert!(matches!(policy.overlay(), Some(UiState::SelectPhone { devices, .. }) if devices.len() == 2));
    }
}
