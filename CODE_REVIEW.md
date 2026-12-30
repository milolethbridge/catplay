# Codebase Review & Hardening (V821B / 2018 VW Polo)

Target hardware: Allwinner V821B (single-core 32-bit RISC-V `rv32gc`, 64 MB RAM, 16 MB SPI-NOR flash), RTL8733BS Wi-Fi/BT, musl libc.

## Implemented in this fork

### Correctness & Stability Fixes
1. **VW Delphi MIB2 `/info` integer/float revision parsing** (`carplay/catplay_carplay/src/msg/info.rs`): `deserialize_flex_string` accepts string, integer, and floating-point plist values for `firmwareRevision` and `hardwareRevision` (fixes crash on 2018 VW Polo MIB2).
2. **Removed crash on missing car display in `/info`** (`c2a/catplay_c2a/src/prod_gadget.rs`): replaced `CarManager::new(...).await.expect("TODO")` with logged error handling.
3. **Clear stale TX session handle on disconnect** (`c2a/catplay_c2a/src/prod_gadget.rs`): drops dead `last_tx` once `CarManager` exits so wireless invites return to blocked and reconnects don't hand a closed proxy channel to an iPhone.
4. **Prevent `ModesArbiter` wedge on failed `ChangeModes`** (`c2a/catplay_c2a/src/proxy_rpc/modes_arbiter.rs`, `car_manager.rs`): added `on_peer_change_modes_failed()` so aborted or errored mode switches release the arbiter FIFO instead of stalling subsequent mode transitions.
5. **Non-blocking HCI mgmt reads with timeout + proper EOF handling** (`bluetooth/catplay_bt/src/hci_socket.rs`): replaced unbounded blocking `libc::read()` loop with `poll()` timeout and explicit `UnexpectedEof` on `len == 0` so the single-core async runtime cannot hang during BT init.
6. **Non-blocking RFCOMM socket before tokio handoff** (`bluetooth/catplay_iap2_bt/src/lib.rs`): calls `set_nonblocking(true)` before wrapping the RFCOMM fd in `tokio::net::TcpStream`.
7. **Avoid holding `std::sync::Mutex` across NAL serialization and socket writes** (`carplay/catplay_carplay/src/screen/tx/screen_tx_session.rs`): pops frames under lock, then serializes and writes outside the lock.
8. **Removed panics on reachable TX/client paths** (`c2a/catplay_c2a/src/proxy_rpc/tx_adapter.rs`, `catplay_carplay_tx_gadget/src/carplay_client_session.rs`): guarded missing handle / start timestamp instead of `expect()`/`unwrap()`.
9. **Safe `ifr_name` bounds check** (`usb/catplay_iap2_usb/src/ncm_helper.rs`): validates interface name length against `IFNAMSIZ` and NUL-terminates before ioctl.
10. **RGBA byte-order consistency for text rendering** (`c2a/catplay_fb/src/surface.rs`): unified font blending with the surface's `[R, G, B, A]` layout so non-greyscale text colours render accurately.
11. **Head-unit backpressure tolerance + bounded frame queue** (`c2a/catplay_c2a/src/proxy_rpc/proxy_screen.rs`): caps in-flight video frames to 8 with an RAII `FrameAck` guard and drops excess frames + requests a fresh IDR keyframe instead of tearing down the CarPlay video session on a 500 ms head-unit stall.
12. **AES-CTR error propagation on video hot path** (`carplay/catplay_carplay/src/screen/screen_frame_codec.rs`): replaced `.expect()` panics in AES-CTR encode/decode with recoverable `RtspError` returns.
13. **Async D-Bus device-name lookup in PIN agent** (`bluetooth/catplay_bt/src/bluez_pin_agent.rs`): replaced `dbus::blocking` inside `RequestConfirmation` with an async `dbus_tokio` lookup + 800 ms timeout inside `method_with_cr_async`.

### Performance & Memory (64 MB / single-core RISC-V)
1. **Reuse `IntraEncoder` across UI frames** (`c2a/catplay_c2a/src/ui/ui_renderer.rs`): eliminates allocating/freeing a ~2 MiB zeroed encoder buffer on every UI state change.
2. **Cache persistent D-Bus connection in `BluezManager`** (`bluetooth/catplay_bt/src/bluez_manager.rs`): avoids spawning a blocking thread and new D-Bus system handshake on every adapter/device call.
3. **Eliminate per-tick filesystem + ioctl polling in wireless reconciler** (`catplay_carplay_rx_gadget/src/server_wireless.rs`): caches `last_bt_peer` in memory and throttles MAC health checks to 2 s intervals.
4. **Release build tuning** (`Cargo.toml`): enabled `panic = "abort"`, `strip = true`, `lto = "thin"`, and `opt-level = 3` on video/audio/crypto hot crates.
5. **Trim hot-path logging & clones** (`c2a/catplay_fb/src/renderer.rs`, `c2a/catplay_c2a/src/proxy_rpc/overlay_manager.rs`, `car_manager.rs`, `catplay_carplay_rx_gadget/src/iap2_session.rs`): removed per-op `warn!` + `Instant::now()` in render loop, eliminated redundant `UiState`, `Command`, and `NowPlaying` clones.
6. **Removed redundant per-stream tokio runtime & OS thread** (`carplay/catplay_carplay/src/carplay_rx/sink/receiver.rs`): runs `screen_rx` accept on the main runtime instead of `spawn_fork`.
7. **O(1) TX frame queue tracking + zero steady-state AVCC clones** (`carplay/catplay_carplay/src/screen/tx/screen_tx_proxy.rs`, `screen_tx_session.rs`): tracks queued frames with `AtomicUsize` and checks `last_config != Some(config)` before cloning `AvccConfigExtended`.
