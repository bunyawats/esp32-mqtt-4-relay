//! Runtime settings: the cfg.toml values compiled into the firmware are the factory defaults, and
//! values saved in NVS (by the BLE configuration window, see docs/ble-config.md) override them.
//!
//! This file is plain Rust plus serde, with no ESP-IDF imports, so its tests run on the host (see
//! CLAUDE.md). The NVS side is in `settings_store.rs`.

use serde::{Deserialize, Serialize};

const DEFAULT_MQTT_PORT: u16 = 1883;
const SSID_MAX: usize = 32;
const PASS_MIN: usize = 8;
const PASS_MAX: usize = 63;
const HOST_MAX: usize = 253;
const CLIENT_ID_MAX: usize = 64;

/// The settings the firmware runs with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub wifi_ssid: String,
    /// Empty means an open network.
    pub wifi_pass: String,
    /// A hostname (e.g. `mqtt-broker.local`) or an IPv4 address.
    pub mqtt_host: String,
    pub mqtt_port: u16,
    pub mqtt_client_id: String,
}

/// A partial update: only the fields that are present change. It's also what NVS stores, so a
/// field nobody changed keeps following the cfg.toml default of the running firmware.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_ssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_pass: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mqtt_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mqtt_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mqtt_client_id: Option<String>,
}

/// Why a setting was rejected: the field name as it appears in JSON, and a short reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid {
    pub field: &'static str,
    pub reason: &'static str,
}

impl core::fmt::Display for Invalid {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

impl std::error::Error for Invalid {}

impl Settings {
    /// Builds the defaults from cfg.toml values. `mqtt_url` is `mqtt://host[:port]`.
    pub fn from_defaults(
        wifi_ssid: &str,
        wifi_pass: &str,
        mqtt_url: &str,
        mqtt_client_id: &str,
    ) -> Result<Self, Invalid> {
        let (mqtt_host, mqtt_port) = parse_mqtt_url(mqtt_url)?;
        let settings = Self {
            wifi_ssid: wifi_ssid.to_string(),
            wifi_pass: wifi_pass.to_string(),
            mqtt_host,
            mqtt_port,
            mqtt_client_id: mqtt_client_id.to_string(),
        };
        settings.validate()?;
        Ok(settings)
    }

    /// The URL for the MQTT client.
    pub fn mqtt_url(&self) -> String {
        format!("mqtt://{}:{}", self.mqtt_host, self.mqtt_port)
    }

    /// Returns these settings with `patch` applied, or the first invalid field. `self` is
    /// unchanged either way, so a bad patch never half-applies.
    pub fn apply(&self, patch: &SettingsPatch) -> Result<Self, Invalid> {
        let mut next = self.clone();
        if let Some(v) = &patch.wifi_ssid {
            next.wifi_ssid = v.clone();
        }
        if let Some(v) = &patch.wifi_pass {
            next.wifi_pass = v.clone();
        }
        if let Some(v) = &patch.mqtt_host {
            next.mqtt_host = v.clone();
        }
        if let Some(v) = patch.mqtt_port {
            next.mqtt_port = v;
        }
        if let Some(v) = &patch.mqtt_client_id {
            next.mqtt_client_id = v.clone();
        }
        next.validate()?;
        Ok(next)
    }

    pub fn validate(&self) -> Result<(), Invalid> {
        let ssid = self.wifi_ssid.len();
        if ssid == 0 || ssid > SSID_MAX {
            return Err(invalid("wifi_ssid", "must be 1-32 bytes"));
        }
        let pass = self.wifi_pass.len();
        if pass != 0 && !(PASS_MIN..=PASS_MAX).contains(&pass) {
            return Err(invalid("wifi_pass", "must be empty or 8-63 bytes"));
        }
        validate_host(&self.mqtt_host)?;
        if self.mqtt_port == 0 {
            return Err(invalid("mqtt_port", "must be 1-65535"));
        }
        let id = &self.mqtt_client_id;
        if id.is_empty() || id.len() > CLIENT_ID_MAX || id.chars().any(char::is_control) {
            return Err(invalid(
                "mqtt_client_id",
                "must be 1-64 bytes without control characters",
            ));
        }
        Ok(())
    }
}

impl SettingsPatch {
    /// Merges `newer` on top of `self`: fields set in `newer` win.
    pub fn merged(&self, newer: &SettingsPatch) -> SettingsPatch {
        SettingsPatch {
            wifi_ssid: newer.wifi_ssid.clone().or_else(|| self.wifi_ssid.clone()),
            wifi_pass: newer.wifi_pass.clone().or_else(|| self.wifi_pass.clone()),
            mqtt_host: newer.mqtt_host.clone().or_else(|| self.mqtt_host.clone()),
            mqtt_port: newer.mqtt_port.or(self.mqtt_port),
            mqtt_client_id: newer
                .mqtt_client_id
                .clone()
                .or_else(|| self.mqtt_client_id.clone()),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == SettingsPatch::default()
    }
}

fn invalid(field: &'static str, reason: &'static str) -> Invalid {
    Invalid { field, reason }
}

/// Splits `mqtt://host[:port]` into host and port. Only plain `mqtt://` is supported.
fn parse_mqtt_url(url: &str) -> Result<(String, u16), Invalid> {
    let bad = invalid("mqtt_url", "must be mqtt://host or mqtt://host:port");
    let rest = url.strip_prefix("mqtt://").ok_or(bad)?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().map_err(|_| bad)?),
        None => (rest, DEFAULT_MQTT_PORT),
    };
    validate_host(host).map_err(|_| bad)?;
    Ok((host.to_string(), port))
}

/// A DNS hostname or an IPv4 address: 1-253 chars of letters, digits, '-' and '.', with no
/// empty label and no label starting or ending with '-'.
fn validate_host(host: &str) -> Result<(), Invalid> {
    let bad = invalid("mqtt_host", "must be a hostname or IPv4 address");
    if host.is_empty() || host.len() > HOST_MAX {
        return Err(bad);
    }
    let labels_ok = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    if labels_ok {
        Ok(())
    } else {
        Err(bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Settings {
        Settings::from_defaults("Home", "password1", "mqtt://mqtt-broker.local:1883", "esp32-relay")
            .unwrap()
    }

    #[test]
    fn parses_mqtt_url() {
        assert_eq!(parse_mqtt_url("mqtt://h.local:1884").unwrap(), ("h.local".into(), 1884));
        assert_eq!(parse_mqtt_url("mqtt://192.168.1.40").unwrap(), ("192.168.1.40".into(), 1883));
        assert_eq!(parse_mqtt_url("mqtt://h.local:1883/").unwrap(), ("h.local".into(), 1883));
        assert!(parse_mqtt_url("mqtts://h.local:8883").is_err());
        assert!(parse_mqtt_url("mqtt://h.local:99999").is_err());
        assert!(parse_mqtt_url("mqtt://").is_err());
    }

    #[test]
    fn builds_url_from_parts() {
        assert_eq!(defaults().mqtt_url(), "mqtt://mqtt-broker.local:1883");
    }

    #[test]
    fn applies_only_present_fields() {
        let patch = SettingsPatch { mqtt_host: Some("other.local".into()), ..Default::default() };
        let next = defaults().apply(&patch).unwrap();
        assert_eq!(next.mqtt_host, "other.local");
        assert_eq!(next.wifi_ssid, "Home");
        assert_eq!(next.mqtt_port, 1883);
    }

    #[test]
    fn rejects_bad_values_and_reports_the_field() {
        let cases: [(SettingsPatch, &str); 6] = [
            (SettingsPatch { wifi_ssid: Some(String::new()), ..Default::default() }, "wifi_ssid"),
            (SettingsPatch { wifi_ssid: Some("x".repeat(33)), ..Default::default() }, "wifi_ssid"),
            (SettingsPatch { wifi_pass: Some("short".into()), ..Default::default() }, "wifi_pass"),
            (SettingsPatch { mqtt_host: Some("bad host".into()), ..Default::default() }, "mqtt_host"),
            (SettingsPatch { mqtt_port: Some(0), ..Default::default() }, "mqtt_port"),
            (SettingsPatch { mqtt_client_id: Some("a\nb".into()), ..Default::default() }, "mqtt_client_id"),
        ];
        for (patch, field) in cases {
            assert_eq!(defaults().apply(&patch).unwrap_err().field, field, "{patch:?}");
        }
    }

    #[test]
    fn allows_open_network() {
        let patch = SettingsPatch { wifi_pass: Some(String::new()), ..Default::default() };
        assert!(defaults().apply(&patch).is_ok());
    }

    #[test]
    fn checks_hostnames() {
        for ok in ["mqtt-broker.local", "192.168.1.40", "a", "x1.y2.z3"] {
            assert!(validate_host(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-a.local", "a-.local", "a..b", "a_b", "a b", ".local"] {
            assert!(validate_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn patch_json_round_trips_and_rejects_unknown_fields() {
        let patch: SettingsPatch = serde_json::from_str(r#"{"mqtt_port":1884}"#).unwrap();
        assert_eq!(patch.mqtt_port, Some(1884));
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"mqtt_port":1884}"#);
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"mqtt_prot":1884}"#).is_err());
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"mqtt_port":70000}"#).is_err());
    }

    #[test]
    fn merges_newer_fields_over_older() {
        let older = SettingsPatch {
            mqtt_host: Some("a.local".into()),
            mqtt_port: Some(1884),
            ..Default::default()
        };
        let newer = SettingsPatch { mqtt_host: Some("b.local".into()), ..Default::default() };
        let merged = older.merged(&newer);
        assert_eq!(merged.mqtt_host.as_deref(), Some("b.local"));
        assert_eq!(merged.mqtt_port, Some(1884));
        assert!(SettingsPatch::default().is_empty());
        assert!(!merged.is_empty());
    }
}
