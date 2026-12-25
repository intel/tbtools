// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! What the trace tells about the registers.

use super::{ControlPacket, Entry};
use crate::{
    ConfigSpace, Pdf,
    debugfs::{Adapter, Register, Type},
    usb4,
};
use nix::sys::time::TimeVal;
use std::collections::HashMap;

// Even the oldest routers have these.
const ROUTER_MIN_REGS: u16 = 5;
const ADAPTER_MIN_REGS: u16 = 8;
// Lowest bits of ROUTER_CS_1 and ADP_CS_1.
const NEXT_CAP_MASK: u32 = 0xff;
const CS_1: u16 = 1;
const CS_4: u16 = 4;
// Highest bits of ROUTER_CS_4. This is zero in Thunderbolt 3 and older routers.
const USB4_MAJOR_VERSION_SHIFT: u32 = 29;
// In the third dword of read and write packets.
const ADAPTER_MASK: u32 = 0x3f << 19;

type Router = (u32, u64);
/// Configuration space, adapter number (not in router configuration space) and address.
type Location = (u8, Option<u8>, u16);

/// Value of a register earlier in the trace.
///
/// This is not necessarily what the register had right before it was written because the hardware
/// can change it too.
#[derive(Clone, Copy, Debug)]
pub struct PreviousValue {
    value: u32,
    timestamp: TimeVal,
    written: bool,
}

impl PreviousValue {
    /// Returns the value.
    pub fn value(&self) -> u32 {
        self.value
    }

    /// Returns when the register had this value.
    pub fn timestamp(&self) -> &TimeVal {
        &self.timestamp
    }
}

/// Finds details of the registers without access to the router.
///
/// Only the registers that are always in the same place have names. These are the basic router and adapter configuration spaces, and the path configuration space.
/// Everything else depends on the router so it needs to be accessible.
///
/// Where the basic configuration space ends and what is the type of the adapter are learned from
/// the trace. Call [`update()`](Self::update) for each entry in order.
///
/// This also keeps track of the register values so that it is possible to tell what a write changes.
#[derive(Debug, Default)]
pub struct Registers {
    router_caps: HashMap<(u32, u64), u16>,
    adapter_caps: HashMap<(u32, u64, u8), u16>,
    adapter_types: HashMap<(u32, u64, u8), Type>,
    usb4: HashMap<Router, bool>,
    values: HashMap<Router, HashMap<Location, PreviousValue>>,
    writes: HashMap<(Router, u32), Vec<(Location, u32)>>,
    previous: HashMap<u16, PreviousValue>,
}

impl Registers {
    /// Learns from the entry if it has something useful.
    pub fn update(&mut self, entry: &Entry) {
        self.previous.clear();

        if entry.dropped() {
            return;
        }
        if entry.pdf() == Pdf::HotPlugEvent && entry.unplug() == Some(true) {
            self.unplug(entry);
        }
        let Some(packet) = entry.packet() else {
            return;
        };

        self.update_values(entry, &packet);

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
                if let Some(cs_4) = get(CS_4) {
                    self.usb4
                        .insert(router, cs_4 >> USB4_MAJOR_VERSION_SHIFT != 0);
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

    /// Returns value the register at `address` had before the write, if the trace has it.
    ///
    /// This is about the entry last passed to [`update()`](Self::update).
    pub fn previous(&self, address: u16) -> Option<&PreviousValue> {
        self.previous.get(&address)
    }

    fn update_values(&mut self, entry: &Entry, packet: &ControlPacket) {
        let router = (entry.domain_index(), entry.route());
        let (Some(cs), Some(header)) = (entry.cs(), entry.data().get(2)) else {
            return;
        };
        let adapter_num = match cs {
            // This is the upstream adapter in the responses.
            ConfigSpace::Router => None,
            ConfigSpace::Adapter | ConfigSpace::Path => entry.adapter_num(),
            // Writing clears the counters.
            _ => return,
        };
        let write = (
            router,
            header & !ADAPTER_MASK | adapter_num.unwrap_or(0) as u32,
        );
        let timestamp = *entry.timestamp();

        if entry.pdf() == Pdf::WriteResponse {
            let values = self.values.entry(router).or_default();
            for (location, value) in self.writes.remove(&write).unwrap_or_default() {
                values.insert(
                    location,
                    PreviousValue {
                        value,
                        timestamp,
                        written: true,
                    },
                );
            }
            return;
        }

        let (Some(address), Some(data)) = (packet.data_address(), packet.data()) else {
            return;
        };
        let start = packet.data_start().unwrap_or(0);
        let data = data.iter().enumerate().filter_map(|(i, value)| {
            let i = i as u16;
            if entry.register(start + i).is_some_and(|r| r.is_removed()) {
                return None;
            }
            Some(((cs as u8, adapter_num, address.checked_add(i)?), *value))
        });
        let values = self.values.entry(router).or_default();

        match entry.pdf() {
            Pdf::ReadResponse => {
                values.extend(data.map(|(location, value)| {
                    (
                        location,
                        PreviousValue {
                            value,
                            timestamp,
                            written: false,
                        },
                    )
                }));
            }

            Pdf::WriteRequest => {
                // The driver writes these when it finds a new router and when it resumes one. In
                // both cases the values from the past are not valid anymore.
                let enumerate = cs == ConfigSpace::Router && address <= CS_1;
                let mut pending = Vec::new();

                for (location, value) in data {
                    // Not known until there is a response.
                    if let Some(previous) = values.remove(&location)
                        && !(enumerate && previous.written)
                    {
                        self.previous.insert(location.2, previous);
                    }
                    pending.push((location, value));
                }
                if enumerate {
                    values.clear();
                }
                self.writes.insert(write, pending);
            }

            _ => (),
        }
    }

    /// Forgets values of the routers behind the adapter.
    fn unplug(&mut self, entry: &Entry) {
        self.values
            .retain(|(domain, route), _| !is_behind(entry, *domain, *route));
    }

    /// Returns address of the first capability of the adapter if the trace has it.
    pub(super) fn first_cap(&self, entry: &Entry, adapter_num: u8) -> Option<u16> {
        self.adapter_caps
            .get(&(entry.domain_index(), entry.route(), adapter_num))
            .copied()
    }

    /// Returns `true` if the router is USB4 and `false` if it is something older, or [`None`] if the
    /// trace does not have it.
    pub fn is_usb4(&self, entry: &Entry) -> Option<bool> {
        self.usb4
            .get(&(entry.domain_index(), entry.route()))
            .copied()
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

/// Returns `true` if the router is behind the adapter the hotplug event is about.
pub(super) fn is_behind(event: &Entry, domain: u32, route: u64) -> bool {
    let Some(adapter_num) = event.adapter_num() else {
        return false;
    };
    // One byte for each hop.
    let shift = event.route().checked_ilog2().map_or(0, |bit| bit / 8 + 1) * 8;
    let Some(mask) = 0xffu64
        .checked_shl(shift)
        .map(|hop| hop | ((1 << shift) - 1))
    else {
        return false;
    };
    let child = event.route() | (adapter_num as u64) << shift;

    domain == event.domain_index() && route & mask == child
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

        assert_eq!(registers.is_usb4(&read), Some(true));

        // Different router.
        let other = entry(
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=1, route=1, offset=0x1a, len=1, port=1, config=0x2, seq=0, data=[0x80000000, 0x00000001, 0x0408201a, 0x80000000]",
        );
        assert_eq!(name(&registers, &other, 0x1a), None);
        assert_eq!(registers.is_usb4(&other), None);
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

    fn read(route: u64, address: u16, value: u32) -> Entry {
        entry(&format!(
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=0, route={route:x}, offset={address:#x}, len=1, port=3, config=0x1, seq=0, data=[0x80000000, {route:#010x}, {:#010x}, {value:#010x}]",
            0x02182000 | address as u32,
        ))
    }

    fn write(route: u64, address: u16, value: u32) -> Entry {
        entry(&format!(
            "tb_tx: type=TB_CFG_PKG_WRITE, size=4, domain=0, route={route:x}, offset={address:#x}, len=1, port=3, config=0x1, seq=0, data=[0x00000000, {route:#010x}, {:#010x}, {value:#010x}]",
            0x02182000 | address as u32,
        ))
    }

    fn written(route: u64, address: u16) -> Entry {
        entry(&format!(
            "tb_rx: type=TB_CFG_PKG_WRITE, dropped=0, size=3, domain=0, route={route:x}, offset={address:#x}, len=1, port=3, config=0x1, seq=0, data=[0x80000000, {route:#010x}, {:#010x}]",
            0x02182000 | address as u32,
        ))
    }

    fn unplug(route: u64, adapter_num: u8) -> Entry {
        entry(&format!(
            "tb_event: type=TB_CFG_PKG_EVENT, size=3, domain=0, route={route:x}, port={adapter_num}, unplug=1, data=[0x80000000, {route:#010x}, {:#010x}]",
            0x80000000 | adapter_num as u32,
        ))
    }

    /// Returns the value before the last entry.
    fn previous(entries: &[Entry], address: u16) -> Option<u32> {
        let mut registers = Registers::default();
        entries.iter().for_each(|entry| registers.update(entry));
        registers.previous(address).map(PreviousValue::value)
    }

    #[test]
    fn previous_values() {
        let entries = [
            read(1, 0x37, 1),
            write(1, 0x37, 2),
            written(1, 0x37),
            write(1, 0x37, 3),
            // No response to the previous one so it is not known if it was written.
            write(1, 0x37, 4),
        ];
        assert_eq!(previous(&entries[..1], 0x37), None);
        assert_eq!(previous(&entries[..2], 0x37), Some(1));
        assert_eq!(previous(&entries[..2], 0x38), None);
        assert_eq!(previous(&entries[..3], 0x37), None);
        assert_eq!(previous(&entries[..4], 0x37), Some(2));
        assert_eq!(previous(&entries, 0x37), None);

        // Different router, and different register.
        assert_eq!(previous(&[read(3, 0x37, 1), write(1, 0x37, 2)], 0x37), None);
        assert_eq!(previous(&[read(1, 0x36, 1), write(1, 0x37, 2)], 0x37), None);
    }

    #[test]
    fn previous_values_unplug() {
        let after = |unplug: Entry, route| {
            previous(&[read(route, 0x37, 1), unplug, write(route, 0x37, 2)], 0x37)
        };

        assert_eq!(after(unplug(0, 1), 0), Some(1));
        assert_eq!(after(unplug(0, 1), 1), None);
        assert_eq!(after(unplug(0, 1), 0x301), None);
        assert_eq!(after(unplug(0, 3), 0x301), Some(1));
        assert_eq!(after(unplug(1, 3), 1), Some(1));
        assert_eq!(after(unplug(1, 3), 0x301), None);
        assert_eq!(after(unplug(1, 3), 0x501), Some(1));
    }

    #[test]
    fn previous_values_enumerate() {
        let router = |function: &str, dropped: &str, value: u32| {
            entry(&format!(
                "{function}: type=TB_CFG_PKG_WRITE,{dropped} size=4, domain=0, route=1, offset=0x1, len=1, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000001, 0x04002001, {value:#010x}]"
            ))
        };
        let read_router = entry(
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=0, route=1, offset=0x1, len=1, port=1, config=0x2, seq=0, data=[0x80000000, 0x00000001, 0x04082001, 0x00000005]",
        );
        let written_router = entry(
            "tb_rx: type=TB_CFG_PKG_WRITE, dropped=0, size=3, domain=0, route=1, offset=0x1, len=1, port=1, config=0x2, seq=0, data=[0x80000000, 0x00000001, 0x04082001]",
        );
        let entries = [
            read(1, 0x37, 1),
            read_router,
            router("tb_tx", "", 6),
            written_router,
            router("tb_tx", "", 6),
        ];
        assert_eq!(previous(&entries[..3], 1), Some(5));
        // The router was reset or in sleep in the middle.
        assert_eq!(previous(&entries, 1), None);

        let mut registers = Registers::default();
        entries.iter().for_each(|entry| registers.update(entry));
        registers.update(&write(1, 0x37, 2));
        assert!(registers.previous(0x37).is_none());
    }
}
