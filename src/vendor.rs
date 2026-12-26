// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

//! Names of the vendors that have USB-IF assigned vendor ID.
//!
//! USB4 routers and retimers use these IDs in their registers, and in the `idVendor` field of the
//! DROM product descriptor. The vendor IDs in the header of Thunderbolt 3 DROM, and the ones of
//! XDomains are not assigned by the USB-IF so they should not be used with this.

use crate::debugfs::DATA_DIR;
use std::{collections::HashMap, sync::LazyLock};

// The full list is optional, see scripts/usb-if-vendors.py.
const FILES: &[&str] = &["usb-if-vendors.json", "vendors.json"];

static VENDORS: LazyLock<HashMap<u16, String>> = LazyLock::new(|| {
    FILES
        .iter()
        .filter_map(|name| DATA_DIR.get_file(name))
        .flat_map(|f| parse(f.contents_utf8().unwrap_or_default()))
        .collect()
});

fn parse(contents: &str) -> Vec<(u16, String)> {
    serde_json::from_str::<HashMap<String, String>>(contents)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, name)| Some((u16::from_str_radix(&id, 16).ok()?, name)))
        .collect()
}

/// Returns name of the vendor with USB-IF assigned `id` if it is known.
pub fn name(id: u16) -> Option<&'static str> {
    VENDORS.get(&id).map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name(0x8087), Some("Intel"));
        assert_eq!(name(0x05ac), Some("Apple"));
        assert_eq!(name(0xffff), None);
    }

    #[test]
    fn all_entries_are_valid() {
        let contents = DATA_DIR
            .get_file("vendors.json")
            .unwrap()
            .contents_utf8()
            .unwrap();
        let entries: HashMap<String, String> = serde_json::from_str(contents).unwrap();

        assert_eq!(parse(contents).len(), entries.len());
    }
}
