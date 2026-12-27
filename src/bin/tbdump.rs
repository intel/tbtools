// Dump Thunderbolt/USB4 config spaces
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::Parser;
use nix::unistd::Uid;
use nu_ansi_term::Color::{Cyan, Green, Red, White, Yellow};
use std::{
    fs::File,
    io::{self, ErrorKind, IsTerminal},
    path::{Path, PathBuf},
    process,
};

use tbtools::{
    self, Address, Device, Version,
    debugfs::{self, BitField, BitFields, Credits, Name, Register},
    drom::{Drom, DromEntry, RankType, SingleDataPathPreference, TmuMode, TmuRate},
    sideband::Sideband,
    state::{CaptureOptions, State},
    trace, usb4, util, vendor,
};

#[derive(Parser, Debug)]
#[command(about = "Dump Thunderbolt/USB4 config spaces", long_about = None)]
struct Args {
    /// Domain number
    #[arg(short, long, default_value_t = 0)]
    domain: u8,
    /// Route string of the device
    #[arg(value_parser = util::parse_route, short, long, required = true)]
    route: Option<u64>,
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
    /// Show how the kernel has divided credits of a lane adapter
    #[arg(long, requires = "adapter", conflicts_with_all = ["path", "counters", "sideband", "cap",
          "drom", "nregs", "offset"])]
    credits: bool,
    /// Select sideband registers of a USB4 port or retimer, or include all of them with --export
    #[arg(short, long, requires = "adapter", conflicts_with_all = ["path", "counters", "cap", "drom"])]
    sideband: bool,
    /// Verbose output (use multiple times to get more detailed output)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Dump starting from specific capability only (OFFSET and NREGS are relative)
    #[arg(short = 'C', long, group = "cap")]
    cap_id: Option<u16>,
    /// Dump starting from specific VSEC capability only (OFFSET and NREGS are relative)
    #[arg(short = 'V', long, group = "cap")]
    vs_cap_id: Option<u16>,
    /// Dump router DROM instead of registers
    #[arg(short = 'R', long)]
    drom: bool,
    /// Save everything that can be read from all devices to FILE, or standard output if it is "-"
    #[arg(long, value_name = "FILE", conflicts_with_all = ["domain", "route", "adapter",
          "index", "path", "counters", "credits", "verbose", "cap", "drom", "input", "nregs", "offset"])]
    export: Option<PathBuf>,
    /// Include the trace buffer with --export
    #[arg(long, requires = "export", conflicts_with_all = ["route", "input"])]
    trace: bool,
    /// Include the kernel log with --export
    #[arg(long, requires = "export", conflicts_with_all = ["route", "input"])]
    dmesg: bool,
    /// Include everything with --export, the same as --sideband --trace --dmesg
    #[arg(long, requires = "export", conflicts_with_all = ["route", "input"])]
    all: bool,
    /// Read from file saved with --export instead of this system
    #[arg(short = 'I', long, value_name = "FILE")]
    input: Option<PathBuf>,
    /// Number of double words to read
    #[arg(short = 'N', long)]
    nregs: Option<usize>,
    /// Double word offset (sideband register number with --sideband) or name of a register
    offset: Option<String>,
}

fn offset(regs: &[Register], args: &Args) -> u16 {
    if let Some(offset) = &args.offset {
        match util::parse_number(offset) {
            Some(offset) => offset,
            None => {
                // It is name, so lookup for a register with matching name and return its offset.
                // Otherwise bail out, no such register found.
                regs.iter()
                    .find(|r| {
                        r.name()
                            .is_some_and(|n| n.to_lowercase() == offset.to_lowercase())
                    })
                    .map(|r| r.offset())
                    .unwrap_or_else(|| {
                        eprintln!("Error: Valid register name expected!");
                        process::exit(1);
                    })
            }
        }
    } else {
        0
    }
}

fn dump_value(value: u32, ascii: &[u8], args: &Args) {
    print!("0x{value:08x}");

    if args.verbose > 1 {
        print!(" 0b{:08b}", (value >> 24) & 0xff);
        print!(" {:08b}", (value >> 16) & 0xff);
        print!(" {:08b}", (value >> 8) & 0xff);
        print!(" {:08b} ", value & 0xff);

        print!("{}", util::bytes_to_ascii(ascii));
    }
}

fn color_field_value(value: &str) -> String {
    if io::stdout().is_terminal() {
        Cyan.paint(format!("{value:>10}")).to_string()
    } else {
        format!("{value:>10}")
    }
}

fn color_field_value_name(name: &str) -> String {
    if io::stdout().is_terminal() {
        Cyan.bold().paint(name).to_string()
    } else {
        name.to_string()
    }
}

fn color_field_short_name(short_name: &str) -> String {
    if io::stdout().is_terminal() {
        Yellow.bold().paint(short_name).to_string()
    } else {
        String::from(short_name)
    }
}

fn color_goodbad(yesno: bool) -> String {
    if io::stdout().is_terminal() {
        if yesno {
            Green.bold().paint("✔").to_string()
        } else {
            Red.bold().paint("✘").to_string()
        }
    } else if yesno {
        String::from("✔")
    } else {
        String::from("✘")
    }
}

fn color_bool(val: bool) -> String {
    (match val {
        true => {
            if io::stdout().is_terminal() {
                Green.paint("Yes").to_string()
            } else {
                "Yes".to_string()
            }
        }
        false => String::from("No"),
    })
    .to_string()
}

fn color_value(value: &str) -> String {
    if io::stdout().is_terminal() {
        Cyan.paint(value.to_string()).to_string()
    } else {
        value.to_string()
    }
}

fn color_adapter_num(adapter_num: u8) -> String {
    if io::stdout().is_terminal() {
        White.bold().paint(format!("{adapter_num}")).to_string()
    } else {
        format!("{adapter_num}").to_string()
    }
}

fn dump_field(field: &BitField, v: u32) {
    let value = color_field_value(&format!("{v:#x}"));
    let value_name = if let Some(value_name) = field.value_name(v) {
        format!(" → {}", color_field_value_name(value_name))
    } else {
        String::from("")
    };
    let short_name = if let Some(short_name) = field.short_name() {
        format!(" ({})", color_field_short_name(short_name))
    } else {
        String::from("")
    };
    println!(
        "  [{:>02}:{:>02}] {} {}{}{}",
        field.range().start(),
        field.range().end(),
        value,
        field.name(),
        short_name,
        value_name,
    );
}

fn dump_regs(regs: &Vec<Register>, args: &Args) {
    let offset = offset(regs, args);
    let mut i = 0;

    for reg in regs {
        if let Some(cap_id) = args.cap_id {
            if reg.cap_id() != cap_id {
                continue;
            }

            // Offset and nregs are now relative to the cap_id.
            if reg.relative_offset() < offset {
                continue;
            }
        } else if let Some(vs_cap_id) = args.vs_cap_id {
            if reg.cap_id() != usb4::CAP_ID_VSEC || vs_cap_id != reg.vs_cap_id() {
                continue;
            }

            // Offset and nregs are now relative to the vs_cap_id.
            if reg.relative_offset() < offset {
                continue;
            }
        } else if reg.offset() < offset {
            continue;
        }

        if let Some(nregs) = args.nregs {
            if i >= nregs {
                return;
            }
            i += 1;
        }

        if args.verbose > 0 {
            print!("0x{:04x} ", reg.offset());
        }

        let value = reg.value();
        dump_value(value, &value.to_be_bytes(), args);

        if args.verbose > 0
            && let Some(name) = reg.name()
        {
            print!(" {name:<15}");
        }

        println!();

        if args.verbose > 1
            && let Some(fields) = reg.fields()
        {
            for field in fields {
                dump_field(field, reg.field_value(field));
            }
        }
    }
}

fn dump_bytes(bytes: &[u8], offset: usize, args: &Args) {
    let mut offset = offset;

    for chunks in bytes.chunks(8) {
        if args.verbose > 0 {
            print!("0x{offset:04x} ");
        }

        for byte in chunks {
            print!("0x{byte:02x} ");
        }

        if args.verbose > 0 {
            let indent = 8 * (4 + 1) - chunks.len() * 4;
            print!("{:>1$}", util::bytes_to_ascii(chunks), indent);
        }

        println!();
        offset += chunks.len();
    }
}

fn dump_drom(drom: &Drom, args: &Args) {
    if args.verbose < 2 {
        dump_bytes(drom.bytes(), 0, args);
        return;
    }

    dump_bytes(drom.header(), 0, args);

    if drom.is_tb3_compatible() {
        println!(
            "  CRC8: {} {}",
            color_value(&format!("{:#x}", drom.crc8().unwrap())),
            color_goodbad(drom.is_crc8_valid()),
        );
        println!(
            "  UUID: {}",
            color_value(&format!("{:#x}", drom.uuid().unwrap()))
        );
    }

    println!(
        "  CRC32: {} {}",
        color_value(&format!("{:#x}", drom.crc32())),
        color_goodbad(drom.is_crc32_valid()),
    );
    println!(
        "  Version: {} ({})",
        color_value(&format!("{}", drom.version())),
        if drom.is_tb3_compatible() {
            "Thunderbolt 3 Compatible"
        } else {
            "USB4"
        }
    );

    let mut entries = drom.entries();

    while let Some(entry) = entries.next() {
        dump_bytes(entries.bytes(), entries.start(), args);

        match entry {
            // Adapter entries.
            DromEntry::Adapter {
                disabled,
                adapter_num,
            } => {
                println!("  Adapter {}", color_adapter_num(adapter_num));
                if disabled {
                    println!("    Disabled");
                }
            }

            DromEntry::UnusedAdapter { adapter_num } => {
                println!("  Unused Adapter {}", color_adapter_num(adapter_num))
            }

            DromEntry::DisplayPortAdapter {
                adapter_num,
                preferred_lane_adapter_num,
                preference_valid,
            } => {
                println!("  DisplayPort Adapter {}", color_adapter_num(adapter_num));
                if preference_valid {
                    println!(
                        "    Preferred Lane adapter: {}",
                        color_adapter_num(preferred_lane_adapter_num),
                    );
                }
            }

            DromEntry::LaneAdapter {
                adapter_num,
                lane_1_adapter,
                dual_lane_adapter,
                dual_lane_adapter_num,
            } => {
                println!(
                    "  Lane {} Adapter {}",
                    color_adapter_num(adapter_num),
                    if lane_1_adapter { 1 } else { 0 }
                );
                if dual_lane_adapter {
                    println!(
                        "    Dual Lane Adapter: {}",
                        color_adapter_num(dual_lane_adapter_num)
                    );
                }
            }

            DromEntry::PcieUpAdapter {
                adapter_num,
                function_num,
                device_num,
            } => {
                println!("  PCIe Upstream Adapter {}", color_adapter_num(adapter_num));
                println!(
                    "    {}",
                    color_value(&format!("{device_num:02x}.{function_num:x}"))
                );
            }

            DromEntry::PcieDownAdapter {
                adapter_num,
                function_num,
                device_num,
            } => {
                println!(
                    "  PCIe Downstream Adapter {}",
                    color_adapter_num(adapter_num)
                );
                println!(
                    "    {}",
                    color_value(&format!("{device_num:02x}.{function_num:x}"))
                );
            }

            // Generic entries.
            DromEntry::Generic { kind, .. } => {
                println!("  Generic Entry: {}", color_value(&format!("{kind:#x}")));
            }

            DromEntry::AsciiVendorName(vendor) => println!("  Vendor: {vendor}"),
            DromEntry::AsciiModelName(model) => println!("  Model: {model}"),

            DromEntry::Utf16VendorName(vendor) => println!("  Vendor: {vendor}"),
            DromEntry::Utf16ModelName(model) => println!("  Model: {model}"),

            DromEntry::Tmu { mode, rate } => {
                println!(
                    "  TMU: {}",
                    match mode {
                        TmuMode::Unknown => "Unknown",
                        TmuMode::Off => "Off",
                        TmuMode::Unidirectional => {
                            if rate == TmuRate::HiFi {
                                "Unidirectional, HiFi"
                            } else if rate == TmuRate::LowRes {
                                "Unidirectional, LowRes"
                            } else {
                                "Unidirectional"
                            }
                        }
                        TmuMode::Bidirectional => {
                            if rate == TmuRate::HiFi {
                                "Bidirectional, HiFi"
                            } else {
                                "Bidirectional"
                            }
                        }
                    }
                );
            }

            DromEntry::ProductDescriptor {
                usb4_version:
                    Version {
                        major: usb4_major,
                        minor: usb4_minor,
                    },
                vendor,
                product,
                fw_version:
                    Version {
                        major: fw_major,
                        minor: fw_minor,
                    },
                test_id,
                hw_revision,
            } => {
                println!("  Product Descriptor:");
                println!(
                    "    bcdUSBSpec: {}",
                    color_value(&format!("{usb4_major:x}.{usb4_minor:x}"))
                );
                print!("    idVendor: {}", color_value(&format!("{vendor:04x}")));
                if let Some(name) = vendor::name(vendor) {
                    print!(" → {}", color_field_value_name(name));
                }
                println!();
                println!("    idProduct: {}", color_value(&format!("{product:04x}")));
                println!(
                    "    bcdProductFWRevision: {}",
                    color_value(&format!("{fw_major:x}.{fw_minor:x}"))
                );
                println!("    TID: {}", color_value(&format!("{test_id:04x}")));
                println!(
                    "    productHWRevision: {}",
                    color_value(&format!("{hw_revision}"))
                );
            }

            DromEntry::SerialNumber {
                lang_id,
                serial_number,
            } => {
                println!("  Serial Number:");
                println!("    wLANGID: {}", color_value(&format!("{lang_id}")));
                println!(
                    "    SerialNumber: {}",
                    color_value(&serial_number.to_string())
                );
            }

            DromEntry::Usb3PortMapping(mappings) => {
                println!("  USB Port Mappings:");
                for mapping in mappings {
                    println!("    USB 3 Port {}", mapping.usb3_port_num);
                    println!("      xHCI Index: {}", mapping.xhci_index);
                    if mapping.usb_type_c {
                        println!("      PD Port: {}", mapping.pd_port_num);
                    }
                    if mapping.tunneling {
                        println!(
                            "      USB 3 Downstream Adapter: {}",
                            color_adapter_num(mapping.usb3_adapter_num)
                        );
                    }
                }
            }

            DromEntry::SingleDataPath(pref) => {
                println!(
                    "  Preferred Single Data Path: {}",
                    match pref {
                        SingleDataPathPreference::PcieTunneling => String::from("PCIe Tunneling"),
                        SingleDataPathPreference::Usb3GenTTunneling =>
                            String::from("USB 3 GenT Tunneling"),
                        SingleDataPathPreference::Reserved(v) => format!("Reserved {v}"),
                    }
                );
            }

            DromEntry::DptxRanking {
                adapter_num,
                nrr,
                mh,
                preferred_order,
                mu,
                records,
            } => {
                println!("  DPTX Ranking:");
                println!("    Adapter: {}", color_adapter_num(adapter_num));
                println!("    NRR: {}", color_value(&format!("{nrr}")));
                println!("    MST Hub: {}", color_bool(mh));
                println!(
                    "    Preferred Order: {}",
                    color_value(&format!("{preferred_order}"))
                );
                if mh {
                    println!("    MST Upstream: {}", color_value(&format!("{mu}")));
                }
                if nrr > 0 {
                    println!("    Records:");
                    for record in records {
                        println!(
                            "      Rank Type: {}",
                            match record.rank_type {
                                RankType::Power => String::from("Power"),
                                RankType::Performance => String::from("Performance"),
                                RankType::Reserved(v) => format!("Reserved {v}"),
                            }
                        );
                        println!("      Rank: {}", color_value(&format!("{}", record.rank)));
                    }
                }
            }

            DromEntry::EmbeddedLink(adapter) => println!("  Embedded USB4 Link: {adapter}"),

            DromEntry::Unknown(_) => println!("Unknown Entry"),
        }
    }
}

fn dump_router(device: &mut Device, args: &Args) -> io::Result<()> {
    device.read_registers()?;

    if args.drom {
        device.read_drom()?;

        if let Some(drom) = device.drom() {
            dump_drom(drom, args);
        }
    } else if let Some(regs) = device.registers() {
        dump_regs(regs, args);
    }

    Ok(())
}

fn dump_credits(credits: &Credits) {
    let header = format!("{:<10} {:>5} {:>5}", "Pool", "Used", "Total");
    if io::stdout().is_terminal() {
        println!("{}", White.bold().paint(header));
    } else {
        println!("{header}");
    }

    for pool in credits.pools() {
        println!(
            "{:<10} {} {}",
            pool.name(),
            color_value(&format!("{:>5}", pool.used())),
            color_value(&format!("{:>5}", pool.total())),
        );
    }

    if let Some(shared) = credits.shared() {
        print!("Shared: {}", color_value(&shared.credits().to_string()));
        if let Some(pool) = shared.pool() {
            print!(" from {pool}");
        }
        println!(
            ", users {}, paths {}",
            color_value(&shared.users().to_string()),
            color_value(&shared.paths().to_string()),
        );
    }
}

fn dump_adapter(device: &mut Device, adapter: u8, args: &Args) -> io::Result<()> {
    device.read_adapters()?;

    if let Some(adapter) = device.adapter_mut(adapter) {
        if args.path {
            adapter.read_paths()?;

            if let Some(regs) = adapter.path_registers() {
                dump_regs(regs, args);
            }
        } else if args.counters {
            adapter.read_counters()?;

            if let Some(regs) = adapter.counter_registers() {
                dump_regs(regs, args);
            }
        } else if args.credits {
            adapter.read_credits()?;

            let credits = adapter.credits().ok_or_else(|| {
                io::Error::new(
                    ErrorKind::NotFound,
                    "not a lane adapter, or the kernel does not support this",
                )
            })?;
            dump_credits(credits);
        } else if let Some(regs) = adapter.registers() {
            dump_regs(regs, args);
        }
    }

    Ok(())
}

fn dump_sideband(route: u64, adapter: u8, args: &Args) -> io::Result<()> {
    let address = if let Some(index) = args.index {
        Address::Retimer {
            domain: args.domain,
            route,
            adapter,
            index,
        }
    } else {
        Address::Adapter {
            domain: args.domain,
            route,
            adapter,
        }
    };

    let sideband = match &args.input {
        Some(input) => State::read(input)?.sideband(&address)?,
        None => Sideband::new(&address)?,
    };
    let offset = match &args.offset {
        Some(offset) => sideband.find(offset)?.offset(),
        None => 0,
    };
    let mut nregs = args.nregs.unwrap_or(usize::MAX);

    for reg in sideband.registers().iter().filter(|r| r.offset() >= offset) {
        let dwords = reg.dwords();

        for (i, value) in dwords.iter().enumerate() {
            if nregs == 0 {
                return Ok(());
            }
            nregs -= 1;

            if args.verbose > 0 {
                print!("0x{:02x} ", reg.offset());
            }

            // The registers are arrays of bytes so show the ASCII in the same order.
            dump_value(*value, &value.to_le_bytes(), args);

            if args.verbose > 0
                && let Some(name) = reg.name()
            {
                if dwords.len() > 1 {
                    print!(" {name}.{i}");
                } else {
                    print!(" {name}");
                }
            }

            println!();

            if args.verbose > 1
                && let Some(fields) = reg.fields()
            {
                for field in fields {
                    if usize::from(*field.range().start()) / 32 == i {
                        dump_field(field, reg.field_value(field));
                    }
                }
            }
        }
    }

    Ok(())
}

fn export(path: &Path, options: &CaptureOptions) -> io::Result<()> {
    if options.trace {
        trace::mount()?;
    }

    let state = State::capture_with(options)?;

    for err in state.errors() {
        eprintln!("Warning: {err}");
    }

    if path == Path::new("-") {
        state.write(io::stdout())
    } else {
        state.write(File::create(path)?)
    }
}

fn dump(args: &Args) -> io::Result<()> {
    if let Some(path) = &args.export {
        let options = if args.all {
            CaptureOptions::all()
        } else {
            CaptureOptions {
                sideband: args.sideband,
                trace: args.trace,
                dmesg: args.dmesg,
            }
        };
        return export(path, &options);
    }

    // Always there because it is only optional with --export.
    let route = args.route.unwrap_or_default();

    if args.sideband
        && let Some(adapter) = args.adapter
    {
        return dump_sideband(route, adapter, args);
    }

    let address = Address::Router {
        domain: args.domain,
        route,
    };
    let device = match &args.input {
        Some(input) => State::read(input)?.find_device(&address).cloned(),
        None => tbtools::find_device(&address)?,
    };
    let mut device = match device {
        Some(device) => device,
        None => {
            eprintln!("Error: No such device found!");
            process::exit(1);
        }
    };

    if let Some(adapter) = args.adapter {
        if args.vs_cap_id.is_some() {
            eprintln!("Error: Adapters do not have vendor specific capabilities!");
            process::exit(1);
        } else if args.drom {
            eprintln!("Error: Only routers have DROM!");
            process::exit(1);
        }
        dump_adapter(&mut device, adapter, args)?
    } else {
        dump_router(&mut device, args)?
    }

    Ok(())
}

fn main() {
    let args = Args::parse();

    // Saved state can be looked at by anybody.
    if args.input.is_none() {
        if !Uid::current().is_root() {
            eprintln!("Error: debugfs access requires root permissions");
            process::exit(1);
        }

        debugfs::mount().unwrap_or_else(|e| {
            eprintln!("Error: failed to mount debugfs: {e}");
            process::exit(1);
        });
    }

    dump(&args).unwrap_or_else(|e| {
        eprintln!("Error: {e}");
        if e.kind() == ErrorKind::Unsupported {
            eprintln!("Device does not support register access");
        }
        process::exit(1);
    });
}
