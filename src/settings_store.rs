//! Loads and saves the settings overrides in NVS (namespace `relaycfg`). The stored value is a
//! `SettingsPatch` as JSON; the format version is part of the key name, so an incompatible
//! change can use a new key and ignore the old one.

use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};

use crate::settings::{Settings, SettingsPatch};

const NAMESPACE: &str = "relaycfg";
const KEY: &str = "settings_v1";
/// NVS strings can be up to ~4000 bytes; a patch is a few hundred at most.
const MAX_JSON: usize = 1024;

/// Where the running settings came from, for logs and the BLE `info` characteristic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Only the cfg.toml defaults.
    Defaults,
    /// cfg.toml defaults with saved overrides on top.
    Saved,
}

pub struct SettingsStore {
    nvs: EspNvs<NvsDefault>,
}

impl SettingsStore {
    pub fn open(partition: EspDefaultNvsPartition) -> anyhow::Result<Self> {
        Ok(Self {
            nvs: EspNvs::new(partition, NAMESPACE, true)?,
        })
    }

    /// The saved overrides, or an empty patch if there are none. A value that can't be read or
    /// parsed is logged and treated as absent, so a bad save can never stop the board booting.
    pub fn load_patch(&self) -> SettingsPatch {
        let mut buf = [0u8; MAX_JSON];
        match self.nvs.get_str(KEY, &mut buf) {
            Ok(None) => SettingsPatch::default(),
            Ok(Some(json)) => serde_json::from_str(json).unwrap_or_else(|e| {
                log::warn!("Ignoring saved settings that don't parse: {e}");
                SettingsPatch::default()
            }),
            Err(e) => {
                log::warn!("Ignoring saved settings that can't be read: {e:?}");
                SettingsPatch::default()
            }
        }
    }

    /// The settings to run with: `defaults` with any valid saved overrides on top.
    pub fn load(&self, defaults: &Settings) -> (Settings, Source) {
        let patch = self.load_patch();
        if patch.is_empty() {
            return (defaults.clone(), Source::Defaults);
        }
        match defaults.apply(&patch) {
            Ok(settings) => (settings, Source::Saved),
            Err(e) => {
                log::warn!("Ignoring saved settings: {e}");
                (defaults.clone(), Source::Defaults)
            }
        }
    }

    /// Validates `patch` against `defaults` plus what's already saved, then saves the merged
    /// overrides. Nothing is written if the result is invalid. Used by the BLE configuration
    /// window (docs/ble-config.md, step 3).
    #[allow(dead_code)]
    pub fn save(&self, defaults: &Settings, patch: &SettingsPatch) -> anyhow::Result<Settings> {
        let merged = self.load_patch().merged(patch);
        let settings = defaults.apply(&merged)?;
        self.nvs.set_str(KEY, &serde_json::to_string(&merged)?)?;
        Ok(settings)
    }

    /// Deletes the saved overrides, going back to the cfg.toml defaults.
    #[allow(dead_code)]
    pub fn clear(&self) -> anyhow::Result<()> {
        self.nvs.remove(KEY)?;
        Ok(())
    }
}
