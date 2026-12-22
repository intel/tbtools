// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Register details without access to the router.

use super::Entry;
use crate::{
    ConfigSpace,
    debugfs::{Adapter, Register, Type},
    usb4,
};
use std::collections::HashMap;

// Even the oldest routers have these.
const ROUTER_MIN_REGS: u16 = 5;
const ADAPTER_MIN_REGS: u16 = 8;
// Lowest bits of ROUTER_CS_1 and ADP_CS_1.
const NEXT_CAP_MASK: u32 = 0xff;
const CS_1: u16 = 1;

/// Finds details of the registers that are always in the same place.
///
/// These are the basic router and adapter configuration spaces, and the path configuration space.
/// Everything else depends on the router so it needs to be accessible.
///
/// Where the basic configuration space ends and what is the type of the adapter are learned from
/// the trace. Call [`update()`](Self::update) for each entry in order.
#[derive(Debug, Default)]
pub struct Registers {
    router_caps: HashMap<(u32, u64), u16>,
    adapter_caps: HashMap<(u32, u64, u8), u16>,
    adapter_types: HashMap<(u32, u64, u8), Type>,
}

impl Registers {
    /// Learns from the entry if it has something useful.
    pub fn update(&mut self, entry: &Entry) {
        if entry.dropped() {
            return;
        }
        let Some(packet) = entry.packet() else {
            return;
        };
        let (Some(cs), Some(address), Some(data)) =
            (entry.cs(), packet.data_address(), packet.data())
        else {
            return;
        };
        let start = packet.data_start().unwrap_or(0);
        let removed = |i: u16| entry.register(start + i).is_some_and(|r| r.is_removed());
        let get = |offset: u16| {
            let i = offset.checked_sub(address)?;
            data.get(i as usize).copied().filter(|_| !removed(i))
        };
        let router = (entry.domain_index(), entry.route());

        match (cs, entry.adapter_num()) {
            (ConfigSpace::Router, _) => {
                if let Some(cs_1) = get(CS_1) {
                    self.router_caps
                        .insert(router, (cs_1 & NEXT_CAP_MASK) as u16);
                }
            }
            (ConfigSpace::Adapter, Some(adapter_num)) => {
                let adapter = (router.0, router.1, adapter_num);
                if let Some(cs_1) = get(CS_1) {
                    self.adapter_caps
                        .insert(adapter, (cs_1 & NEXT_CAP_MASK) as u16);
                }
                if let Some(cs_2) = get(usb4::ADP_CS_2 as u16) {
                    self.adapter_types
                        .insert(adapter, Adapter::kind_from_cs_2(cs_2));
                }
            }
            _ => (),
        }
    }

    /// Returns type of the adapter if the trace has it.
    pub fn adapter_type(&self, entry: &Entry, adapter_num: u8) -> Option<Type> {
        self.adapter_types
            .get(&(entry.domain_index(), entry.route(), adapter_num))
            .copied()
            .filter(|kind| *kind != Type::Unknown)
    }

    /// Returns register at `address` with given value, or [`None`] if it cannot be known for sure.
    pub fn register(&self, entry: &Entry, address: u16, value: u32) -> Option<Register> {
        let cs = entry.cs()?;
        let router = (entry.domain_index(), entry.route());
        let mut kind = None;

        match cs {
            ConfigSpace::Router => {
                let end = self.router_caps.get(&router).copied();
                if address >= basic_end(end, ROUTER_MIN_REGS) {
                    return None;
                }
            }
            ConfigSpace::Adapter => {
                let adapter = (router.0, router.1, entry.adapter_num()?);
                let end = self.adapter_caps.get(&adapter).copied();
                if address >= basic_end(end, ADAPTER_MIN_REGS) {
                    return None;
                }
            }
            ConfigSpace::Path => kind = Some(self.adapter_type(entry, entry.adapter_num()?)?),
            _ => return None,
        }

        Register::basic(cs, kind, address, value)
    }
}

/// The capabilities start right after the basic registers. Zero means there are none in which case
/// the size is not known either.
fn basic_end(first_cap: Option<u16>, min: u16) -> u16 {
    first_cap.unwrap_or(0).max(min)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::debugfs::{BitFields, Name};

    fn entry(line: &str) -> Entry {
        Entry::parse(&format!(
            "     kworker/0:1-10      [000] .....    59.259648: {line}"
        ))
        .unwrap()
    }

    fn name(registers: &Registers, entry: &Entry, address: u16) -> Option<String> {
        registers
            .register(entry, address, 0)
            .and_then(|r| r.name().map(String::from))
    }

    #[test]
    fn router() {
        let mut registers = Registers::default();
        let read = entry(
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=0, route=1, offset=0x1a, len=1, port=1, config=0x2, seq=0, data=[0x80000000, 0x00000001, 0x0408201a, 0x80000000]",
        );
        registers.update(&read);
        assert_eq!(name(&registers, &read, 4).unwrap(), "ROUTER_CS_4");
        // Can be a capability in older routers.
        assert_eq!(name(&registers, &read, 0x1a), None);

        registers.update(&entry(
            "tb_tx: type=TB_CFG_PKG_WRITE, size=7, domain=0, route=1, offset=0x1, len=4, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000001, 0x04008001, 0x1003471b, 0x00000000, 0x80000000, 0x2000100a]",
        ));
        assert_eq!(name(&registers, &read, 0x1a).unwrap(), "ROUTER_CS_26");
        assert_eq!(name(&registers, &read, 0x1b), None);
        let register = registers.register(&read, 0x1a, 0x80000000).unwrap();
        assert_eq!(register.value(), 0x80000000);
        assert!(register.fields().is_some_and(|f| !f.is_empty()));
        assert!(!register.is_changed());

        // Different router.
        let other = entry(
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=1, route=1, offset=0x1a, len=1, port=1, config=0x2, seq=0, data=[0x80000000, 0x00000001, 0x0408201a, 0x80000000]",
        );
        assert_eq!(name(&registers, &other, 0x1a), None);
    }

    #[test]
    fn path() {
        let mut registers = Registers::default();
        let path = entry(
            "tb_tx: type=TB_CFG_PKG_WRITE, size=5, domain=0, route=0, offset=0x10, len=2, port=9, config=0x0, seq=0, data=[0x00000000, 0x00000000, 0x00484010, 0x00000000, 0x00000000]",
        );
        // Layout depends on the adapter type.
        assert_eq!(name(&registers, &path, 0x10), None);
        // Start from ADP_CS_1.
        registers.update(&entry(
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=5, domain=0, route=0, offset=0x1, len=2, port=9, config=0x1, seq=0, data=[0x80000000, 0x00000000, 0x02484001, 0x00000039, 0x00100101]",
        ));
        assert_eq!(registers.adapter_type(&path, 9), Some(Type::PcieDown));
        assert_eq!(name(&registers, &path, 0x10).unwrap(), "PATH_CS_0");
        assert_eq!(name(&registers, &path, 0x11).unwrap(), "PATH_CS_1");
    }
}
