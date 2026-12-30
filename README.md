# CatPlay (VW / Multi-Phone Fork)

A customised fork of [**catplay-labs/catplay**](https://github.com/catplay-labs/catplay) (based on `v0.40.0`) tailored for the **Allwinner V821B / RTL8733BS** wireless CarPlay dongle (tested on a white **MMB `ly5003`** USB-A adapter in a **2018 Volkswagen Polo** with a **Delphi MIB2** head unit).

All core CarPlay, AirPlay, HomeKit, MFi, and iAP2 protocol work comes from upstream [CatPlay](https://github.com/catplay-labs/catplay). This fork adds multi-phone switching, a dark unbranded VW-styled UI, MIB2 `/info` compatibility, and stability hardening for 64 MB single-core RISC-V dongles.

---

## Screenshots

Rendered at native 800×480 (117 DPI) directly from the framebuffer UI renderer:

| Startup (`Ready to connect`) | Connecting (with Cancel) |
| :---: | :---: |
| ![Startup screen](docs/screenshots/01_waiting_start.png) | ![Connecting screen](docs/screenshots/02_connecting.png) |

| Multi-Phone Startup Picker | In-Session Switch Phone Overlay |
| :---: | :---: |
| ![Select a Phone](docs/screenshots/04_select_phone.png) | ![Switch Phone](docs/screenshots/05_switch_phone.png) |

| Bluetooth Pairing |
| :---: |
| <img src="docs/screenshots/03_pairing.png" width="420" alt="Bluetooth Pairing"> |

---

## What's New in This Fork

### Multi-Phone Workflow
- **Smart startup picker with RSSI proximity filtering:** On boot, paired iPhones are probed via lightweight L2CAP SDP (`5.5 s` timeout) and checked for live Bluetooth RSSI:
  - **1 nearby phone:** auto-connects immediately.
  - **2+ nearby phones:** holds unsolicited connections and displays the interactive **Select a Phone** screen (supports both touchscreen taps and rotary knob scroll/select).
  - **Distant phones indoors:** filtered out when below `-68 dBm` (configurable in `/persist/config.txt`) so a phone left in the house doesn't trigger the picker on a solo drive.
- **In-session Switch Phone app:** Advertises a **Switch Phone** OEM icon right on the CarPlay home screen. Tapping it opens an overlay directly over live CarPlay to switch phones without unplugging, with **Back to CarPlay** and **VW Menu** action buttons.
- **Instant Cancel:** Tapping **Cancel** (or pressing the rotary knob) on the Connecting screen immediately aborts the Bluetooth invite / Wi-Fi handoff and returns to the phone picker.
- **Accurate active-phone tracking:** Tracks the live phone from AirPlay `InitialSetup` and filters incoming RTSP sessions during switches so the old phone cannot race back in.

### UI & Branding
- **Dark, unbranded interface:** Pure black background, CarPlay icon, VW Head/Text typography, and ink-accurate text centring across all screens.
- **Clean identity:** Default Bluetooth/Wi-Fi identity uses `Wireless CarPlay`.

### Compatibility & V821B Hardening
- **VW Delphi MIB2 `/info` fix:** Accepts integer and floating-point values for `firmwareRevision` and `hardwareRevision` (fixes a launch crash on VW Delphi MIB2 units).
- **Head-unit backpressure tolerance:** Caps in-flight video frames to 8 with RAII acknowledgements, dropping excess frames and requesting a fresh IDR keyframe instead of tearing down the video stream on head-unit stalls.
- **Memory & single-core RISC-V tuning:** Reuses the H.264 `IntraEncoder` across UI frames, avoids per-tick filesystem/ioctl polling in the wireless reconciler, uses non-blocking HCI management reads with timeouts, async D-Bus lookups in the PIN agent, recoverable AES-CTR error handling, and O(1) TX frame queue tracking.

---

## Tested Hardware

| Component | Details |
| :--- | :--- |
| **Car / Head Unit** | 2018 Volkswagen Polo — Delphi MIB2 (`800×480 @ 30 fps`) |
| **Dongle** | MMB Wireless CarPlay USB-A adapter (`ly5003`) |
| **SoC / Radio** | Allwinner V821B (single-core `rv32gc`, 64 MB RAM, 16 MB SPI-NOR) + RTL8733BS |

---

## Installation & Flashing

Pre-built binaries and a full 16 MB flash image are published under [**Releases**](https://github.com/milolethbridge/catplay/releases).

- **`v821b-rtl8733bs-vw-polo.c2aflash`** — Full 16 MB SPI-NOR image built on upstream CatPlay `v0.40.0` (`v821b-rtl8733bs`), including the custom `catplay_c2a` binary and the `usbcore.quirks=0e46:5349:ad` kernel bootarg patch needed on the MMB `ly5003`.
- **`catplay_c2a-riscv32-musl-pie`** — Standalone dynamically linked PIE binary (`/usr/bin/catplay_c2a`) if you prefer to repack your own rootfs.

Follow upstream's [**V821 flashing guide**](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/V821.md) to boot the dongle into FEL recovery and flash the `.c2aflash` image via `carlinkit_otalib flash`.

### Configuration (`/persist/config.txt`)

```ini
wifi_name=Wireless CarPlay
bluetooth_name=Wireless CarPlay
log_persist=0
# Optional: override the startup picker RSSI cutoff in dBm (default: -68)
# picker_min_rssi=-68
```

> **Tip:** Keep `log_persist=0` for daily use. The `/persist` JFFS2 partition on V821B dongles is only 896 KB and is shared with Bluetooth/HomeKit state; persistent logging can fill it quickly.

---

## Building & Testing

### Host unit tests & UI screenshot export

```bash
cargo test -p catplay_carplay_rx_gadget -p catplay_c2a -p catplay_fb -p catplay_bt -p catplay_iap2_bt
```

To regenerate the 800×480 UI preview PNGs:

```bash
CATPLAY_PREVIEW_DIR=./docs/screenshots cargo test -p catplay_c2a export_polo_preview_screens
```

### Cross-compiling for V821B (`riscv32gc-unknown-linux-musl`)

The V821B rootfs expects a dynamically linked **PIE** musl binary:

```bash
RUST_LIBC_UNSTABLE_MUSL_V1_2_3=1 \
RUSTFLAGS="-C target-feature=-crt-static -C relocation-model=pic -C strip=symbols -C link-arg=-pie -C link-arg=-Wl,--gc-sections -C link-arg=-Wl,--dynamic-linker=/lib/ld-musl-riscv32.so.1" \
cargo +nightly build --release -p catplay_c2a \
  --target riscv32gc-unknown-linux-musl \
  -Z build-std=std,panic_abort
```

---

## Credits & Notes

- Built on [**catplay-labs/catplay**](https://github.com/catplay-labs/catplay) — huge thanks to the upstream author for building an open-source CarPlay stack in Rust.
- **Asset note:** The bundled VW font files and CarPlay icon under `c2a/catplay_c2a/assets/` are third-party brand assets included for personal use in a Volkswagen head unit.
- **Known upstream limitations:** Incomplete GPS / Now Playing sync; never set the dongle's Wi-Fi network to Auto-Join on iOS.
