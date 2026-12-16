   # esp32-mqtt-relay

ESP32 firmware (Rust, `esp-idf-svc` std stack) for a 2-channel ESP32 relay board ("ESP32 Relay
X2"), controlled over MQTT. See [HARDWARE.md](HARDWARE.md) for the board, its GPIO map, the
flashing procedure, and the stock firmware backup. The
[ESPHome device page](https://devices.esphome.io/devices/esp32-relay-x2/) is a good reference for
the board itself.

Each relay has its own topic and accepts `on`, `off` or `toggle`. Any MQTT client works
(`mosquitto_pub`, Home Assistant, an AI agent shelling out, ...). For a phone UI, there is an
Android app written in Rust: [bunyawats/esp32-relay-android](https://github.com/bunyawats/esp32-relay-android).

All relays are driven **off** at boot, before WiFi even starts, and stay off until a command
arrives. Losing the broker or WiFi never changes relay state: the device retries WiFi every 5s
and reconnects/resubscribes to MQTT on its own. Commands sent while it's offline are lost. If the
firmware hits an error it can't recover from, it logs it and restarts the board after 5 s, so the
relays switch off and the device starts fresh.

## Prerequisites

```bash
cargo install espup
espup install
espup install --toolchain-version 1.98.1.0 --name esp-1.98 --targets esp32
. $HOME/export-esp.sh   # every new shell

cargo install espflash ldproxy
```

`rust-toolchain.toml` pins the `esp-1.98` toolchain (the 1.99.0.0 esp release can't build `std`
for ESP-IDF), and `.cargo/config.toml` pins the `xtensa-esp32-espidf` target, so `cargo build` targets the ESP32 out of the box. For a
non-ESP32 chip (C3/S3/...), change `target` and `MCU` there.

## Setup

1. Copy the config template and fill it in:

   ```bash
   cp cfg.toml.example cfg.toml
   ```

   ```toml
   [esp32-mqtt-relay]
   wifi_ssid = "YourWiFiName"
   wifi_pass = "YourWiFiPassword"
   mqtt_url = "mqtt://your-broker-host.local:1883"
   mqtt_client_id = "esp32-relay"
   topic_relay_prefix = "esp32/relay"
   topic_status = "esp32/relay_status"
   ```

   `cfg.toml` is gitignored and is compiled into the firmware, so any change needs a rebuild
   and reflash. `topic_status` must not sit under `topic_relay_prefix/`, or the device would
   receive its own status messages.

   **Use the broker host's `.local` mDNS hostname in `mqtt_url`, not its IP.** A router restart
   can give the broker host a new DHCP address, which silently breaks a hardcoded IP until you
   rebuild and reflash. ESP-IDF's lwIP resolves `.local` names with a one-shot mDNS query on
   every connect and reconnect (`CONFIG_LWIP_DNS_SUPPORT_MDNS_QUERIES`, on by default), so a
   hostname keeps working with no firmware change. On a Mac broker host, the name is
   `$(scutil --get LocalHostName).local`. This needs mDNS multicast to reach the ESP32 over
   your WiFi. If it doesn't on some network, give the broker host a static DHCP reservation
   instead.

2. **Relay pins.** `src/main.rs` drives relays 1–2 on GPIO16 and GPIO17, active-high. For a
   different board, change `RELAY_COUNT`, the pin list and `RELAY_ACTIVE_HIGH`; `pin_probe`
   (see HARDWARE.md) finds the pins.

## Build & flash

```bash
cargo build --release
# board has no USB/auto-reset: wire a USB-TTL adapter, hold IO0 + tap EN first
espflash flash -p <port> --before no-reset --after no-reset \
  target/xtensa-esp32-espidf/release/esp32-mqtt-relay
# then power-cycle the board (no buttons), and:
espflash monitor -p <port> --before no-reset
```

Some USB-TTL adapters can't flash with espflash at all. HARDWARE.md has the esptool workaround.

## Usage

```bash
mosquitto_pub -h your-broker-host.local -t esp32/relay/1 -m on
mosquitto_pub -h your-broker-host.local -t esp32/relay/2 -m off
mosquitto_pub -h your-broker-host.local -t esp32/relay/1 -m toggle
```

Watch status. It's published after every command or rejection, on each (re)subscribe to the
broker, and every 30s as a heartbeat. Status is retained (except rejections), so a new subscriber
sees the current state immediately:

```bash
mosquitto_sub -h your-broker-host.local -t esp32/relay_status
```

```json
{"relays":["on","off"],"relay":1,"reason":"switch_on"}
{"relays":["on","off"],"relay":null,"reason":"heartbeat"}
{"relays":["on","off"],"relay":2,"reason":"rejected_invalid_command"}
```

`relays[i]` is the state of relay `i+1`. `relay` is the relay the event was about (`null` for
`heartbeat`, `connected`, and `rejected_invalid_relay`). Reasons are `switch_on`, `switch_off`,
`switch_toggle`, `connected`, `heartbeat`, `rejected_invalid_relay` (a topic like
`esp32/relay/3`), and `rejected_invalid_command` (a payload other than `on|off|toggle`).

Availability is on its own retained topic, `esp32/relay_online` (`topic_availability`): the
device publishes `online` each time it connects, and `offline` is its MQTT Last Will, which the
broker publishes when the device drops off. With a 15 s keepalive that takes about 22 s.

```bash
mosquitto_sub -h your-broker-host.local -t esp32/relay_online -v
```

## Changing WiFi and MQTT settings over Bluetooth

The WiFi and MQTT values in `cfg.toml` are only the factory defaults. You can change them on a
running board over Bluetooth Low Energy, without rebuilding or reflashing
([docs/ble-config.md](docs/ble-config.md) has the full design and the GATT interface):

1. Set `ble_passkey` in `cfg.toml` to six digits of your own before building. If it's empty,
   Bluetooth configuration is disabled.
2. Hold the board's **IO0** button for 3 s. The board advertises as `relay-setup-XXXX` (the last
   four hex digits of its MAC; `ble_name_prefix` in `cfg.toml` changes the `relay-setup-`
   part). It also opens this window by itself after 3 minutes without WiFi
   or MQTT, for when the button is out of reach (`ble_auto_open_secs` in `cfg.toml` sets the
   delay; 0 turns this off).
3. Connect and pair with the passkey, then write the fields to change. From a Mac:

   ```bash
   uv run tools/ble_config.py info
   uv run tools/ble_config.py set '{"mqtt_host":"mqtt-broker.local"}'
   uv run tools/ble_config.py set '{"wifi_ssid":"NewNetwork","wifi_pass":"new-password"}'
   ```

The board validates the whole change, saves it, and restarts with it. Invalid values are
rejected and nothing is saved. The fields are `wifi_ssid`, `wifi_pass`, `mqtt_host`,
`mqtt_port` and `mqtt_client_id`. Saved values survive power cycles and normal restarts;
flashing a merged image erases them, back to the `cfg.toml` defaults. The window closes 5 minutes
after the last client disconnects, once the board is connected again. Relays and MQTT keep
working while it's open.

Flashing a merged image also erases the board's Bluetooth pairings. If a phone or Mac that was
paired before can't connect afterwards, forget the board in its Bluetooth settings and pair again.

### Testing on the board

On the broker host itself, `-h localhost` works. Watch status in one terminal:

```bash
mosquitto_sub -h your-broker-host.local -t esp32/relay_status -v
```

Then, in another terminal, switch each relay and listen for the click:

```bash
mosquitto_pub -h your-broker-host.local -t esp32/relay/1 -m on       # relay 1 (outermost) on
mosquitto_pub -h your-broker-host.local -t esp32/relay/1 -m off
mosquitto_pub -h your-broker-host.local -t esp32/relay/2 -m on       # relay 2 on
mosquitto_pub -h your-broker-host.local -t esp32/relay/2 -m off
mosquitto_pub -h your-broker-host.local -t esp32/relay/1 -m toggle
```

Check that bad input is rejected:

```bash
mosquitto_pub -h your-broker-host.local -t esp32/relay/3 -m on       # rejected_invalid_relay
mosquitto_pub -h your-broker-host.local -t esp32/relay/1 -m blah     # rejected_invalid_command
```

Or cycle both relays, 5 s on each (works in bash and zsh):

```bash
for relay in 1 2; do
  echo ">> $(date +%H:%M:%S) relay $relay on"
  mosquitto_pub -h your-broker-host.local -t esp32/relay/$relay -m on;  sleep 5
  echo ">> $(date +%H:%M:%S) relay $relay off"
  mosquitto_pub -h your-broker-host.local -t esp32/relay/$relay -m off; sleep 4
done
```

## How it works

The firmware runs as five async tasks on ESP-IDF's main task, under one
`esp_idf_svc::hal::task::block_on` (`embassy_futures::select4` nested in a `select`). There are
no application threads and no locks: the tasks take turns on one stack and talk through
`embassy-sync` channels and a signal. The only other thread is NimBLE's host task, whose
callbacks pass events to `config_window` through one cross-thread channel.

```text
              MQTT broker
               │      ▲
   messages    │      │  subscribe / publish
               ▼      │
   pump_connection   publish_loop ◄─── statuses ───┐
       │      │           ▲                        │
       │      └─ disconnected (signal) ┘           │
       │                                           │
       └──── commands ────► drive_relays ──────────┘
                                │
                          GPIO16 / GPIO17

   wifi_watchdog: keeps the WiFi station connected (separate, touches nothing else)
   config_window: IO0 button, LED, and the Bluetooth configuration service
```

| Task | Job |
|---|---|
| `pump_connection` | Reads every MQTT event as it arrives. It turns relay messages into commands, or into `rejected_*` statuses for bad input, and signals `publish_loop` on a disconnect. It never waits on the client or a full queue: the MQTT client stalls if its events aren't read ([esp-rs/esp-idf-svc#441](https://github.com/esp-rs/esp-idf-svc/issues/441)). |
| `drive_relays` | The only owner of the relay pins. It applies each command and queues a status with the new relay state. |
| `publish_loop` | The only caller of `subscribe()` and `publish()`. Until it's subscribed (at boot, or after a disconnect) it retries `subscribe("<prefix>/+")` every 500 ms. Each time that succeeds, it publishes `online` and a `connected` status. It also publishes every queued status and the 30 s heartbeat. |
| `wifi_watchdog` | Sleeps until a WiFi event or 5 s at most, and reconnects the station when it's down. esp-idf-svc doesn't reconnect it by itself. |
| `config_window` | Polls IO0 every 100 ms, drives the LED, opens and closes the Bluetooth configuration window, and saves settings written over BLE, then restarts. |

If any task returns an error, `main` restarts the board (see above). The main task's stack is
16 KiB (`sdkconfig.defaults`; ESP-IDF's 3.5 KiB default is too small), and the firmware logs the
unused part after each subscribe as `Main task stack headroom`. On the board, about 11.7 KB
stayed unused through broker restarts and a WiFi drop before `config_window` was added, and
about 10.5 KB after.

Measured recovery on the board (2026-12-08): after a broker restart the device was subscribed again
within about 15 s, and after a WiFi outage it was back about 15 s after the WiFi returned. Neither
needed a reboot, and relay state was kept both times.

## Notes / next steps

- The `cfg.toml` defaults, including the WiFi password and the BLE passkey, are embedded in the
  firmware binary. Settings changed over Bluetooth are stored in NVS (unencrypted).
- Relay state is not persisted: after a power cycle all relays are off.
