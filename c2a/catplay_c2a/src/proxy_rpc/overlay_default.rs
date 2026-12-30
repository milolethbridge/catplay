use crate::{
    proxy_rpc::{HidUiEvent, OverlayPeerState, OverlayPolicy},
    ui::{PhoneOption, UiState, hit_test_phone_card},
};
use catplay_bt::BluezManager;
use catplay_carplay_rx_gadget::{PhoneConnectStatus, PhoneSelectionHandle};
use catplay_util::{EventReconciler, EventSleeper, EventToken, LazyAsync, deadline_after, event_select};
use log::{debug, info, warn};
use std::time::{Duration, Instant};

const CONNECTING_TICK_INTERVAL: Duration = Duration::from_millis(600);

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
        if self.peer != OverlayPeerState::Unconnected {
            return None;
        }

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
        if self.peer != OverlayPeerState::Unconnected {
            return true;
        }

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

        // 2. Multi-phone selection screen: touchscreen tap or rotary knob scroll/confirm.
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
        self.peer = state;
    }
}

impl EventReconciler for OverlayPolicyDefault {
    type Error = ();

    async fn reconcile(&mut self) -> Result<(), Self::Error> {
        self.overlay = self.overlay();
        Ok(())
    }
}

impl EventSleeper for OverlayPolicyDefault {
    async fn sleep(&mut self) -> Option<EventToken> {
        let picker = self.phone_picker.clone();
        let is_connecting = matches!(picker.status(), PhoneConnectStatus::Connecting { .. });
        if is_connecting {
            event_select!(self.bluez, deadline_after(CONNECTING_TICK_INTERVAL))
        } else {
            self.bluez.sleep().await
        }
    }
}
