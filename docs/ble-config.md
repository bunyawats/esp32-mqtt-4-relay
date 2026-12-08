# BLE configuration: design

Status: design, 2026-12-08. Spike done (`src/bin/ble_spike.rs`, branch `ble-config-spike`).
Phase 1 is the firmware in this repo. Phase 2 is the setup screen in
[esp32-relay-android](https://github.com/bunyawats/esp32-relay-android), which only needs the
[GATT interface](#gatt-interface) below.

## Goal

Change the board's WiFi and MQTT settings from a phone over Bluetooth Low Energy, without
rebuilding or reflashing. Today every setting is compiled in from `cfg.toml`, so a new WiFi
password or a renamed broker host (the Mac has drifted to `mqtt-broker-2.local` more than once)
means a rebuild and a 4-minute flash through the USB-TTL adapter.

Decided on 2026-12-08:

- Configurable: WiFi SSID and password, MQTT broker host and port, MQTT client ID.
- The configuration window opens on a **button hold** and also **automatically** when the board
  can't reach WiFi or the broker.
- BLE pairing uses a **passkey** set in `cfg.toml`.

Out of scope for now: the topic prefix and status/availability topics (the Android app's MQTT side
depends on them), and over-the-air firmware updates.

## Spike findings

Measured on the board (ESP32-D0WD-V3) with `ble_spike`:

| Question | Result |
|---|---|
| BLE crate | `esp32-nimble` 0.14.0 (NimBLE host). Requires esp-idf-svc `^0.54`; no `embassy-time` driver needed |
| ESP-IDF version | **v5.5.6** needed (see below) |
| WiFi and BLE together | WiFi stayed connected for 8 min with a phone connected and bonded |
| Passkey pairing from Android | Works (nRF Connect asked for the code); the phone stays bonded |
| Authenticated write | Reached the firmware |
| Free heap | 213 KB at boot, 162 KB after WiFi, **122 KB after BLE start** (BLE costs ~40 KB), steady, minimum 119.7 KB |
| Flash | ~+100 KB with BLE in use; the main firmware doesn't grow until it uses BLE |

Why ESP-IDF v5.5.6, not v5.2.2:

1. esp-idf-svc 0.54 compiles its own NimBLE wrapper whenever NimBLE is enabled, and that wrapper
   writes `ble_hs_cfg.sm_sc_only` and `sm_sec_lvl`. ESP-IDF 5.2.x has neither, 5.3.x only the
   first, 5.4+ both. Below 5.4 the build fails inside esp-idf-svc.
2. ESP-IDF 5.4.5 added `wifi_init_config_t::wifi_task_stack_size`, but esp-idf-svc 0.54.2 only
   sets it for 5.5.6+ (and 6.1.1+). On 5.4.5 it stays 0, and WiFi fails at boot with
   `create wifi task: failed to create task` / `ESP_ERR_NO_MEM`.

Both are esp-idf-svc bugs worth reporting upstream. Switching ESP-IDF versions in one `target/`
breaks the CMake cache (`does not match the source ... used to generate cache`); run
`cargo clean` once after the switch.

## Settings

```rust
struct Settings {
    wifi_ssid: String,       // 1-32 bytes
    wifi_pass: String,       // empty (open network) or 8-63 bytes
    mqtt_host: String,       // 1-253 chars: a hostname (e.g. mqtt-broker.local) or an IPv4 address
    mqtt_port: u16,          // 1-65535, default 1883
    mqtt_client_id: String,  // 1-64 chars
}
```

- `cfg.toml` stays and becomes the **factory defaults**. Its keys don't change: `mqtt_url`
  (`mqtt://host[:port]`) is parsed into host and port at boot, so existing `cfg.toml` files keep
  working. The defaults must be valid on their own, or the firmware refuses to start. Step 3 adds
  `ble_passkey` (6 digits); if it's empty, BLE configuration is disabled, so a build never ships
  with a guessable default.
- Saved settings live in NVS, namespace `relaycfg`, key `settings_v1` (the format version is in
  the key name), as one JSON object holding **only the overridden fields** (the same
  `SettingsPatch` the BLE `settings` write uses). A field nobody changed keeps following the
  `cfg.toml` default of whatever firmware is flashed. One key means one atomic write. At boot:
  defaults from `cfg.toml`, then the saved fields on top. A saved value that fails to read, parse
  or validate is logged and ignored, so a bad save can't stop the board booting.
- Flashing a merged image erases NVS, so a full reflash also resets the saved settings.
- The firmware builds `mqtt://<host>:<port>` at runtime. `CONFIG.*` reads in `main.rs` become
  reads of a `Settings` that lives for the whole program.
- Saving restarts the board (reusing the restart path), so every task starts with the new
  settings and there is no live-reconfiguration code.

## Configuration window

BLE is off except while the window is open. That keeps the radio free for WiFi and limits who can
try to pair.

Opens when:

- **IO0 is held for 3 s** while the firmware runs. (IO0 only selects download mode during reset;
  afterwards it's an ordinary input, low when pressed.)
- **Automatically**, when WiFi isn't up or MQTT isn't subscribed for 3 minutes in a row. This
  covers a changed WiFi password or broker host when the button is out of reach.

Closes when:

- settings were saved (the board restarts), or
- no phone has been connected for 5 minutes and the board is healthy. While the board is still
  unhealthy, an auto-opened window stays open.

While it's open, the LED on GPIO23 (unused so far) blinks at 1 Hz, and stays on while a phone is
connected. The relays and MQTT keep working throughout.

Advertising name: `relay-setup-XXXX`, where `XXXX` is the last two bytes of the WiFi MAC (this
board: `relay-setup-7740`), so two boards can be told apart.

## GATT interface

This is the contract for phase 2. One primary service; every UUID shares the base
`5e2a00XX-7c1b-4d0e-9a51-3f7b2c8d1e00`.

| Characteristic | UUID | Properties | Content |
|---|---|---|---|
| service | `5e2a0000-…` | | advertised, so the app can scan by it |
| `info` | `5e2a0001-…` | read, encrypted + authenticated | JSON, below |
| `settings` | `5e2a0002-…` | write, encrypted + authenticated | JSON, below; up to 512 bytes (long write) |
| `result` | `5e2a0003-…` | read + notify, encrypted | JSON, below |

All JSON is UTF-8. Pairing is LE Secure Connections with MITM protection: the board is
`DisplayOnly` with a fixed passkey, so the phone asks the user to type it. Bonds are stored on
the board (`CONFIG_BT_NIMBLE_NVS_PERSIST`), so a bonded phone isn't asked again.

`info` (read):

```json
{
  "proto": 1,
  "fw": "958be3a",
  "mac": "70:4b:ca:5b:77:40",
  "settings": {
    "wifi_ssid": "Singchai",
    "wifi_pass_set": true,
    "mqtt_host": "mqtt-broker.local",
    "mqtt_port": 1883,
    "mqtt_client_id": "esp32-relay"
  },
  "source": "saved",
  "state": { "wifi": "up", "ip": "192.168.1.38", "mqtt": "subscribed" },
  "window": "button"
}
```

- The password is never readable; `wifi_pass_set` says whether one is stored.
- `source` is `saved` (NVS) or `defaults` (`cfg.toml` only).
- `state.mqtt` is `subscribed` or `disconnected`. `window` is `button` or `auto`.
- `proto` changes only on an incompatible change; the app should refuse a newer one it doesn't
  know.

`settings` (write): an object with only the fields to change.

```json
{ "mqtt_host": "mqtt-broker.local", "mqtt_port": 1883 }
```

```json
{ "wifi_ssid": "NewNetwork", "wifi_pass": "new-password" }
```

Unknown fields are rejected, not ignored, so a typo can't silently do nothing. A field that's
present is validated as a whole; nothing is saved unless every field is valid.

`result` (notify, also readable):

```json
{ "status": "saved", "restart_ms": 1000 }
```

```json
{ "status": "rejected", "field": "mqtt_port", "reason": "must be 1-65535" }
```

`status` is `saved` (the board restarts after `restart_ms`, so the phone loses the connection),
`rejected` (bad input, nothing saved) or `error` (the NVS write failed; `reason` has the
ESP-IDF error). The app subscribes to `result` before writing `settings`.

## Firmware structure

- **Boot**: load `Settings` (defaults, then NVS) before WiFi; everything that read `CONFIG` takes
  `&Settings`.
- **New task `config_window`** joins the existing four (nest `select4` inside a `select`). It
  watches the IO0 button (async GPIO wait plus a 3 s hold timer) and the health flags, opens and
  closes BLE, blinks the LED, and handles saves: validate, write NVS, notify `result`, wait
  `restart_ms`, `esp_restart()`.
- **Health flags**: `wifi_watchdog` and `publish_loop` set `Cell<bool>`s in `Shared` (WiFi up,
  subscribed) that `config_window` reads. `info` is refreshed from them on each connect.
- **BLE callbacks run on the NimBLE host thread**, not the main task, so they only copy the
  written bytes into a `Channel<CriticalSectionRawMutex, _, 2>` (`try_send`, never block). This
  is the one cross-thread channel; the existing ones stay `NoopRawMutex`.
- **Opening and closing**: `BLEDevice::take()` once; to close, `BLEDevice::deinit()`; to reopen,
  `BLEDevice::init()` and restart advertising, as in esp32-nimble's `ble_start_stop` example.
  Whether deinit returns the ~40 KB of heap needs measuring.
- **NVS**: `EspDefaultNvsPartition` is `Clone`; the same partition feeds WiFi, NimBLE bonds and
  `EspNvs<_>` for `relaycfg`.

## Testing on the board

On top of the checklist in `CLAUDE.md`:

1. Before any BLE work: the current firmware on ESP-IDF v5.5.6 passes the full checklist (relays,
   rejects, broker restart, WiFi drop, stack headroom).
2. With the window never opened: boot, WiFi and MQTT behave exactly as before, and the free heap
   matches the pre-BLE firmware.
3. Hold IO0 for 3 s: the LED blinks, `relay-setup-7740` appears; pair, read `info`.
4. Write a new `mqtt_host`: `result` says `saved`, the board restarts and connects to the new
   host. Then set it back.
5. Bad input (port `0`, unknown field, invalid JSON): `rejected`, nothing changes after a
   restart.
6. Broker stopped for 3 minutes: the window opens by itself; fix the host over BLE.
7. Window timeout: closes after 5 minutes idle; free heap returns to its pre-BLE level.
8. Stack headroom of the main task and the NimBLE host task (`uxTaskGetStackHighWaterMark`).

Until the Android screen exists, use nRF Connect to drive the GATT interface.

## Plan

1. **ESP-IDF v5.5.6 on its own** (PR 1): the version bump, with no BLE code, and the full on-board
   checklist. Update `CLAUDE.md` and the `esp32-rust-idf` skill (version pin, the two esp-idf-svc
   bugs).
2. **Settings and NVS** (PR 2): `src/settings.rs` (pure Rust: `Settings`, `SettingsPatch`,
   validation, `mqtt_url` parsing, unit tests in `host-tests/`) and `src/settings_store.rs` (NVS
   load and save). No BLE yet. Verify that defaults-only boots behave as before, and that a saved
   override is used.
3. **Configuration window and GATT service** (PR 3): `config_window`, the IO0 button, the LED, the
   service above, auto-open. Remove `src/bin/ble_spike.rs`. Update the README (how to reconfigure)
   and this doc's status.
4. **Phase 2, Android**: scan by service UUID, connect, pair (the user types the passkey), read
   `info`, edit, subscribe to `result`, write `settings`. Android 12+ needs the
   `BLUETOOTH_SCAN` and `BLUETOOTH_CONNECT` runtime permissions. Request an MTU of 247; writes
   longer than MTU-3 use a long (prepared) write.

## Open questions

- **Factory reset**: how to clear saved settings and bonds without a computer (e.g. hold IO0 for
  10 s, or a `{"reset": true}` write)?
- **Forgetting phones**: NimBLE keeps a few bonds; when it's full, should the oldest be dropped,
  or should a reset be required?
- **Should the Android app update its own broker address** after changing the board's?
