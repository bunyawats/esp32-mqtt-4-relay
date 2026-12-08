//! The BLE side of the configuration window (docs/ble-config.md): a NimBLE GATT server with the
//! `info`, `settings` and `result` characteristics, protected by a static passkey.
//!
//! NimBLE runs its callbacks on its own host thread, so they only forward `BleEvent`s through
//! `BLE_EVENTS` (a cross-thread channel, never blocking). `config_window` in main.rs does the
//! work on the main task. NimBLE is started on the first window open and then kept running;
//! closing the window stops advertising and drops any connection.

use std::sync::Arc;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use esp32_nimble::enums::{AuthReq, SecurityIOCap};
use esp32_nimble::utilities::mutex::Mutex;
use esp32_nimble::utilities::BleUuid;
use esp32_nimble::{uuid128, BLEAdvertisementData, BLECharacteristic, BLEDevice, NimbleProperties};

const SERVICE_UUID: BleUuid = uuid128!("5e2a0000-7c1b-4d0e-9a51-3f7b2c8d1e00");
const INFO_UUID: BleUuid = uuid128!("5e2a0001-7c1b-4d0e-9a51-3f7b2c8d1e00");
const SETTINGS_UUID: BleUuid = uuid128!("5e2a0002-7c1b-4d0e-9a51-3f7b2c8d1e00");
const RESULT_UUID: BleUuid = uuid128!("5e2a0003-7c1b-4d0e-9a51-3f7b2c8d1e00");

/// Events from NimBLE's host thread to `config_window`.
pub enum BleEvent {
    Connected,
    Disconnected,
    /// The bytes written to `settings`.
    Write(Vec<u8>),
}

/// Small: a phone produces a handful of events per minute.
const EVENT_QUEUE: usize = 4;
pub static BLE_EVENTS: Channel<CriticalSectionRawMutex, BleEvent, EVENT_QUEUE> = Channel::new();

fn send(event: BleEvent) {
    if BLE_EVENTS.try_send(event).is_err() {
        log::warn!("BLE event queue full, dropped an event");
    }
}

pub struct BleConfig {
    name: String,
    info: Arc<Mutex<BLECharacteristic>>,
    result: Arc<Mutex<BLECharacteristic>>,
}

impl BleConfig {
    /// Starts NimBLE and registers the service. Advertising starts in `open`.
    pub fn start(passkey: u32, name: String) -> anyhow::Result<Self> {
        let device = BLEDevice::take();
        // The GAP name a connected client reads; NimBLE's default is "nimble".
        BLEDevice::set_device_name(&name).map_err(|e| anyhow::anyhow!("BLE device name: {e:?}"))?;
        device
            .security()
            .set_auth(AuthReq::all())
            .set_passkey(passkey)
            .set_io_cap(SecurityIOCap::DisplayOnly)
            .resolve_rpa();

        let server = device.get_server();
        server.on_connect(|_, desc| {
            log::info!("BLE connected: {:?}", desc.address());
            send(BleEvent::Connected);
        });
        server.on_disconnect(|desc, reason| {
            log::info!("BLE disconnected: {:?} ({reason:?})", desc.address());
            send(BleEvent::Disconnected);
        });
        server.on_authentication_complete(|_, desc, result| {
            log::info!("BLE pairing: {result:?}, bonded={}", desc.bonded());
        });

        let service = server.create_service(SERVICE_UUID);
        let info = service.lock().create_characteristic(
            INFO_UUID,
            NimbleProperties::READ | NimbleProperties::READ_ENC | NimbleProperties::READ_AUTHEN,
        );
        let settings = service.lock().create_characteristic(
            SETTINGS_UUID,
            NimbleProperties::WRITE | NimbleProperties::WRITE_ENC | NimbleProperties::WRITE_AUTHEN,
        );
        // Runs on NimBLE's thread with `settings` locked: copy the bytes and return.
        settings
            .lock()
            .on_write(|args| send(BleEvent::Write(args.recv_data().to_vec())));
        let result = service.lock().create_characteristic(
            RESULT_UUID,
            NimbleProperties::READ | NimbleProperties::READ_ENC | NimbleProperties::NOTIFY,
        );
        result.lock().set_value(b"{}");

        Ok(Self { name, info, result })
    }

    /// Starts advertising, with `info_json` as the current `info` value.
    pub fn open(&self, info_json: &str) -> anyhow::Result<()> {
        self.set_info(info_json);
        let device = BLEDevice::take();
        device.get_server().advertise_on_disconnect(true);
        let mut advertising = device.get_advertising().lock();
        advertising
            .set_data(
                BLEAdvertisementData::new()
                    .name(&self.name)
                    .add_service_uuid(SERVICE_UUID),
            )
            .map_err(|e| anyhow::anyhow!("BLE advertising data: {e:?}"))?;
        advertising
            .start()
            .map_err(|e| anyhow::anyhow!("BLE advertising start: {e:?}"))?;
        Ok(())
    }

    /// Stops advertising and disconnects any phone.
    pub fn close(&self) -> anyhow::Result<()> {
        let device = BLEDevice::take();
        let server = device.get_server();
        server.advertise_on_disconnect(false);
        device
            .get_advertising()
            .lock()
            .stop()
            .map_err(|e| anyhow::anyhow!("BLE advertising stop: {e:?}"))?;
        let handles: Vec<u16> = server.connections().map(|c| c.conn_handle()).collect();
        for handle in handles {
            if let Err(e) = server.disconnect(handle) {
                log::warn!("BLE disconnect failed: {e:?}");
            }
        }
        Ok(())
    }

    /// Restarts advertising if it stopped with no client connected. esp32-nimble ignores a
    /// connection attempt that fails (a `CONNECT` event with a non-zero status, e.g. a peer whose
    /// bond the board no longer has), and NimBLE has already stopped advertising for it, so
    /// without this the window would stay open but invisible. Returns true if it restarted.
    pub fn keep_advertising(&self) -> anyhow::Result<bool> {
        let device = BLEDevice::take();
        if device.get_server().connected_count() > 0 {
            return Ok(false);
        }
        let mut advertising = device.get_advertising().lock();
        if advertising.is_advertising() {
            return Ok(false);
        }
        advertising
            .start()
            .map_err(|e| anyhow::anyhow!("BLE advertising restart: {e:?}"))?;
        Ok(true)
    }

    pub fn set_info(&self, json: &str) {
        self.info.lock().set_value(json.as_bytes());
    }

    /// Sets `result` and notifies a subscribed phone.
    pub fn send_result(&self, json: &str) {
        self.result.lock().set_value(json.as_bytes()).notify();
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}
