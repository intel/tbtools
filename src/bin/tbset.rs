// Write Thunderbolt/USB4 config spaces
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use std::io::{self, ErrorKind};
use std::process;
use std::time::Duration;

use clap::Parser;
use nix::unistd::Uid;

use tbtools::{
    Address, Device,
    debugfs::{self, BitFields, Name, Register},
    sideband::{self, Completion, Opcode, Sideband},
    util,
};

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "Write Thunderbolt/USB4 config spaces", long_about = None)]
struct Args {
    /// Domain number
    #[arg(short, long, default_value_t = 0)]
    domain: u8,
    /// Route string of the device
    #[arg(value_parser = util::parse_route, short, long)]
    route: u64,
    /// Adapter number if accessing adapters
    #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..64))]
    adapter: Option<u8>,
    /// Retimer index if accessing sideband registers of a retimer
    #[arg(short, long, requires = "sideband", value_parser = clap::value_parser!(u8).range(1..=6))]
    index: Option<u8>,
    /// Select path config space of an adapter
    #[arg(short, long)]
    path: bool,
    /// Select counters config space of an adapter
    #[arg(short, long)]
    counters: bool,
    /// Select sideband registers of a USB4 port or retimer
    #[arg(short, long, requires = "adapter", conflicts_with_all = ["path", "counters"])]
    sideband: bool,
    /// Wait for the port operation to complete after writing the sideband Opcode register
    #[arg(short, long, requires = "sideband")]
    wait: bool,
    /// Timeout in ms for --wait
    #[arg(short, long, requires = "wait", default_value_t = 5000)]
    timeout: u64,
    /// One or more values to write in format offset=value or name[.field]=value
    ///
    /// Sideband registers are written in the given order. Several double words can be written as
    /// Data=value,value... or a single one as Data.index=value. Opcode accepts also the name of
    /// the operation in FourCC format such as Opcode=LAST.
    values: Vec<String>,
}

/// Returns names of the read-only fields that have any bits for which `changed` returns `true`.
fn read_only_fields(reg: &impl BitFields<u32>, changed: impl Fn(u8) -> bool) -> Vec<&str> {
    reg.fields()
        .into_iter()
        .flatten()
        .filter(|f| f.access().is_some_and(|a| !a.is_writable()))
        .filter(|f| f.range().clone().any(&changed))
        .map(|f| f.name())
        .collect()
}

fn warn_read_only(name: &str, fields: &[&str]) {
    if !fields.is_empty() {
        eprintln!(
            "Warning: writing read-only fields of {name} has no effect: {}",
            fields.join(", ")
        );
    }
}

/// Returns what in changing `old` to `new` is against the USB4 spec.
fn access_problems(vendor_defined: u32, reserved_zero: u32, old: u32, new: u32) -> Vec<String> {
    let changed = old ^ new;
    let mut problems = Vec::new();

    if changed & vendor_defined != 0 {
        problems.push(format!(
            "changes vendor defined bits {:#x}",
            changed & vendor_defined
        ));
    }
    // Do not complain about the ones that the hardware has set.
    if changed & new & reserved_zero != 0 {
        problems.push(format!(
            "sets reserved bits {:#x}",
            changed & new & reserved_zero
        ));
    }

    problems
}

/// Sets value of the register or its field, and warns if the USB4 spec does not allow that.
fn set_register(
    reg: &mut Register,
    field: Option<&str>,
    value: u32,
    is_usb4: bool,
) -> io::Result<()> {
    let old = reg.value();

    match field {
        Some(field) if !reg.has_field(field) => {
            eprintln!("Warning: field name {field} not found!");
            return Ok(());
        }
        Some(field) => reg.set_field(field, value)?,
        None => reg.set_value(value),
    }

    // The access types are not valid for Thunderbolt 3 routers.
    if !is_usb4 {
        return Ok(());
    }

    let Some(name) = reg.name() else {
        return Ok(());
    };
    let new = reg.value();

    warn_read_only(
        name,
        &read_only_fields(reg, |bit| (old ^ new) >> bit & 1 != 0),
    );

    // DP_LOCAL_CAP is supposed to be copied here as is, and that can have these set.
    let reserved_zero = if name == "DP_REMOTE_CAP" {
        0
    } else {
        reg.access().reserved_zero()
    };
    for problem in access_problems(reg.access().vendor_defined(), reserved_zero, old, new) {
        eprintln!("Warning: writing {name} {problem}");
    }

    Ok(())
}

fn write_router(device: &mut Device, values: &Vec<(String, u32)>) -> io::Result<()> {
    device.read_registers()?;
    let is_usb4 = device.usb4_version().is_some();

    for value in values {
        match util::parse_hex::<u16>(&value.0) {
            Some(offset) => {
                if let Some(reg) = device.register_by_offset_mut(offset) {
                    set_register(reg, None, value.1, is_usb4)?;
                } else {
                    eprintln!("Warning: invalid offset {offset}!");
                }
            }
            None => {
                let name: Vec<_> = value.0.split('.').collect();

                if let Some(reg) = device.register_by_name_mut(name[0]) {
                    set_register(reg, name.get(1).copied(), value.1, is_usb4)?;
                } else {
                    eprintln!("Warning: register name {} not found!", name[0]);
                }
            }
        }
    }

    device.write_changed()
}

fn write_adapter(
    device: &mut Device,
    adapter: u8,
    values: &Vec<(String, u32)>,
    args: &Args,
) -> io::Result<()> {
    device.read_adapters()?;
    let is_usb4 = device.usb4_version().is_some();

    if let Some(adapter) = device.adapter_mut(adapter) {
        if args.counters {
            adapter.clear_counters()?;
        } else {
            if args.path {
                // Adapter registers are already read but read path registers now if user is
                // writing to them.
                adapter.read_paths()?;
            }

            for value in values {
                match util::parse_hex::<u16>(&value.0) {
                    Some(offset) => {
                        let reg = if args.path {
                            adapter.path_register_by_offset_mut(offset)
                        } else {
                            adapter.register_by_offset_mut(offset)
                        };

                        if let Some(reg) = reg {
                            set_register(reg, None, value.1, is_usb4)?;
                        } else {
                            eprintln!("Warning: invalid offset {offset}!");
                        }
                    }

                    None => {
                        if args.path {
                            eprintln!("Warning: path registers do not have names!");
                        } else {
                            let name: Vec<_> = value.0.split('.').collect();

                            if let Some(reg) = adapter.register_by_name_mut(name[0]) {
                                set_register(reg, name.get(1).copied(), value.1, is_usb4)?;
                            } else {
                                eprintln!("Warning: register name {} not found!", name[0]);
                            }
                        }
                    }
                }
            }
        }

        adapter.write_changed()?;
    } else {
        eprintln!("Error: adapter {adapter} not found!");
        process::exit(1);
    }

    Ok(())
}

fn parse_one_value(s: &str) -> (String, u32) {
    let values: Vec<&str> = s.split('=').collect();

    if values.len() != 2 {
        eprintln!("Error: offset=value or name=value pairs expected!");
        process::exit(1);
    }

    let value = util::parse_hex::<u32>(values[1]).unwrap_or_else(|| {
        eprintln!("Error: value needs to be numeric!");
        process::exit(1);
    });

    (String::from(values[0]), value)
}

fn invalid_input(message: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn write_sideband(adapter: u8, args: &Args) -> io::Result<()> {
    let address = if let Some(index) = args.index {
        Address::Retimer {
            domain: args.domain,
            route: args.route,
            adapter,
            index,
        }
    } else {
        Address::Adapter {
            domain: args.domain,
            route: args.route,
            adapter,
        }
    };

    let mut sideband = Sideband::new(&address)?;

    if !sideband.is_writable() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "sideband registers are not writeable, is CONFIG_USB4_DEBUGFS_WRITE=y set?",
        ));
    }

    let writes = sideband.parse_values(&args.values)?;
    let opcode = writes
        .iter()
        .rfind(|(offset, _)| *offset == sideband::OPCODE)
        .and_then(|(_, bytes)| <[u8; 4]>::try_from(bytes.as_slice()).ok())
        .map(|bytes| Opcode(u32::from_le_bytes(bytes)));

    if args.wait && opcode.is_none() {
        return Err(invalid_input(String::from(
            "--wait needs Opcode to be written",
        )));
    }

    for (offset, bytes) in &writes {
        if let Some(reg) = sideband.register_by_offset(*offset) {
            let changed = |bit: u8| {
                let byte = usize::from(bit / 8);
                bytes
                    .get(byte)
                    .is_some_and(|b| (b ^ reg.bytes()[byte]) >> (bit % 8) & 1 != 0)
            };
            warn_read_only(&reg.to_string(), &read_only_fields(reg, changed));
        }
    }

    sideband.write(&writes)?;

    if args.wait
        && let Some(opcode) = opcode
    {
        match sideband.wait(opcode, Duration::from_millis(args.timeout))? {
            Completion::Success => (),
            Completion::Failed => {
                return Err(io::Error::other(format!("operation {opcode} failed")));
            }
            Completion::NotSupported => {
                return Err(io::Error::other(format!(
                    "operation {opcode} is not supported"
                )));
            }
        }
    }

    Ok(())
}

fn write(args: &Args) -> io::Result<()> {
    if args.sideband
        && let Some(adapter) = args.adapter
    {
        return write_sideband(adapter, args);
    }

    let address = Address::Router {
        domain: args.domain,
        route: args.route,
    };
    let mut device = match tbtools::find_device(&address)? {
        Some(device) => device,
        None => {
            eprintln!("Error: No such device found!");
            process::exit(1);
        }
    };

    if !device.registers_writable() {
        eprintln!(
            "Error: Device registers are not writeable! You may need to set
CONFIG_USB4_DEBUGFS_WRITE=y in your kernel .config."
        );
        process::exit(1);
    }

    // Extract name/offset=value pairs from the arguments.
    let values: Vec<(String, u32)> = args.values.iter().map(|s| parse_one_value(s)).collect();

    if !values.is_empty() {
        if let Some(adapter) = args.adapter {
            write_adapter(&mut device, adapter, &values, args)?
        } else {
            write_router(&mut device, &values)?;
        }
    }

    Ok(())
}

fn main() {
    let args = Args::parse();

    if args.values.is_empty() {
        eprintln!("Error: Missing parameters!");
        process::exit(1);
    }

    if !Uid::current().is_root() {
        eprintln!("Error: debugfs access requires root permissions!");
        process::exit(1);
    }

    if let Err(err) = debugfs::mount() {
        eprintln!("Error: failed to mount debugfs: {err}");
        process::exit(1);
    }

    if let Err(err) = write(&args) {
        eprintln!("Error: {err}");
        if err.kind() == ErrorKind::Unsupported {
            eprintln!("Device does not support register access");
        }
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems() {
        let problems = |old, new| access_problems(0xf0, 0x0f, old, new);

        assert!(problems(0x000, 0x100).is_empty());
        assert_eq!(problems(0x30, 0x10), ["changes vendor defined bits 0x20"]);
        assert_eq!(problems(0x0, 0x3), ["sets reserved bits 0x3"]);
        assert_eq!(problems(0x1, 0x3), ["sets reserved bits 0x2"]);
        assert!(problems(0x3, 0x0).is_empty());
        assert_eq!(problems(0x0, 0x11).len(), 2);
    }
}
