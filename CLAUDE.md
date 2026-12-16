# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

ESP32 firmware for a 2-channel relay board, controlled over MQTT (`<prefix>/1..2` ← `on|off|toggle`,
JSON status on a separate topic). It was derived from the earlier `esp32-mqtt-blink` project;
the MQTT design carries over (since rewritten as async tasks), and the blink/LED logic was removed. The README has the
user-facing MQTT contract.

Target hardware is the "ESP32 Relay X2" board, AC 220 V variant (ESP32-WROOM-32E, relays on
GPIO16/17 active-high, LED on GPIO23; reference: https://devices.esphome.io/devices/esp32-relay-x2/).
The repo name is left over from an earlier 4-relay target. `HARDWARE.md` covers the GPIO map,
flashing (no USB and no auto-reset: flashing needs a USB-TTL adapter and the IO0/EN buttons), and
the stock firmware backup. `src/bin/pin_probe.rs` is a standalone test firmware for finding relay
pins (`cargo build --release --bin pin_probe`). It shares nothing with `main.rs`.

The WCH USB-TTL adapter in use can't flash with espflash (it corrupts long host-to-board bursts).
Flash with esptool and gapped writes instead, as described in `HARDWARE.md`.

For toolchain, flashing and MQTT troubleshooting, use the global `esp32-rust-idf` skill (firmware
side) and `local-mqtt-broker` skill (broker/network side).

## Build & flash

Stack: Rust `std` on ESP-IDF (`esp-idf-svc` 0.54, ESP-IDF v5.5.6). `rust-toolchain.toml` pins the
`esp-1.98` toolchain (1.98.1.0), because the 1.99.0.0 esp release fails to build `std` for espidf
(`AT_FDCWD` not found in `libc`). Install it with
`espup install --toolchain-version 1.98.1.0 --name esp-1.98 --targets esp32`. `.cargo/config.toml`
pins target `xtensa-esp32-espidf`, the `ldproxy` linker, `build-std` and `ESP_IDF_VERSION`. For a different chip, change `target` and `MCU` there together.

Keep ESP-IDF at v5.5.6 or later with esp-idf-svc 0.54. Below 5.4, enabling NimBLE (used for BLE
configuration, `docs/ble-config.md`) fails inside esp-idf-svc's own BLE wrapper. On 5.4.5, esp-idf-svc leaves the
new WiFi task stack size at 0, so WiFi fails at boot with `ESP_ERR_NO_MEM`. After changing
`ESP_IDF_VERSION`, run `cargo clean` once: the old CMake cache in `target/` breaks the build.

```bash
. $HOME/export-esp.sh          # espup env; required in every new shell
cargo build --release
cargo clippy --release
```

To flash, put the board in download mode (hold IO0, tap EN), write a merged image with the
gapped esptool from `HARDWARE.md`, then power-cycle the board (no buttons) to run it.

esp-idf-sys builds an ESP-IDF Python env under `.embuild/espressif/python_env/` for whichever
`python3` is current. After a Homebrew Python upgrade, the first build creates a new env and can
fail once in `ensurepip`; rerunning the build fixes it. Older envs lose their interpreter, so
use the newest env for esptool.

Host unit tests live in `host-tests/`, a small crate that pulls plain-Rust firmware modules (no
ESP-IDF imports, currently `src/settings.rs` and `src/protocol.rs`) in with `#[path]` and runs their `#[cfg(test)]`
tests on the Mac. `cargo test` in the repo root can't work (Xtensa target). Run them with
`cd host-tests && cargo +stable test --target "$(rustc +stable -vV | sed -n 's/^host: //p')"`;
the `--target` overrides the repo's Xtensa target. For everything else, flash the board and drive it with `mosquitto_pub`/`mosquitto_sub` (the README has the
commands). After changing the tasks in `main.rs`, run the full check on the board:

1. Switch each relay with `on`/`off`/`toggle` and ask the user whether it clicked (status only
   shows what the firmware thinks).
2. Send `esp32/relay/3` and a bad payload, and expect `rejected_invalid_relay` and
   `rejected_invalid_command`.
3. Restart the broker (`brew services restart mosquitto`). The board should log
   `Subscribed to esp32/relay/+` and publish `online` and `connected` within about 15s, with no
   reboot.
4. Drop the board's WiFi. The broker Mac is on WiFi too, so ask the user to turn off only the
   2.4 GHz band (the ESP32 can't use 5 GHz) or block the board's MAC, not all WiFi. The broker
   publishes `offline` after about 22s, and the board should be back about 15s after the WiFi.
5. Read `Main task stack headroom` on serial after a resubscribe.

After changing BLE configuration, also hold IO0 for 3s and drive the service from the Mac with
`uv run tools/ble_config.py info` and `set '<json>'` (macOS asks for the passkey on first
connect): check a rejected value and a saved one that restarts the board. nRF Connect on Android
stopped delivering writes after the first one in testing, so prefer the script.

If the board can't resolve the broker (`getaddrinfo() returns 202`), check
`scutil --get LocalHostName` on the broker Mac first. macOS sometimes renames it to
`mqtt-broker-2`, which breaks `mqtt-broker.local`.

## Configuration

`cfg.toml` (gitignored; copy it from `cfg.toml.example`) is read **at compile time** by `toml-cfg`.
Its WiFi and MQTT values are the **factory defaults**: `src/settings_store.rs` loads overrides
saved in NVS (namespace `relaycfg`, key `settings_v1`, JSON holding only the changed fields) on
top of them at boot, and `main.rs` runs with the resulting `Settings`, not `CONFIG`. The
defaults must pass `Settings::validate` or `main` refuses to start; an invalid saved value is
logged and ignored. A merged-image flash erases NVS. Topics still come straight from `CONFIG`.
`ble_passkey` (6 digits) enables the BLE configuration window; empty disables it. Never commit a
real passkey: it lives only in the gitignored `cfg.toml`. `ble_auto_open_secs` (default 180,
0 = off) is how long WiFi or MQTT must be down before the window opens by itself.
`ble_name_prefix` (default `relay-setup-`) plus the MAC's last four hex digits is the BLE name.
The section name `[esp32-mqtt-relay]` must match the crate name. `topic_status` must not be under
`topic_relay_prefix/`, because the device subscribes to `<prefix>/+`.

## Architecture (`src/main.rs`)

`main` sets every relay off before WiFi starts, then runs everything under one
`esp_idf_svc::hal::task::block_on` on the main task, as five cooperative tasks (`select4` nested
in `embassy_futures::select`). There are no application threads, `Arc`s, `Mutex`es or atomics:
the tasks share a `Shared` struct of `Cell`s and `embassy-sync` `NoopRawMutex` channels. The one
exception is `BLE_EVENTS` in `src/ble_config.rs`, a `CriticalSectionRawMutex` channel, because
NimBLE's callbacks run on its own host thread. The main
task's stack is set to 16 KiB in `sdkconfig.defaults` (the ESP-IDF default of 3.5 KiB is too
small); the firmware logs the unused headroom after each subscribe. On 2026-12-08 about 11.7 KB
stayed unused through broker restarts and a WiFi drop, and 10.5 KB once `config_window` was
added, so don't shrink the stack without measuring again. If any task returns an error,
`main` logs it and restarts the board after 5s (esp-idf-sys ignores `main`'s return value, so
returning would leave the board powered but no longer handling MQTT).

- **`drive_relays`** is the only owner of the relay `PinDriver`s. It receives each `Command` from
  the `commands` channel, applies it, mirrors state into the `relay_bits` `Cell<u8>` bitmask
  (bit 0 = relay 1), which the other tasks read for status, and queues a status.
- **`pump_connection`** pumps `connection.next()` continuously (esp-rs/esp-idf-svc#441). It
  parses topics and payloads and forwards them with `try_send` (a full queue drops the message
  with a warning). It must **never await the client or a full queue**: a `publish()` in flight
  can be waiting for the event this task is about to consume, so that would deadlock. On
  `Disconnected` it raises the `disconnected` signal.
- **`publish_loop`** is the only caller of `subscribe()` and `publish()`. While not subscribed
  (boot, or after `disconnected`) it retries `subscribe("<prefix>/+")` every 500ms (clean session,
  so subscriptions are lost on every reconnect). Don't gate subscribe on a `Connected` event; that
  has been seen to hang. After each successful subscribe it publishes retained `online` to
  `topic_availability` (`offline` there is the Last Will, set in `MqttClientConfiguration::lwt`
  with a 15s keepalive), then a `connected` status. It also publishes every queued status and the
  30s heartbeat. Status is retained except `rejected_*`. Awaiting `publish()`/`subscribe()` here
  doesn't block the other tasks: `EspAsyncMqttClient` runs the blocking ESP-IDF calls on its own
  worker thread, so `pump_connection` keeps draining events meanwhile.
- **`wifi_watchdog`** owns the `AsyncWifi` after boot. esp-idf-svc doesn't reconnect the station
  by itself, so it sleeps until a WiFi event (or 5s at most), checks `is_up()` and reconnects if
  needed, waiting 5s between failed attempts. It never touches the relays. A failed connect at
  boot is logged and left to the watchdog instead of aborting `main`. It also mirrors WiFi state
  and the IP into `Shared` for `config_window`.
- **`config_window`** is the BLE configuration window (`docs/ble-config.md`). Every 100ms it polls
  IO0 (held 3s opens the window), checks health (unhealthy for `ble_auto_open_secs`, 3 min by
  default, also opens it), drives the LED on GPIO23 and closes the window after 5 min idle once healthy. It handles `BleEvent`s from
  `BLE_EVENTS`; a valid `settings` write is saved with `SettingsStore::save`, reported on
  `result`, and the board restarts. NimBLE starts on the first open and is never deinitialized;
  closing only stops advertising and disconnects. NimBLE callbacks must only `try_send` into
  `BLE_EVENTS`; never lock the characteristic being written from inside its `on_write`. The JSON is
  in `src/protocol.rs` (host-tested).

`Cargo.toml` depends on `embassy-sync` 0.9 directly, while esp-idf-hal 0.48 still uses 0.8, so the
build has both. Their types are distinct, so don't pass this crate's channels or signals to
esp-idf-hal APIs.
