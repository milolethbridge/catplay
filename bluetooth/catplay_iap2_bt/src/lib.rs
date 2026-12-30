use std::{io, str::FromStr};
use std::{net::TcpStream, sync::Mutex};
use std::{sync::Arc, time::Duration};

pub use catplay_bt::{PairedDevice, PeerProbeResult};
use catplay_bt::{BluezError, BluezManager, CARPLAY_EIR_ACCESSORY, CARPLAY_EIR_PHONE, CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES, HciSocket};
use catplay_iap2_client::{
    CsmRemote, CsmSession, CsmSessionCallback,
    tokio::{AsyncClient, AsyncClientStream},
};
use catplay_util::{EventReconciler, event_select, sleep, spawn_blocking};
use log::{error, info, warn};
use macaddr::MacAddr6;

#[derive(thiserror::Error, Debug)]
pub enum BluetoothError {
    #[error("Invalid adapter name: {0}")]
    InvalidAdapter(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("BlueZ error: {0}")]
    Bluez(#[from] BluezError),
}

pub type BluetoothResult<T> = Result<T, BluetoothError>;

/// Callback invoked for every incoming Bluetooth iAP2 connection.
/// Return `true` to accept the session, or `false` to reject/drop it (e.g. while phone picker is open).
pub type PeerAcceptFilter = Arc<dyn Fn(MacAddr6) -> bool + Send + Sync + 'static>;

pub struct BluetoothManager {
    hcihacks: bool,
    carplay: bool,
    server: bool,

    enabled: bool,
    mac_addr: Option<String>,
    adapter: String,
    bluez: Option<BluezManager>,
    csm: CsmSessionCallback,
    peer_filter: Option<PeerAcceptFilter>,

    last_connect: Arc<Mutex<Option<MacAddr6>>>,
}

impl BluetoothManager {
    pub fn new<T: CsmSession, F: Fn() -> T + Send + Sync + 'static>(
        server: bool,
        hcihacks: bool,
        carplay: bool,
        adapter: &str,
        csm: F,
    ) -> Self {
        let csm: CsmSessionCallback = Arc::new(move || Box::new(csm()));

        Self {
            server,
            hcihacks,
            carplay,

            enabled: false,
            mac_addr: None,
            adapter: adapter.into(),
            bluez: None,
            csm,
            peer_filter: None,
            last_connect: Default::default(),
        }
    }

    pub fn set_peer_filter(&mut self, filter: PeerAcceptFilter) {
        self.peer_filter = Some(filter);
    }

    /// Sets Powered = true on Bluetooth adapter.
    pub async fn start_power(adapter: &str, alias: &str) -> BluetoothResult<()> {
        let bluez = BluezManager::new();
        bluez.set_alias(adapter, alias).await?;
        bluez.set_powered(adapter, true).await?;
        Ok(())
    }

    /// Invites trusted iPhone to connect to iAP2 profile.
    pub async fn invite_iphone(adapter: &str, iphone_bt_mac: &MacAddr6) -> BluetoothResult<()> {
        let bluez = BluezManager::new();
        bluez
            .iap2_connect(adapter, &iphone_bt_mac.to_string())
            .await?;
        Ok(())
    }

    /// Lists all paired Bluetooth devices known to BlueZ on `adapter`.
    pub async fn list_paired_devices(adapter: &str) -> BluetoothResult<Vec<PairedDevice>> {
        let bluez = BluezManager::new();
        Ok(bluez.list_paired_devices(adapter).await?)
    }

    /// Probes whether a paired Bluetooth device is currently in range without launching CarPlay,
    /// returning reachability and live ACL RSSI (in dBm) when available.
    pub async fn probe_device_in_range(adapter: &str, mac: MacAddr6, timeout: Duration) -> PeerProbeResult {
        BluezManager::probe_device_in_range(adapter, mac, timeout).await
    }

    /// Queries the live BR/EDR connection RSSI (in dBm) for an already-connected peer.
    pub async fn read_peer_rssi(adapter: &str, mac: MacAddr6) -> Option<i8> {
        BluezManager::read_peer_rssi(adapter, mac).await
    }

    /// Disconnects a Bluetooth peer from `adapter`.
    pub async fn disconnect_peer(adapter: &str, mac: MacAddr6) -> BluetoothResult<()> {
        let bluez = BluezManager::new();
        Ok(bluez.disconnect_peer(adapter, mac).await?)
    }

    /// Query local MAC address of Bluetooth device.
    ///
    /// Early in the boot process this function may fail, and can be externally retried again in intervals.
    pub async fn query_mac(adapter: &str) -> BluetoothResult<MacAddr6> {
        let bluez = BluezManager::new();
        let addr = bluez.get_address(adapter).await?;
        let mac = MacAddr6::from_str(&addr).map_err(|_| io::Error::other("invalid MAC address"))?;
        Ok(mac)
    }

    /// Starts Bluetooth iAP2 server - requires BlueZ to be running and given HCI device to be active.
    ///
    /// Early in the boot process this function may fail, and can be externally retried again in intervals.
    pub async fn start(&mut self) -> BluetoothResult<()> {
        let bluez = BluezManager::new();
        let adapter = &self.adapter;

        fn parse_hci_number(iface: &str) -> Option<u16> {
            let hci = iface.strip_prefix("hci")?;
            hci.parse::<u16>().ok()
        }

        let adapter_index = match parse_hci_number(&self.adapter) {
            Some(num) => num,
            None => {
                return Err(BluetoothError::InvalidAdapter(self.adapter.clone()));
            }
        };

        info!("Querying Bluez for adapters...");
        let addr = bluez.get_address(adapter).await?;
        info!("Found BT addr = {} at adapter {}", addr, adapter);

        self.mac_addr.replace(addr);
        self.enabled = true;
        self.bluez.replace(bluez);

        // TODO: detect BlueZ restart and re-register
        self.start_iap2().await?;

        const HCIHACK_ATTEMPTS: usize = 40;
        const HCIHACKS_DELAY: Duration = Duration::from_millis(50);

        for attempt in 1..=HCIHACK_ATTEMPTS {
            // Sometimes we get MGMT status "Busy" while bluetoothd is still settling.
            match self.do_hcihacks(adapter_index).await {
                Ok(()) => {
                    if self.hcihacks && self.carplay {
                        if attempt == 1 {
                            info!("Applied CarPlay HCI tweaks");
                        } else {
                            info!("Applied CarPlay HCI tweaks after {} attempts", attempt);
                        }
                    }
                    return Ok(());
                }
                Err(_) if attempt < HCIHACK_ATTEMPTS => {
                    sleep(HCIHACKS_DELAY).await;
                }
                Err(err) => {
                    warn!("Failed to apply CarPlay HCI tweaks after {HCIHACK_ATTEMPTS} attempts: {err}");
                    return Ok(());
                }
            }
        }

        Ok(())
    }

    async fn do_hcihacks(&self, adapter_index: u16) -> io::Result<()> {
        let hcihacks = self.hcihacks;
        let carplay = self.carplay;
        let server = self.server;

        spawn_blocking(move || {
            let hci = HciSocket::new(adapter_index)?;

            if hcihacks && carplay && !server {
                hci.add_uuid(CARPLAY_EIR_ACCESSORY)
                    .map_err(|err| io::Error::new(err.kind(), format!("failed to register CarPlay BT Accessory EIR: {}", err)))?;
            }
            if hcihacks && carplay && server {
                hci.add_uuid(CARPLAY_EIR_PHONE)
                    .map_err(|err| io::Error::new(err.kind(), format!("failed to register CarPlay BT iPhone EIR: {}", err)))?;
            }

            if hcihacks && carplay && !server {
                hci.set_class(CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES)
                    .map_err(|err| io::Error::new(err.kind(), format!("failed to update HCI class to match CarPlay receiver: {}", err)))?;
            }

            Ok(())
        })
        .await
        .map_err(|e| io::Error::other(format!("hcihacks task join error: {e}")))?
    }

    pub fn get_last_connected(&mut self) -> Option<MacAddr6> {
        *self.last_connect.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn start_iap2(&mut self) -> BluetoothResult<()> {
        let handle = tokio::runtime::Handle::current();
        let csm = self.csm.clone();
        let server = self.server;
        let peer_filter = self.peer_filter.clone();

        let last_connect = self.last_connect.clone();
        self.bluez
            .as_mut()
            .unwrap()
            .register_iap2(server, move |conn| {
                info!("New Bluetooth iAP2 conn from peer: {}", conn.peer);

                if let Some(ref filter) = peer_filter
                    && !filter(conn.peer)
                {
                    info!("Holding/rejecting incoming BT iAP2 conn from {} (waiting on phone selection)", conn.peer);
                    return;
                }

                last_connect
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .replace(conn.peer);

                let std_stream = TcpStream::from(conn.socket);
                if let Err(err) = std_stream.set_nonblocking(true) {
                    error!("Failed to set Bluetooth RFCOMM socket non-blocking: {err}");
                    return;
                }
                let socket = tokio::net::TcpStream::from_std(std_stream);
                let session = (csm)();

                match socket {
                    Err(err) => {
                        error!("Failed to wrap Bluetooth socket: {}", err);
                    }
                    Ok(socket) => {
                        handle.spawn(async move {
                            let task = AsyncClient::new(server, CsmRemote::bluetooth(conn.peer, conn.local), session);
                            let mut t = AsyncClientStream::new(task.0, task.1, socket);

                            loop {
                                if let Err(err) = t.reconcile().await {
                                    warn!("Reached final/error state for Bluetooth iAP2 session with {}: {}", conn.peer, err);
                                    return;
                                }

                                event_select!(t);
                            }
                        });
                    }
                }
            })
            .await?;

        info!("Started iAP2 Bluetooth server");
        Ok(())
    }
}
