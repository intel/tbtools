// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Details of the trace entries from the running system.

use super::{Entry, RecordedRegister, Registers};
use crate::{
    ConfigSpace, Device, Pdf,
    debugfs::{AccessMask, BitField, BitFields, Name, Register, Type},
};
use std::io;

/// Finds the router this entry is about and makes sure its registers are read.
pub fn find_device<'a>(devices: &'a mut [Device], entry: &Entry) -> io::Result<Option<&'a Device>> {
    let Some(device) = devices
        .iter_mut()
        .find(|d| d.domain_index() == entry.domain_index() && d.route() == entry.route())
    else {
        return Ok(None);
    };

    // These have only what was saved.
    if device.is_saved() {
        return Ok(Some(device));
    }

    device.read_registers_cached()?;
    device.read_adapters_cached()?;
    if let Some(adapters) = device.adapters_mut() {
        for adapter in adapters {
            let _ = adapter.read_paths_cached();
        }
    }

    Ok(Some(device))
}

fn live_register(
    entry: &Entry,
    device: Option<&Device>,
    data_address: u16,
    data: u32,
) -> Option<Register> {
    if let Some(device) = device {
        // Use the register metadata to print the details if it is available.
        if let Some(register) = match entry.cs() {
            Some(ConfigSpace::Adapter) => {
                if let Some(adapter_num) = entry.adapter_num() {
                    if let Some(adapter) = device.adapter(adapter_num) {
                        adapter.register_by_offset(data_address)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Some(ConfigSpace::Path) => {
                if let Some(adapter_num) = entry.adapter_num() {
                    if let Some(adapter) = device.adapter(adapter_num) {
                        adapter.path_register_by_offset(data_address)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Some(ConfigSpace::Router) => device.register_by_offset(data_address),
            _ => None,
        } {
            // Clone it so that we can fill in the value and use the field metadata too
            // without changing the actual contents.
            let mut register = register.clone();
            register.set_value(data);

            return Some(register);
        }
    }

    None
}

/// Register from the live system or from the text output of this same tool.
pub enum RegisterInfo<'a> {
    /// Read from the router.
    Live(Box<Register>),
    /// Taken from the text output.
    Recorded(&'a RecordedRegister),
}

impl Name for RegisterInfo<'_> {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Live(register) => register.name(),
            Self::Recorded(register) => register.name(),
        }
    }
}

impl BitFields<u32> for RegisterInfo<'_> {
    fn fields(&self) -> Option<&Vec<BitField>> {
        match self {
            Self::Live(register) => register.fields(),
            Self::Recorded(register) => register.fields(),
        }
    }

    fn field_value(&self, field: &BitField) -> u32 {
        match self {
            Self::Live(register) => register.field_value(field),
            Self::Recorded(register) => register.field_value(field),
        }
    }
}

/// Returns details of the register at `data_address`, or [`None`] if they are not known.
///
/// `offset` is where the register is in the packet and `data` is its value.
pub fn register_info<'a>(
    entry: &'a Entry,
    device: Option<&Device>,
    registers: &Registers,
    offset: u16,
    data_address: u16,
    data: u32,
) -> Option<RegisterInfo<'a>> {
    if let Some(register) = entry.register(offset)
        && register.name().is_some()
    {
        return Some(RegisterInfo::Recorded(register));
    }
    live_register(entry, device, data_address, data)
        // The router may be gone already, or this is not the same system.
        .or_else(|| registers.register(entry, data_address, data))
        .map(|r| RegisterInfo::Live(Box::new(r)))
}

/// Returns `true` if the router is USB4 and `false` if it is something older, or [`None`] if it is
/// not known.
pub fn is_usb4(entry: &Entry, device: Option<&Device>, registers: &Registers) -> Option<bool> {
    registers
        .is_usb4(entry)
        .or_else(|| device.map(|d| d.usb4_version().is_some()))
}

/// Returns how the bits of the register can be accessed.
///
/// This is empty if it is not known.
pub fn register_access(
    entry: &Entry,
    device: Option<&Device>,
    registers: &Registers,
    register: &RegisterInfo,
) -> AccessMask {
    // Some of the registers are different in the older routers.
    if is_usb4(entry, device, registers) == Some(false) {
        return AccessMask::default();
    }

    match register {
        RegisterInfo::Live(register) => register.access(),
        RegisterInfo::Recorded(register) => {
            let space = match entry.cs() {
                Some(ConfigSpace::Router) => "router",
                Some(ConfigSpace::Adapter) => "adapter",
                Some(ConfigSpace::Path) => "path",
                _ => return AccessMask::default(),
            };
            let Some(name) = register.name() else {
                return AccessMask::default();
            };
            AccessMask::with_name(space, name, entry.adapter_type().map(Type::from))
        }
    }
}

/// Returns what is wrong if this is a write that the USB4 spec does not allow.
///
/// Vendor defined bits must be written back as they were and some of the reserved bits must be zero.
/// Only checked if the router is known to be USB4. Call [`Registers::update()`] first.
pub fn access_problem(
    entry: &Entry,
    device: Option<&Device>,
    registers: &Registers,
) -> Option<String> {
    if entry.pdf() != Pdf::WriteRequest || is_usb4(entry, device, registers) != Some(true) {
        return None;
    }

    let packet = entry.packet()?;
    let start = packet.data_start()?;
    let address = packet.data_address()?;

    let problems: Vec<_> = (0..)
        .zip(packet.data()?)
        .filter_map(|(i, value)| {
            let address = address.checked_add(i)?;
            let register = register_info(entry, device, registers, start + i, address, *value)?;
            let access = register_access(entry, device, registers, &register);
            let name = register.name()?;

            let mask = access.vendor_defined();
            if let Some(previous) = registers.previous(address).map(|p| p.value() & mask)
                && previous != value & mask
            {
                return Some(format!(
                    "Changes vendor defined bits of {name} from {previous:#x} to {:#x}",
                    value & mask
                ));
            }

            // The driver is supposed to copy DP_LOCAL_CAP here as is, and that can have these set.
            if name == "DP_REMOTE_CAP" {
                return None;
            }
            let reserved = value & access.reserved_zero();
            (reserved != 0).then(|| format!("Sets reserved bits {reserved:#x} of {name}"))
        })
        .collect();

    (!problems.is_empty()).then(|| problems.join(", "))
}

/// Returns type of the adapter `adapter_num` if it is known.
pub fn adapter_type(
    entry: &Entry,
    device: Option<&Device>,
    registers: &Registers,
    adapter_num: u8,
) -> Option<String> {
    if let Some(adapter_type) = entry.adapter_type() {
        return Some(adapter_type.to_string());
    }
    device
        .and_then(|device| device.adapter(adapter_num))
        .map(|adapter| adapter.kind())
        .or_else(|| registers.adapter_type(entry, adapter_num))
        .map(|kind| kind.to_string())
}
