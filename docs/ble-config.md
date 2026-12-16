# BLE configuration: design

Status: phase 1 implemented and tested on the board, 2026-12-08 (`src/ble_config.rs`,
`src/protocol.rs`, `config_window` in `src/main.rs`); see [Test results](#test-results). The
spike is on branch `ble-config-spike` (`src/bin/ble_spike.rs`).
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
  working. The defaults must be valid on their own, or the firmware refuses to start.
  `ble_passkey` (6 digits) sets the pairing passkey; if it's empty, BLE configuration is
  disabled, so a build never ships with a guessable default.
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
- **Automatically**, when WiFi isn't up or MQTT isn't subscribed for 3 minutes in a row
  (`ble_auto_open_secs` in `cfg.toml`, default 180; 0 turns auto-open off). This
  covers a changed WiFi password or broker host when the button is out of reach.

Closes when:

- settings were saved (the board restarts), or
- no phone has been connected for 5 minutes and the board is healthy. While the board is still
  unhealthy, an auto-opened window stays open.

While it's open, the LED on GPIO23 blinks at 1 Hz, and stays on while a phone is connected. While
it's closed, the LED lights only while IO0 is held, as feedback that the press registered. (GPIO23
comes from the ESPHome device page and isn't confirmed on this board yet.) The relays and MQTT
keep working throughout.

Advertising name: `relay-setup-XXXX`, where `XXXX` is the last two bytes of the WiFi MAC (this
board: `relay-setup-7740`), so two boards can be told apart. `ble_name_prefix` in `cfg.toml`
replaces `relay-setup-` (1-25 printable ASCII characters; NimBLE fits at most 29 bytes of name in
the scan response). Apps should find the board by the service UUID, not by the name. The same name is set as the GAP
device name, which a connected client reads (NimBLE's default is `nimble`).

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
- **New task `config_window`** joins the existing four (`select4` nested inside a `select`). It
  wakes every 100 ms to poll IO0 (30 low readings in a row open the window) and the health
  flags, drives the LED, opens and closes BLE, and handles saves: parse, validate and write NVS
  (`SettingsStore::save`), notify `result`, wait `restart_ms`, `esp_restart()`. Polling was
  simpler than an async GPIO wait plus a hold timer, and 100 ms costs nothing measurable.
- **Health flags**: `wifi_watchdog` (WiFi up, IP) and `publish_loop` (subscribed) set `Cell`s in
  `Shared` that `config_window` reads. `info` is refreshed from them on open and on each connect.
- **BLE callbacks run on the NimBLE host thread**, not the main task, so they only send a
  `BleEvent` (`Connected`, `Disconnected`, `Write(bytes)`) into a static
  `Channel<CriticalSectionRawMutex, _, 4>` with `try_send`, never blocking. This is the one
  cross-thread channel; the others stay `NoopRawMutex`. The JSON lives in `src/protocol.rs`,
  which has no ESP-IDF imports, so its tests run in `host-tests/`.
- **Opening and closing**: NimBLE starts (`BLEDevice::take()`) on the first open and then stays
  running. Closing stops advertising and disconnects any client; reopening starts advertising
  again. This differs from the original plan (`BLEDevice::deinit()` on close): it's simpler and
  avoids re-registering the service, at the cost of keeping the ~40 KB once the window has been
  opened. Revisit if heap gets tight.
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

Until the Android screen exists, drive the GATT interface from a Mac with `tools/ble_config.py`
(`uv run tools/ble_config.py scan|info|set '<json>'`). macOS asks for the passkey on the first
connect.

### Test results

On 2026-12-08, with the firmware from this branch:

| Test | Result |
|---|---|
| Boot with nothing saved | `Settings (Defaults)`, MQTT subscribed in ~5.6 s |
| Hold IO0 for 3 s | Window opened, advertised as `relay-setup-7740` |
| Pair (Android nRF Connect and macOS) | Passkey asked once, bonded |
| Read `info` | Correct; no password |
| Write `{"mqtt_port":0}` | `rejected`, field `mqtt_port`; nothing saved |
| Write `{"mqtt_client_id":"esp32-relay-ble"}` (36 bytes, MTU 256, from the Mac) | `saved`; restarted and came back `Settings (Saved)` with the new ID, subscribed in ~5.6 s |
| Relays and MQTT with the window open | Unaffected |
| Main task stack headroom | 10,564 bytes (11.7 KB before this task) |

| GAP device name after connecting (Mac) | `relay-setup-7740` (was NimBLE's default `nimble`) |

Found on the board:

- **Every merged flash erases the board's bonds** (they're in NVS), but the phone or Mac keeps
  its half. Its next connect fails ("Peer removed pairing information" on macOS) until the user
  forgets the board in the OS Bluetooth settings, then it pairs again with the passkey. The
  Android app should explain this when pairing fails. On 2026-12-16, forgetting the board in
  macOS's Bluetooth settings did not clear the Mac's stale bond: it kept failing with the same
  error, while an Android phone paired again without trouble.
- **A failed connection attempt silently stopped advertising.** esp32-nimble ignores a
  `CONNECT` event with a non-zero status, and NimBLE has already stopped advertising for that
  attempt, so the window stayed open but invisible. `config_window` now checks once a second
  while no client is connected and restarts advertising (`BleConfig::keep_advertising`, which
  logs `BLE advertising had stopped; restarted it`). Seen firing on the board on 2026-12-16,
  8 s after a Mac with a stale bond failed to connect; the board was visible again afterwards.
- The button is only watched once `run` starts, after the first WiFi connect attempt (about 5 s
  after power-on); a hold before that is missed. Holding IO0 during power-on enters download
  mode instead.

On 2026-12-09 the 5-minute idle close passed: a window whose idle time ran out while the broker
was stopped stayed open, then closed 0.1 s after MQTT resubscribed.

On 2026-12-16 auto-open passed: with the broker stopped, the window opened (`auto`) 3 min after
the first MQTT disconnect; `info` from the Mac showed window `auto` and MQTT `disconnected`; the
board resubscribed 9 s after the broker came back without a reboot, and the window closed exactly
5 min after the Mac disconnected. Stack headroom after that resubscribe: 10,228 bytes.

Later on 2026-12-16, with firmware `3a7117e` built with `ble_auto_open_secs = 60`:

| Test | Result |
|---|---|
| Broker stopped | Window opened (`auto`) 61 s later; the Mac's scan found `relay-setup-7740` |
| Write `mqtt_host` = `192.168.1.33` (the broker's IP) from the Android app | `saved`; restarted with `Settings (Saved)`, subscribed 6.6 s after the restart |
| Write `mqtt_host` = `mqtt-broker.local` from the Android app | `saved`; restarted, subscribed 5.3 s after the restart |
| A wrong `mqtt_host` saved from the app (earlier build, 180 s) | Board couldn't reach the broker; window opened by itself 3 min later, as designed |

Not yet tested: a long write at the default MTU of 23, the NimBLE host task's stack, free heap,
and a non-default `ble_name_prefix`.

With nRF Connect on Android, the first (15-byte) write arrived, but nothing afterwards did, not
even an MTU request, until the phone disconnected; the board kept treating the phone as
connected. The Mac's writes went through on the same firmware, so this looks phone-side, but the
Android app should be tested against it (request an MTU first, and check long writes).

## Plan

1. **ESP-IDF v5.5.6 on its own** (PR 1): the version bump, with no BLE code, and the full on-board
   checklist. Update `CLAUDE.md` and the `esp32-rust-idf` skill (version pin, the two esp-idf-svc
   bugs).
2. **Settings and NVS** (PR 2): `src/settings.rs` (pure Rust: `Settings`, `SettingsPatch`,
   validation, `mqtt_url` parsing, unit tests in `host-tests/`) and `src/settings_store.rs` (NVS
   load and save). No BLE yet. Verify that defaults-only boots behave as before, and that a saved
   override is used.
3. **Configuration window and GATT service** (PR 3, done): `config_window`, the IO0 button, the
   LED, the service above, auto-open, `tools/ble_config.py`. Update the README (how to
   reconfigure) and this doc's status.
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
