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

Stack: Rust `std` on ESP-IDF (`esp-idf-svc` 0.52, ESP-IDF v5.2.2). `rust-toolchain.toml` pins the
`esp-1.98` toolchain (1.98.1.0), because the 1.99.0.0 esp release fails to build `std` for espidf
(`AT_FDCWD` not found in `libc`). Install it with
`espup install --toolchain-version 1.98.1.0 --name esp-1.98 --targets esp32`. `.cargo/config.toml`
pins target `xtensa-esp32-espidf`, the `ldproxy` linker and `build-std`. For a different chip, change `target` and `MCU` there together.

```bash
. $HOME/export-esp.sh          # espup env; required in every new shell
cargo build --release
cargo clippy --release
```

To flash, put the board in download mode (hold IO0, tap EN), write a merged image with the
gapped esptool from `HARDWARE.md`, then power-cycle the board (no buttons) to run it.

The repo has no tests, and host `cargo test` doesn't work with this target config. To check
behavior, flash the board and drive it with `mosquitto_pub`/`mosquitto_sub`.

## Configuration

`cfg.toml` (gitignored; copy it from `cfg.toml.example`) is read **at compile time** by `toml-cfg`.
The section name `[esp32-mqtt-relay]` must match the crate name. `topic_status` must not be under
`topic_relay_prefix/`, because the device subscribes to `<prefix>/+`.

## Architecture (`src/main.rs`)

`main` sets every relay off before WiFi starts, then runs everything under one
`esp_idf_svc::hal::task::block_on` on the main task, as four cooperative tasks joined with
`embassy_futures::select4`. There are no application threads, `Arc`s, `Mutex`es or atomics: the
tasks share a `Shared` struct of `Cell`s and `embassy-sync` `NoopRawMutex` channels. The main
task's stack is set to 16 KiB in `sdkconfig.defaults` (the ESP-IDF default of 3.5 KiB is too
small); the firmware logs the unused headroom after each subscribe. If any task returns an error,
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
  30s heartbeat. Status is retained except `rejected_*`.
- **`wifi_watchdog`** owns the `AsyncWifi` after boot. esp-idf-svc doesn't reconnect the station
  by itself, so it sleeps until a WiFi event (or 5s at most), checks `is_up()` and reconnects if
  needed, waiting 5s between failed attempts. It never touches the relays. A failed connect at
  boot is logged and left to the watchdog instead of aborting `main`.
