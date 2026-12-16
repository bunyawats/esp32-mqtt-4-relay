use core::cell::Cell;
use core::pin::pin;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use embassy_futures::select::{select, select3, select4, Either, Either3, Either4};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::gpio::{Input, Output, PinDriver, Pull};
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::hal::task::block_on;
use esp_idf_svc::mqtt::client::{
    EspAsyncMqttClient, EspAsyncMqttConnection, EventPayload, LwtConfiguration,
    MqttClientConfiguration, QoS,
};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::timer::{EspAsyncTimer, EspTaskTimerService};
use esp_idf_svc::wifi::{AsyncWifi, AuthMethod, ClientConfiguration, Configuration, EspWifi};

mod ble_config;
mod protocol;
mod settings;
mod settings_store;

use ble_config::{BleConfig, BleEvent, BLE_EVENTS};
use protocol::{Info, WindowReason};
use settings::{Invalid, Settings};
use settings_store::{SettingsStore, Source};

// --- Config loaded from cfg.toml at build time (see cfg.toml.example) ---
#[toml_cfg::toml_config]
pub struct Config {
    #[default("")]
    wifi_ssid: &'static str,
    #[default("")]
    wifi_pass: &'static str,
    #[default("mqtt://broker.example.com:1883")]
    mqtt_url: &'static str,
    #[default("esp32-relay")]
    mqtt_client_id: &'static str,
    #[default("esp32/relay")]
    topic_relay_prefix: &'static str,
    #[default("esp32/relay_status")]
    topic_status: &'static str,
    /// Retained "online"/"offline". "offline" is the Last Will, published by the broker when the
    /// device drops off without disconnecting.
    #[default("esp32/relay_online")]
    topic_availability: &'static str,
    /// Six digits a phone must type to pair for BLE configuration (docs/ble-config.md). Empty
    /// disables BLE configuration.
    #[default("")]
    ble_passkey: &'static str,
    /// Seconds WiFi or MQTT must be down before the configuration window opens by itself. 0 turns
    /// auto-open off (the IO0 button still works).
    #[default(180)]
    ble_auto_open_secs: u32,
    /// The board advertises as this prefix plus the last four hex digits of its MAC
    /// (`relay-setup-7740`). 1-25 printable ASCII characters.
    #[default("relay-setup-")]
    ble_name_prefix: &'static str,
}

// --- Firmware behavior constants ---
const RELAY_COUNT: usize = 2;
/// The ESP32 X2 relay board drives each relay transistor directly (GPIO high = relay energized).
const RELAY_ACTIVE_HIGH: bool = true;
const HEARTBEAT_SECS: u64 = 30;
/// The broker publishes the Last Will after 1.5x this without a packet, so a dead device shows as
/// offline within about 22s (the ESP-IDF default of 120s would take up to 3 minutes).
const MQTT_KEEP_ALIVE_SECS: u64 = 15;
const AVAILABILITY_ONLINE: &str = "online";
const AVAILABILITY_OFFLINE: &str = "offline";
const SUBSCRIBE_RETRY_MS: u64 = 500;
/// How often the WiFi watchdog re-checks the link when no WiFi event has woken it, and how long it
/// waits between failed reconnects.
const WIFI_CHECK_SECS: u64 = 5;
/// Queue depths between the tasks. Commands arrive one MQTT message at a time and are applied in
/// microseconds, so these only matter for bursts.
const COMMAND_QUEUE: usize = 8;
const STATUS_QUEUE: usize = 8;
/// After a fatal error, wait this long before restarting, so a fault that repeats on every boot
/// doesn't restart the board in a tight loop.
const RESTART_DELAY_SECS: u64 = 5;
/// BLE configuration window (docs/ble-config.md). `config_window` wakes every WINDOW_TICK_MS to
/// poll the IO0 button and drive the LED.
const WINDOW_TICK_MS: u64 = 100;
/// IO0 held this many ticks (3 s) opens the window.
const BUTTON_HOLD_TICKS: u32 = 30;
/// An open window with no phone connected closes after this long, once the board is healthy.
const WINDOW_IDLE_CLOSE: Duration = Duration::from_secs(300);
/// LED half-period while the window is open and no phone is connected (5 ticks = 1 Hz blink).
const LED_BLINK_TICKS: u32 = 5;
/// How often an open window with no client checks that it's still advertising (10 ticks = 1 s).
const ADVERTISING_CHECK_TICKS: u32 = 10;
/// Delay between notifying "saved" and restarting, so the phone receives the notification.
const SAVE_RESTART_MS: u64 = 1000;

#[derive(Clone, Copy, Debug)]
enum Action {
    On,
    Off,
    Toggle,
}

impl Action {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            "toggle" => Some(Self::Toggle),
            _ => None,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::On => "switch_on",
            Self::Off => "switch_off",
            Self::Toggle => "switch_toggle",
        }
    }
}

/// A validated command for one relay. `relay` is the 1-based number used in the MQTT topic.
struct Command {
    relay: u8,
    action: Action,
}

/// One status publish. `relays` is a bitmask snapshot (bit 0 = relay 1); `relay` is the relay the
/// event was about, if any (None for heartbeat/connected).
struct Status {
    relays: u8,
    relay: Option<u8>,
    reason: &'static str,
}

type Relays<'d> = [PinDriver<'d, Output>; RELAY_COUNT];

/// State shared by the tasks in `run`. They all run on the main task under one `block_on`, so
/// plain `Cell`s and `NoopRawMutex` channels are enough: no `Arc`, `Mutex` or atomics.
struct Shared {
    /// Bitmask of energized relays (bit 0 = relay 1). Written only by `drive_relays`, which owns
    /// the pins; read by the others for status snapshots.
    relay_bits: Cell<u8>,
    /// `pump_connection` -> `drive_relays`.
    commands: Channel<NoopRawMutex, Command, COMMAND_QUEUE>,
    /// Every producer -> `publish_loop`, the only caller of `publish()`.
    statuses: Channel<NoopRawMutex, Status, STATUS_QUEUE>,
    /// Raised by `pump_connection` on every MQTT `Disconnected`, so `publish_loop` resubscribes
    /// (the client uses a clean session, so the broker forgets subscriptions on disconnect).
    disconnected: Signal<NoopRawMutex, ()>,
    /// Health, for `config_window` and the BLE `info` characteristic. Written by
    /// `wifi_watchdog` (WiFi, IP) and `publish_loop` (subscribed).
    wifi_up: Cell<bool>,
    ip: Cell<Option<Ipv4Addr>>,
    subscribed: Cell<bool>,
}

impl Shared {
    fn new() -> Self {
        Self {
            relay_bits: Cell::new(0),
            commands: Channel::new(),
            statuses: Channel::new(),
            disconnected: Signal::new(),
            wifi_up: Cell::new(false),
            ip: Cell::new(None),
            subscribed: Cell::new(false),
        }
    }

    fn snapshot(&self, relay: Option<u8>, reason: &'static str) -> Status {
        Status {
            relays: self.relay_bits.get(),
            relay,
            reason,
        }
    }
}

/// Parses the relay number out of `<prefix>/<n>`. Returns Err with the raw suffix if the topic is
/// under the prefix but `n` isn't 1..=RELAY_COUNT, so the caller can report the rejection.
fn parse_relay_topic<'a>(prefix: &str, topic: &'a str) -> Option<Result<u8, &'a str>> {
    let suffix = topic.strip_prefix(prefix)?.strip_prefix('/')?;
    Some(match suffix.parse::<u8>() {
        Ok(n) if (1..=RELAY_COUNT as u8).contains(&n) => Ok(n),
        _ => Err(suffix),
    })
}

fn main() -> anyhow::Result<()> {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    // The device subscribes to "<prefix>/+", so its own publish topics must not be under it.
    let relay_subtopic = format!("{}/", CONFIG.topic_relay_prefix);
    for topic in [CONFIG.topic_status, CONFIG.topic_availability] {
        if topic.starts_with(&relay_subtopic) {
            anyhow::bail!("{topic} is under topic_relay_prefix; fix cfg.toml");
        }
    }

    if CONFIG.wifi_ssid.is_empty() {
        anyhow::bail!(
            "wifi_ssid is empty — fill in cfg.toml (see cfg.toml.example) before building"
        );
    }
    // cfg.toml holds the factory defaults; settings saved in NVS override them at boot. The
    // defaults must be valid on their own, so a bad save can always fall back to them.
    let defaults = Settings::from_defaults(
        CONFIG.wifi_ssid,
        CONFIG.wifi_pass,
        CONFIG.mqtt_url,
        CONFIG.mqtt_client_id,
    )
    .map_err(|e| anyhow::anyhow!("cfg.toml {e}; fix cfg.toml and rebuild"))?;
    let passkey = protocol::parse_passkey(CONFIG.ble_passkey)
        .map_err(|e| anyhow::anyhow!("cfg.toml {e}; fix cfg.toml and rebuild"))?;
    protocol::parse_name_prefix(CONFIG.ble_name_prefix)
        .map_err(|e| anyhow::anyhow!("cfg.toml {e}; fix cfg.toml and rebuild"))?;

    // Past the config checks, any failure restarts the board. esp-idf-sys ignores main's return
    // value, so returning would leave the board powered but no longer handling MQTT. The relays
    // are already off by then: their pins are reset when `start` drops the drivers.
    let e = start(&defaults, passkey)
        .err()
        .unwrap_or_else(|| anyhow::anyhow!("tasks stopped without an error"));
    log::error!("Fatal: {e:?}, restarting in {RESTART_DELAY_SECS}s");
    std::thread::sleep(Duration::from_secs(RESTART_DELAY_SECS));
    // SAFETY: esp_restart has no preconditions and does not return.
    unsafe { esp_idf_svc::sys::esp_restart() }
}

/// Sets up the relays and WiFi, then runs the tasks. Only returns on a failure.
fn start(defaults: &Settings, passkey: Option<u32>) -> anyhow::Result<()> {
    let peripherals = Peripherals::take()?;

    // --- Relays: driven to "off" before anything else (WiFi can take seconds) so a load never
    // floats in an undefined state during boot. Relay N is `relays[N - 1]`. GPIO16/17 were
    // found with `pin_probe` (see HARDWARE.md). ---
    let mut relays: Relays<'_> = [
        PinDriver::output(peripherals.pins.gpio16)?,
        PinDriver::output(peripherals.pins.gpio17)?,
    ];
    for pin in relays.iter_mut() {
        set_relay(pin, false)?;
    }

    // IO0 is the download-mode button, but once booted it's an ordinary input (low when pressed).
    // Holding it opens the BLE configuration window, which the LED on GPIO23 shows.
    let button = PinDriver::input(peripherals.pins.gpio0, Pull::Up)?;
    let mut led = PinDriver::output(peripherals.pins.gpio23)?;
    led.set_low()?;

    let sys_loop = EspSystemEventLoop::take()?;
    let nvs = EspDefaultNvsPartition::take()?;
    let timers = EspTaskTimerService::new()?;

    let store = SettingsStore::open(nvs.clone())?;
    let (settings, source) = store.load(defaults);
    log::info!(
        "Settings ({source:?}): wifi_ssid={:?}, mqtt={}, client_id={:?}",
        settings.wifi_ssid,
        settings.mqtt_url(),
        settings.mqtt_client_id
    );

    let mut wifi = AsyncWifi::wrap(
        EspWifi::new(peripherals.modem, sys_loop.clone(), Some(nvs))?,
        sys_loop,
        timers.clone(),
    )?;

    wifi.set_configuration(&Configuration::Client(ClientConfiguration {
        // Lengths are already validated, so these conversions can't fail.
        ssid: settings
            .wifi_ssid
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("wifi_ssid is too long"))?,
        password: settings
            .wifi_pass
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("wifi_pass is too long"))?,
        auth_method: if settings.wifi_pass.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        },
        ..Default::default()
    }))?;

    // Everything below runs as cooperative tasks on this (main) task's stack. Its size is set in
    // sdkconfig.defaults; the default 3.5 KiB is too small.
    let window = ConfigWindow {
        store,
        defaults,
        settings: &settings,
        saved: source == Source::Saved,
        passkey,
        auto_open_after: (CONFIG.ble_auto_open_secs > 0)
            .then(|| Duration::from_secs(CONFIG.ble_auto_open_secs.into())),
        button,
        led,
    };

    block_on(run(&mut wifi, relays, &timers, &settings, window))
}

/// Starts WiFi and MQTT, then runs the four tasks until one of them fails.
async fn run(
    wifi: &mut AsyncWifi<EspWifi<'static>>,
    relays: Relays<'_>,
    timers: &EspTaskTimerService,
    settings: &Settings,
    window: ConfigWindow<'_>,
) -> anyhow::Result<()> {
    wifi.start().await?;
    match connect_wifi(wifi).await {
        Ok(()) => log::info!("WiFi connected"),
        Err(e) => log::warn!("WiFi connect failed at boot: {e:?}, watchdog will retry"),
    }

    let mqtt_config = MqttClientConfiguration {
        client_id: Some(&settings.mqtt_client_id),
        keep_alive_interval: Some(Duration::from_secs(MQTT_KEEP_ALIVE_SECS)),
        lwt: Some(LwtConfiguration {
            topic: CONFIG.topic_availability,
            payload: AVAILABILITY_OFFLINE.as_bytes(),
            qos: QoS::AtLeastOnce,
            retain: true,
        }),
        ..Default::default()
    };
    let mqtt_url = settings.mqtt_url();
    let (mut client, mut connection) = EspAsyncMqttClient::new(&mqtt_url, &mqtt_config)?;

    let shared = Shared::new();
    let wifi_timer = timers.timer_async()?;

    let result = select(
        pin!(select4(
            pin!(wifi_watchdog(wifi, wifi_timer, &shared)),
            pin!(pump_connection(&mut connection, &shared)),
            pin!(drive_relays(relays, &shared)),
            pin!(publish_loop(&mut client, &shared, timers)),
        )),
        pin!(config_window(window, &shared, timers)),
    )
    .await;

    match result {
        Either::First(
            Either4::First(r) | Either4::Second(r) | Either4::Third(r) | Either4::Fourth(r),
        )
        | Either::Second(r) => r,
    }
}

/// Keeps the station connected. esp-idf-svc doesn't reconnect it on its own, so after a router
/// reboot or AP dropout this retries until the interface is back up. While the link is up it
/// sleeps until the next WiFi event (such as a disconnect), re-checking every WIFI_CHECK_SECS
/// anyway. Relay state is untouched. The MQTT client reconnects by itself once the network
/// returns, and `publish_loop` resubscribes.
async fn wifi_watchdog(
    wifi: &mut AsyncWifi<EspWifi<'static>>,
    mut timer: EspAsyncTimer,
    shared: &Shared,
) -> anyhow::Result<()> {
    let check = Duration::from_secs(WIFI_CHECK_SECS);
    let mut down = false;
    loop {
        let up = wifi.is_up().unwrap_or(false);
        shared.wifi_up.set(up);
        shared.ip.set(if up {
            wifi.wifi()
                .sta_netif()
                .get_ip_info()
                .ok()
                .map(|info| info.ip)
        } else {
            None
        });
        if up {
            // Returns early on a link change; the timeout (an Err) just means "check again".
            let _ = wifi.wifi_wait(|w| w.is_up(), Some(check)).await;
            continue;
        }
        if !down {
            log::warn!("WiFi down, reconnecting...");
            down = true;
        }
        match connect_wifi(wifi).await {
            Ok(()) => {
                log::info!("WiFi reconnected");
                down = false;
            }
            Err(e) => {
                log::warn!("WiFi reconnect failed: {e:?}");
                timer.after(check).await?;
            }
        }
    }
}

/// Pumps the MQTT connection. It must keep running, or the client's internal connect/subscribe
/// state machine never progresses (esp-rs/esp-idf-svc#441). It must never wait on the client or
/// on a full queue, because a `publish()` in flight can be waiting for this very event to be
/// consumed. So it only parses and forwards with `try_send`.
async fn pump_connection(
    connection: &mut EspAsyncMqttConnection,
    shared: &Shared,
) -> anyhow::Result<()> {
    while let Ok(event) = connection.next().await {
        match event.payload() {
            EventPayload::Received {
                topic: Some(topic),
                data,
                ..
            } => handle_message(shared, topic, data),
            EventPayload::Disconnected => {
                log::warn!("MQTT disconnected");
                shared.disconnected.signal(());
            }
            _ => {}
        }
    }
    anyhow::bail!("MQTT connection closed")
}

/// Turns one received message into a command for `drive_relays`, or a rejection status.
fn handle_message(shared: &Shared, topic: &str, data: &[u8]) {
    let reject = |relay: Option<u8>, reason: &'static str| {
        if shared
            .statuses
            .try_send(shared.snapshot(relay, reason))
            .is_err()
        {
            log::warn!("Status queue full, dropped {reason}");
        }
    };
    match parse_relay_topic(CONFIG.topic_relay_prefix, topic) {
        None => log::warn!("Received message on unexpected topic: {topic}"),
        Some(Err(suffix)) => {
            log::warn!("Rejected unknown relay: {suffix}");
            reject(None, "rejected_invalid_relay");
        }
        Some(Ok(relay)) => match std::str::from_utf8(data).ok().and_then(Action::parse) {
            Some(action) => {
                if shared.commands.try_send(Command { relay, action }).is_err() {
                    log::warn!("Command queue full, dropped {action:?} for relay {relay}");
                }
            }
            None => {
                log::warn!(
                    "Rejected invalid payload for relay {relay}: {:?}",
                    String::from_utf8_lossy(data)
                );
                reject(Some(relay), "rejected_invalid_command");
            }
        },
    }
}

/// Sole owner of the relay pins: applies commands as they arrive and reports each change.
async fn drive_relays(mut relays: Relays<'_>, shared: &Shared) -> anyhow::Result<()> {
    loop {
        let Command { relay, action } = shared.commands.receive().await;
        let bit = 1u8 << (relay - 1);
        let bits = shared.relay_bits.get();
        let on = match action {
            Action::On => true,
            Action::Off => false,
            Action::Toggle => bits & bit == 0,
        };
        set_relay(&mut relays[(relay - 1) as usize], on)?;
        let bits = if on { bits | bit } else { bits & !bit };
        shared.relay_bits.set(bits);
        log::info!("Relay {relay} -> {}", if on { "on" } else { "off" });
        shared
            .statuses
            .send(shared.snapshot(Some(relay), action.reason()))
            .await;
    }
}

/// The only caller of `subscribe()` and `publish()`. While not subscribed (boot, or after a
/// disconnect) it retries `subscribe("<prefix>/+")` every SUBSCRIBE_RETRY_MS. The first attempts
/// are expected to fail until the connection is up. Subscribe is not gated on a `Connected` event;
/// that has been seen to hang with esp-idf-svc. Meanwhile it publishes every queued status and
/// the heartbeat.
async fn publish_loop(
    client: &mut EspAsyncMqttClient,
    shared: &Shared,
    timers: &EspTaskTimerService,
) -> anyhow::Result<()> {
    let filter = format!("{}/+", CONFIG.topic_relay_prefix);
    let mut heartbeat = timers.timer_async()?;
    heartbeat.every(Duration::from_secs(HEARTBEAT_SECS))?;
    let mut retry = timers.timer_async()?;
    let mut subscribed = false;
    let mut warned = false;

    loop {
        if !subscribed {
            // Forget disconnects from before this attempt; a later one must trigger a resubscribe.
            shared.disconnected.reset();
            match client.subscribe(&filter, QoS::AtLeastOnce).await {
                Ok(_) => {
                    log::info!("Subscribed to {filter}");
                    log::info!("Main task stack headroom: {} bytes", stack_headroom());
                    subscribed = true;
                    shared.subscribed.set(true);
                    warned = false;
                    // Replace a retained "offline" Last Will from an earlier drop, then announce
                    // the current state.
                    publish(client, CONFIG.topic_availability, AVAILABILITY_ONLINE, true).await;
                    publish_status(client, &shared.snapshot(None, "connected")).await;
                }
                Err(e) if !warned => {
                    log::warn!("Failed to subscribe to {filter}: {e:?}, retrying...");
                    warned = true;
                }
                Err(_) => {}
            }
        }

        let waiting_for_disconnect = subscribed;
        let wake = async {
            if waiting_for_disconnect {
                shared.disconnected.wait().await;
                Ok(())
            } else {
                retry.after(Duration::from_millis(SUBSCRIBE_RETRY_MS)).await
            }
        };
        let event = select3(shared.statuses.receive(), heartbeat.tick(), wake).await;

        match event {
            Either3::First(status) => publish_status(client, &status).await,
            Either3::Second(tick) => {
                tick?;
                publish_status(client, &shared.snapshot(None, "heartbeat")).await;
            }
            Either3::Third(woken) => {
                woken?;
                subscribed = false;
                shared.subscribed.set(false);
            }
        }
    }
}

/// Brings the station up: associates with the AP if needed, then waits for an IP. Each step
/// times out after ~15s inside esp-idf-svc.
async fn connect_wifi(wifi: &mut AsyncWifi<EspWifi<'static>>) -> anyhow::Result<()> {
    if !wifi.is_connected()? {
        wifi.connect().await?;
    }
    wifi.wait_netif_up().await?;
    Ok(())
}

fn set_relay(pin: &mut PinDriver<'_, Output>, on: bool) -> anyhow::Result<()> {
    if on == RELAY_ACTIVE_HIGH {
        pin.set_high()?;
    } else {
        pin.set_low()?;
    }
    Ok(())
}

/// Publishes a small JSON status payload, e.g.
/// {"relays":["on","off"],"relay":1,"reason":"switch_on"} or
/// {"relays":["on","off"],"relay":null,"reason":"heartbeat"}.
async fn publish_status(client: &mut EspAsyncMqttClient, status: &Status) {
    let relays = (0..RELAY_COUNT)
        .map(|i| {
            if status.relays & (1 << i) != 0 {
                r#""on""#
            } else {
                r#""off""#
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let relay = status.relay.map_or("null".to_string(), |r| r.to_string());
    let payload = format!(
        r#"{{"relays":[{relays}],"relay":{relay},"reason":"{}"}}"#,
        status.reason
    );
    // Retained, so a client that subscribes later gets the current state at once. Rejections
    // aren't retained: a new subscriber shouldn't be shown an old error.
    let retain = !status.reason.starts_with("rejected_");
    publish(client, CONFIG.topic_status, &payload, retain).await;
}

async fn publish(client: &mut EspAsyncMqttClient, topic: &str, payload: &str, retain: bool) {
    if let Err(e) = client
        .publish(topic, QoS::AtLeastOnce, retain, payload.as_bytes())
        .await
    {
        log::warn!("Failed to publish {topic}: {e:?}");
    }
}

/// Bytes of the current task's stack that have never been used (ESP-IDF counts in bytes).
fn stack_headroom() -> u32 {
    // SAFETY: a null handle means "the calling task", which always exists.
    unsafe { esp_idf_svc::sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) }
}

/// What `config_window` needs, gathered in `start`.
struct ConfigWindow<'a> {
    store: SettingsStore,
    defaults: &'a Settings,
    /// The settings the board is running with.
    settings: &'a Settings,
    /// True when `settings` includes saved overrides.
    saved: bool,
    /// None when `ble_passkey` is empty: the window never opens.
    passkey: Option<u32>,
    /// WiFi or MQTT down this long opens the window by itself (`ble_auto_open_secs`). None: never.
    auto_open_after: Option<Duration>,
    button: PinDriver<'a, Input>,
    led: PinDriver<'a, Output>,
}

struct OpenWindow {
    reason: WindowReason,
    connected: bool,
    /// When the window opened or the last phone disconnected.
    idle_since: Instant,
}

/// The BLE configuration window (docs/ble-config.md). It opens when IO0 is held for 3 s, or by
/// itself when WiFi or MQTT has been down for `ble_auto_open_secs`, and closes after
/// WINDOW_IDLE_CLOSE without a phone once the board is healthy. A valid write to `settings` is
/// saved to NVS and the board restarts with it. Relays and MQTT keep running throughout.
async fn config_window(
    mut w: ConfigWindow<'_>,
    shared: &Shared,
    timers: &EspTaskTimerService,
) -> anyhow::Result<()> {
    let Some(passkey) = w.passkey else {
        log::info!("BLE configuration disabled: ble_passkey is empty in cfg.toml");
        return core::future::pending().await;
    };
    let mac = wifi_mac()?;
    let mac_text = protocol::mac_string(&mac);
    let name = protocol::device_name(CONFIG.ble_name_prefix, &mac);
    let fw = firmware_version();
    let info = |reason: WindowReason| {
        protocol::info_json(&Info {
            fw: &fw,
            mac: &mac_text,
            settings: w.settings,
            saved: w.saved,
            wifi_up: shared.wifi_up.get(),
            ip: shared.ip.get(),
            subscribed: shared.subscribed.get(),
            window: reason,
        })
    };

    log::info!("BLE configuration ready: hold IO0 for 3 s to advertise as {name}");
    let mut tick = timers.timer_async()?;
    tick.every(Duration::from_millis(WINDOW_TICK_MS))?;
    let mut restart_timer = timers.timer_async()?;
    let mut ble: Option<BleConfig> = None;
    let mut open: Option<OpenWindow> = None;
    let mut ticks: u32 = 0;
    let mut held_ticks: u32 = 0;
    let mut unhealthy_since: Option<Instant> = None;

    loop {
        match select(tick.tick(), BLE_EVENTS.receive()).await {
            Either::First(ticked) => {
                ticked?;
                ticks = ticks.wrapping_add(1);
                let now = Instant::now();
                let pressed = w.button.is_low();
                if pressed && held_ticks == 0 {
                    log::info!("IO0 pressed");
                } else if !pressed && held_ticks > 0 {
                    log::info!(
                        "IO0 released after {} ms",
                        held_ticks as u64 * WINDOW_TICK_MS
                    );
                }
                held_ticks = if pressed {
                    held_ticks.saturating_add(1)
                } else {
                    0
                };
                let healthy = shared.wifi_up.get() && shared.subscribed.get();
                if healthy {
                    unhealthy_since = None;
                } else {
                    unhealthy_since.get_or_insert(now);
                }

                match &open {
                    None => {
                        let reason = if held_ticks == BUTTON_HOLD_TICKS {
                            Some(WindowReason::Button)
                        } else if unhealthy_since
                            .zip(w.auto_open_after)
                            .is_some_and(|(since, after)| now - since >= after)
                        {
                            Some(WindowReason::Auto)
                        } else {
                            None
                        };
                        if let Some(reason) = reason {
                            let ble = match &mut ble {
                                Some(ble) => ble,
                                none => none.insert(BleConfig::start(passkey, name.clone())?),
                            };
                            ble.open(&info(reason))?;
                            log::info!(
                                "Configuration window open ({}), advertising as {}",
                                reason.as_str(),
                                ble.name()
                            );
                            open = Some(OpenWindow {
                                reason,
                                connected: false,
                                idle_since: now,
                            });
                        }
                    }
                    Some(o) => {
                        if !o.connected && ticks.is_multiple_of(ADVERTISING_CHECK_TICKS) {
                            if let Some(ble) = &ble {
                                match ble.keep_advertising() {
                                    Ok(true) => {
                                        log::warn!("BLE advertising had stopped; restarted it")
                                    }
                                    Ok(false) => {}
                                    // Not fatal: retried on the next check.
                                    Err(e) => log::warn!("{e:?}"),
                                }
                            }
                        }
                        if !o.connected && healthy && now - o.idle_since >= WINDOW_IDLE_CLOSE {
                            if let Some(ble) = &ble {
                                ble.close()?;
                            }
                            log::info!("Configuration window closed");
                            open = None;
                        }
                    }
                }

                // While closed it's on only while IO0 is held, as feedback; once open, it's on while a
                // phone is connected and blinks otherwise.
                let led_on = match &open {
                    None => held_ticks > 0,
                    Some(o) if o.connected => true,
                    Some(_) => (ticks / LED_BLINK_TICKS).is_multiple_of(2),
                };
                if led_on {
                    w.led.set_high()?;
                } else {
                    w.led.set_low()?;
                }
            }
            Either::Second(event) => {
                let (Some(ble), Some(o)) = (&ble, open.as_mut()) else {
                    continue;
                };
                match event {
                    BleEvent::Connected => {
                        o.connected = true;
                        ble.set_info(&info(o.reason));
                    }
                    BleEvent::Disconnected => {
                        o.connected = false;
                        o.idle_since = Instant::now();
                    }
                    BleEvent::Write(data) => {
                        if handle_write(ble, &w.store, w.defaults, &data) {
                            restart_timer
                                .after(Duration::from_millis(SAVE_RESTART_MS))
                                .await?;
                            log::info!("Restarting with the new settings");
                            // SAFETY: esp_restart has no preconditions and does not return.
                            unsafe { esp_idf_svc::sys::esp_restart() }
                        }
                    }
                }
            }
        }
    }
}

/// Validates and saves one write to `settings`, and reports the outcome on `result`. Returns
/// true when new settings were saved and the board should restart.
fn handle_write(ble: &BleConfig, store: &SettingsStore, defaults: &Settings, data: &[u8]) -> bool {
    let patch = match protocol::parse_write(data) {
        Ok(patch) => patch,
        Err(rejection) => {
            log::warn!("Rejected settings write: {}", rejection.reason);
            ble.send_result(&protocol::result_rejected(None, &rejection.reason));
            return false;
        }
    };
    match store.save(defaults, &patch) {
        Ok(settings) => {
            log::info!(
                "Saved settings: wifi_ssid={:?}, mqtt={}, client_id={:?}",
                settings.wifi_ssid,
                settings.mqtt_url(),
                settings.mqtt_client_id
            );
            ble.send_result(&protocol::result_saved(SAVE_RESTART_MS));
            true
        }
        Err(e) => {
            if let Some(invalid) = e.downcast_ref::<Invalid>() {
                log::warn!("Rejected settings: {invalid}");
                ble.send_result(&protocol::result_rejected(
                    Some(invalid.field),
                    invalid.reason,
                ));
            } else {
                log::error!("Saving settings failed: {e:?}");
                ble.send_result(&protocol::result_error(&e.to_string()));
            }
            false
        }
    }
}

/// The WiFi station MAC address, used for the BLE device name and `info`.
fn wifi_mac() -> anyhow::Result<[u8; 6]> {
    let mut mac = [0u8; 6];
    // SAFETY: esp_read_mac writes exactly 6 bytes into the buffer.
    esp_idf_svc::sys::esp!(unsafe {
        esp_idf_svc::sys::esp_read_mac(
            mac.as_mut_ptr(),
            esp_idf_svc::sys::esp_mac_type_t_ESP_MAC_WIFI_STA,
        )
    })?;
    Ok(mac)
}

/// The app version ESP-IDF embeds at build time (`git describe` of the repo).
fn firmware_version() -> String {
    // SAFETY: esp_app_get_description returns a pointer to the static app descriptor, whose
    // `version` is a NUL-terminated string.
    unsafe {
        core::ffi::CStr::from_ptr(
            (*esp_idf_svc::sys::esp_app_get_description())
                .version
                .as_ptr(),
        )
        .to_string_lossy()
        .into_owned()
    }
}
