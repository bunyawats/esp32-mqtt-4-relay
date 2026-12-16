//! The JSON spoken over the BLE configuration service (docs/ble-config.md, "GATT interface").
//! Plain Rust plus serde, no ESP-IDF imports, so the tests run on the host (host-tests/).

use std::net::Ipv4Addr;

use serde_json::json;

use crate::settings::{Settings, SettingsPatch};

/// Bumped only on an incompatible change to the JSON below.
pub const PROTO: u32 = 1;

/// Why the configuration window is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowReason {
    /// IO0 was held.
    Button,
    /// WiFi or MQTT was down for too long.
    Auto,
}

impl WindowReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::Auto => "auto",
        }
    }
}

/// Everything the `info` characteristic reports.
pub struct Info<'a> {
    pub fw: &'a str,
    pub mac: &'a str,
    pub settings: &'a Settings,
    /// True when saved overrides are in use, false for cfg.toml defaults only.
    pub saved: bool,
    pub wifi_up: bool,
    pub ip: Option<Ipv4Addr>,
    pub subscribed: bool,
    pub window: WindowReason,
}

/// The `info` JSON. The WiFi password is never included, only whether one is set.
pub fn info_json(info: &Info<'_>) -> String {
    let s = info.settings;
    json!({
        "proto": PROTO,
        "fw": info.fw,
        "mac": info.mac,
        "settings": {
            "wifi_ssid": s.wifi_ssid,
            "wifi_pass_set": !s.wifi_pass.is_empty(),
            "mqtt_host": s.mqtt_host,
            "mqtt_port": s.mqtt_port,
            "mqtt_client_id": s.mqtt_client_id,
        },
        "source": if info.saved { "saved" } else { "defaults" },
        "state": {
            "wifi": if info.wifi_up { "up" } else { "down" },
            "ip": info.ip.map(|ip| ip.to_string()),
            "mqtt": if info.subscribed { "subscribed" } else { "disconnected" },
        },
        "window": info.window.as_str(),
    })
    .to_string()
}

/// A write to `settings` that was turned away before validation: bad JSON, an unknown field or
/// no fields at all.
#[derive(Debug, PartialEq, Eq)]
pub struct Rejection {
    pub reason: String,
}

/// Parses a write to the `settings` characteristic. Field values are validated later, against
/// the full settings, by `SettingsStore::save`.
pub fn parse_write(data: &[u8]) -> Result<SettingsPatch, Rejection> {
    let text = std::str::from_utf8(data).map_err(|_| Rejection {
        reason: "not UTF-8".into(),
    })?;
    let patch: SettingsPatch = serde_json::from_str(text).map_err(|e| Rejection {
        reason: e.to_string(),
    })?;
    if patch.is_empty() {
        return Err(Rejection {
            reason: "no settings to change".into(),
        });
    }
    Ok(patch)
}

pub fn result_saved(restart_ms: u64) -> String {
    json!({ "status": "saved", "restart_ms": restart_ms }).to_string()
}

pub fn result_rejected(field: Option<&str>, reason: &str) -> String {
    json!({ "status": "rejected", "field": field, "reason": reason }).to_string()
}

pub fn result_error(reason: &str) -> String {
    json!({ "status": "error", "reason": reason }).to_string()
}

/// Parses cfg.toml's `ble_passkey`: empty disables BLE configuration, otherwise exactly six
/// digits.
pub fn parse_passkey(text: &str) -> Result<Option<u32>, &'static str> {
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() != 6 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err("ble_passkey must be empty or exactly 6 digits");
    }
    text.parse()
        .map(Some)
        .map_err(|_| "ble_passkey must be 6 digits")
}

/// Longest `ble_name_prefix`. NimBLE fits at most 29 bytes of name in a scan response, and the
/// MAC suffix takes 4 of them.
pub const NAME_PREFIX_MAX: usize = 25;

/// Checks cfg.toml's `ble_name_prefix`: 1-25 printable ASCII characters.
pub fn parse_name_prefix(prefix: &str) -> Result<&str, &'static str> {
    if prefix.is_empty() || prefix.len() > NAME_PREFIX_MAX {
        return Err("ble_name_prefix must be 1-25 characters");
    }
    if !prefix.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
        return Err("ble_name_prefix must be printable ASCII");
    }
    Ok(prefix)
}

/// `<prefix>XXXX` from the last two bytes of the WiFi MAC, so boards can be told apart.
pub fn device_name(prefix: &str, mac: &[u8; 6]) -> String {
    format!("{prefix}{:02x}{:02x}", mac[4], mac[5])
}

pub fn mac_string(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings::from_defaults(
            "Home",
            "password1",
            "mqtt://mqtt-broker.local",
            "esp32-relay",
        )
        .unwrap()
    }

    #[test]
    fn info_hides_the_password() {
        let s = settings();
        let json = info_json(&Info {
            fw: "abc123",
            mac: "70:4b:ca:5b:77:40",
            settings: &s,
            saved: true,
            wifi_up: true,
            ip: Some(Ipv4Addr::new(192, 168, 1, 38)),
            subscribed: false,
            window: WindowReason::Auto,
        });
        assert!(!json.contains("password1"), "{json}");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["proto"], 1);
        assert_eq!(v["settings"]["wifi_pass_set"], true);
        assert_eq!(v["settings"]["mqtt_port"], 1883);
        assert_eq!(v["source"], "saved");
        assert_eq!(v["state"]["ip"], "192.168.1.38");
        assert_eq!(v["state"]["mqtt"], "disconnected");
        assert_eq!(v["window"], "auto");
    }

    #[test]
    fn info_reports_missing_ip_as_null() {
        let s = settings();
        let json = info_json(&Info {
            fw: "x",
            mac: "m",
            settings: &s,
            saved: false,
            wifi_up: false,
            ip: None,
            subscribed: false,
            window: WindowReason::Button,
        });
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["state"]["ip"].is_null());
        assert_eq!(v["source"], "defaults");
    }

    #[test]
    fn parses_writes() {
        let patch = parse_write(br#"{"mqtt_host":"a.local","mqtt_port":1884}"#).unwrap();
        assert_eq!(patch.mqtt_host.as_deref(), Some("a.local"));
        assert_eq!(patch.mqtt_port, Some(1884));
        assert!(parse_write(b"{}").is_err());
        assert!(parse_write(b"not json").is_err());
        assert!(parse_write(&[0xff, 0xfe]).is_err());
        let unknown = parse_write(br#"{"mqtt_prot":1884}"#).unwrap_err();
        assert!(unknown.reason.contains("mqtt_prot"), "{}", unknown.reason);
    }

    #[test]
    fn builds_results() {
        let v: serde_json::Value = serde_json::from_str(&result_saved(1000)).unwrap();
        assert_eq!(v["status"], "saved");
        assert_eq!(v["restart_ms"], 1000);
        let v: serde_json::Value =
            serde_json::from_str(&result_rejected(Some("mqtt_port"), "must be 1-65535")).unwrap();
        assert_eq!(v["field"], "mqtt_port");
        let v: serde_json::Value = serde_json::from_str(&result_rejected(None, "bad")).unwrap();
        assert!(v["field"].is_null());
        let v: serde_json::Value = serde_json::from_str(&result_error("ESP_FAIL")).unwrap();
        assert_eq!(v["status"], "error");
    }

    #[test]
    fn parses_passkeys() {
        assert_eq!(parse_passkey(""), Ok(None));
        assert_eq!(parse_passkey("123456"), Ok(Some(123456)));
        assert_eq!(parse_passkey("012345"), Ok(Some(12345)));
        assert!(parse_passkey("12345").is_err());
        assert!(parse_passkey("1234567").is_err());
        assert!(parse_passkey("12a456").is_err());
    }

    #[test]
    fn names_and_macs() {
        let mac = [0x70, 0x4b, 0xca, 0x5b, 0x77, 0x40];
        assert_eq!(device_name("relay-setup-", &mac), "relay-setup-7740");
        assert_eq!(device_name("kitchen-", &mac), "kitchen-7740");
        assert_eq!(mac_string(&mac), "70:4b:ca:5b:77:40");
    }

    #[test]
    fn name_prefixes() {
        assert_eq!(parse_name_prefix("relay-setup-"), Ok("relay-setup-"));
        assert_eq!(parse_name_prefix(&"a".repeat(25)), Ok("a".repeat(25).as_str()));
        assert!(parse_name_prefix("").is_err());
        assert!(parse_name_prefix(&"a".repeat(26)).is_err());
        assert!(parse_name_prefix("caf\u{e9}-").is_err());
        assert!(parse_name_prefix("tab\t").is_err());
    }
}
