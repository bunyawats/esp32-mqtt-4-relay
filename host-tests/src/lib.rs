//! Pulls firmware modules in by path, so their `#[cfg(test)]` tests run on the host.
//! Only modules with no ESP-IDF imports can be included here.
#![allow(dead_code)]

#[path = "../../src/settings.rs"]
mod settings;

#[path = "../../src/protocol.rs"]
mod protocol;
