// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Helpers for showing devices as a tree.

use crate::{Device, Kind, usb4};
use std::collections::HashSet;

/// Domain number and the hops to the device. Devices are sorted right after their parent by this.
///
/// The first hop is from the domain to the host router so it is the same for everything else than
/// the domain itself. For the rest each hop is the adapter number and position on the link behind
/// it. Services do not have adapter number so it is `0` for them.
pub type Path = (u32, [(u8, u8); 9]);

// Position of the device itself. Makes the retimers to come before the device behind them.
const DEVICE: u8 = u8::MAX;
const HOST_ROUTER: (u8, u8) = (0, DEVICE);
const NO_HOP: (u8, u8) = (0, 0);

/// Knows where the devices are in the tree.
pub struct Tree {
    // Domain and route of everything that is behind a link.
    linked: HashSet<(u32, u64)>,
}

impl Tree {
    /// Creates a tree from all the devices that are going to be shown.
    pub fn new<'a>(devices: impl IntoIterator<Item = &'a Device>) -> Self {
        Self {
            linked: devices
                .into_iter()
                .filter(|d| d.is_router() || d.is_xdomain())
                .map(|d| (d.domain_index(), d.route()))
                .collect(),
        }
    }

    /// Returns path of the device in the tree.
    ///
    /// Retimers are on the link, so they are at the same level as the device behind it. This
    /// includes the ones that are accessed through the upstream port of that device.
    pub fn path(&self, device: &Device) -> Path {
        if device.is_domain() {
            return (device.domain_index(), [NO_HOP; 9]);
        }

        let mut hops = router_hops(device.route());
        let depth = device.depth() as usize + 1;

        match device.kind() {
            // The index starts from the port so here the last one is the closest to the parent.
            Kind::Retimer if self.is_upstream_retimer(device) => {
                hops[depth - 1].1 = DEVICE - 1 - device.index();
            }
            Kind::Retimer if depth < hops.len() => {
                hops[depth] = (device.adapter_num(), device.index());
            }
            // The index starts from 0 so make it different from NO_HOP.
            Kind::Service if depth < hops.len() => {
                hops[depth] = (0, device.index().saturating_add(1));
            }
            _ => (),
        }

        (device.domain_index(), hops)
    }

    // There is a device behind a downstream port if it has retimers.
    fn is_upstream_retimer(&self, retimer: &Device) -> bool {
        if retimer.route() == 0 {
            return false;
        }
        let port = u64::from(retimer.adapter_num()) << (retimer.depth() * usb4::ROUTE_SHIFT);
        !self
            .linked
            .contains(&(retimer.domain_index(), retimer.route() | port))
    }
}

fn router_hops(route: u64) -> [(u8, u8); 9] {
    let depth = (u64::BITS - route.leading_zeros()).div_ceil(usb4::ROUTE_SHIFT) as usize;
    let mut hops = [NO_HOP; 9];

    hops[0] = HOST_ROUTER;
    // The adapter closest to the host router is in the lowest byte.
    for (hop, adapter) in hops[1..=depth].iter_mut().zip(route.to_le_bytes()) {
        *hop = (adapter, DEVICE);
    }

    hops
}

/// Returns level of the device in the tree. Domains are at level `0`.
pub fn level(path: &Path) -> usize {
    path.1.iter().take_while(|hop| **hop != NO_HOP).count()
}

/// Returns lines connecting the device to its parent. The `paths` need to be sorted.
pub fn lines(paths: &[Path], index: usize) -> String {
    let (domain, hops) = paths[index];
    let depth = level(&paths[index]);

    (0..depth)
        .map(|level| {
            // If there are more devices below the same parent.
            let more = paths[index + 1..].iter().any(|(d, h)| {
                *d == domain && h[..level] == hops[..level] && h[level] != hops[level]
            });

            match (level == depth - 1, more) {
                (true, true) => "├─ ",
                (true, false) => "└─ ",
                (false, true) => "│  ",
                (false, false) => "   ",
            }
        })
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn tree_lines() {
        const R: u8 = DEVICE;
        const H: (u8, u8) = HOST_ROUTER;

        let paths = [
            (0, &[][..]),
            (0, &[H]),
            (0, &[H, (1, 1)]),
            (0, &[H, (1, 2)]),
            // Upstream port retimers with index 2 and 1.
            (0, &[H, (1, R - 3)]),
            (0, &[H, (1, R - 2)]),
            (0, &[H, (1, R)]),
            (0, &[H, (1, R), (3, R)]),
            (0, &[H, (1, R), (3, R), (5, R)]),
            (0, &[H, (1, R), (5, R)]),
            (0, &[H, (3, R)]),
            (0, &[H, (3, R), (0, 1)]),
            (0, &[H, (3, R), (0, 2)]),
            (1, &[]),
            (1, &[H]),
            (1, &[H, (1, R)]),
        ]
        .map(|(domain, path): (u32, &[(u8, u8)])| {
            let mut hops = [NO_HOP; 9];
            hops[..path.len()].copy_from_slice(path);
            (domain, hops)
        });
        let all: Vec<_> = (0..paths.len()).map(|i| lines(&paths, i)).collect();

        assert_eq!(
            all,
            [
                "",
                "└─ ",
                "   ├─ ",
                "   ├─ ",
                "   ├─ ",
                "   ├─ ",
                "   ├─ ",
                "   │  ├─ ",
                "   │  │  └─ ",
                "   │  └─ ",
                "   └─ ",
                "      ├─ ",
                "      └─ ",
                "",
                "└─ ",
                "   └─ ",
            ]
        );
        assert!(paths.is_sorted());
    }
}
