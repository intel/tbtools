// List Thunderbolt/USB4 devices
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::Parser;
use csv::Writer;
use nu_ansi_term::Color::{Cyan, Green, Yellow};
use nu_ansi_term::Style;
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    process,
};
use tbtools::{
    self, Device, Kind, SecurityLevel,
    state::State,
    tree::{self, Tree},
    vendor,
};

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "List Thunderbolt/USB4 devices", long_about = None)]
struct Args {
    /// List all devices, not just routers
    #[arg(short = 'A', long)]
    all: bool,
    /// Read from file saved with tbdump --export instead of this system
    #[arg(short = 'I', long, value_name = "FILE")]
    input: Option<PathBuf>,
    /// Output suitable for scripting
    #[arg(short = 'S', long, group = "output")]
    script: bool,
    /// List devices in tree format
    #[arg(short, long, group = "output")]
    tree: bool,
    /// Verbose output
    #[arg(short, long)]
    verbose: bool,
}

fn color_root() -> String {
    if io::stdout().is_terminal() {
        return Yellow.paint("/").to_string();
    }

    String::from("/")
}

fn kind(device: &Device) -> String {
    match device.kind() {
        Kind::Domain => String::from("Domain"),
        Kind::Router => String::from("Router"),
        Kind::Retimer => String::from("Retimer"),
        Kind::Xdomain => String::from("XDomain"),
        Kind::Service => String::from("Service"),
        _ => String::from("Unknown"),
    }
}

fn color_kind(device: &Device) -> String {
    let name = kind(device);

    if io::stdout().is_terminal() {
        return Cyan.paint(name).to_string();
    }

    name
}

fn color_name(device: &Device) -> String {
    let bold: Option<Style> = if io::stdout().is_terminal() {
        Some(Style::new().bold())
    } else {
        None
    };
    let domain = device.domain_index().to_string();
    let route = format!("{:x}", device.route());

    match device.kind() {
        Kind::Domain => {
            format!(
                "Domain {}",
                bold.map_or(domain.clone(), |b| b.paint(domain).to_string())
            )
        }

        Kind::Router | Kind::Xdomain => {
            format!(
                "Domain {} Route {}",
                bold.map_or(domain.clone(), |b| b.paint(domain).to_string()),
                bold.map_or(route.clone(), |b| b.paint(route).to_string())
            )
        }

        Kind::Retimer => {
            let route = format!("{:x}", device.route());
            let adapter_num = device.adapter_num().to_string();
            let index = device.index().to_string();

            format!(
                "Domain {} Route {} Adapter {} Index {}",
                bold.map_or(domain.clone(), |b| b.paint(domain).to_string()),
                bold.map_or(route.clone(), |b| b.paint(route).to_string()),
                bold.map_or(adapter_num.clone(), |b| b.paint(adapter_num).to_string()),
                bold.map_or(index.clone(), |b| b.paint(index).to_string())
            )
        }

        Kind::Service => {
            let route = format!("{:x}", device.route());
            let index = device.index().to_string();

            format!(
                "Domain {} Route {} Index {}",
                bold.map_or(domain.clone(), |b| b.paint(domain).to_string()),
                bold.map_or(route.clone(), |b| b.paint(route).to_string()),
                bold.map_or(index.clone(), |b| b.paint(index).to_string())
            )
        }

        _ => todo!(),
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

fn print_domain(args: &Args, mut record: Option<&mut Vec<String>>, tb: &Device) {
    if let Some(ref mut record) = record {
        record.push(tb.domain_index().to_string());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(kind(tb));
        record.push(String::new());
    } else {
        let mut indent = String::from("");

        if args.tree {
            println!("{}:  {}", color_root(), color_name(tb));
            indent = String::from("    ");
        } else {
            println!("{}", color_name(tb));
        }

        if args.verbose {
            println!("{}  Type: {}", indent, color_kind(tb));
            let security_level = tb
                .security_level()
                .unwrap_or(SecurityLevel::Unknown)
                .to_string();
            println!("{indent}  Security Level: {security_level}");
            println!(
                "{}  Deauthorization: {}",
                indent,
                color_bool(tb.deauthorization().unwrap_or(false))
            );
            println!(
                "{}  IOMMU DMA protection: {}",
                indent,
                color_bool(tb.iommu_dma_protection().unwrap_or(false))
            );
            println!("{}  Kernel name: {}", indent, tb.kernel_name());
        }
    }
}

fn print_router(args: &Args, indent: &str, mut record: Option<&mut Vec<String>>, sw: &Device) {
    if let Some(ref mut record) = record {
        record.push(sw.domain_index().to_string());
        record.push(format!("{:x}", sw.route()));
        record.push(String::new());
        record.push(String::new());
        record.push(format!("{:04x}", sw.vendor()));
        record.push(format!("{:04x}", sw.device()));
        if let Some(vendor_name) = sw.vendor_name() {
            record.push(vendor_name);
        } else {
            record.push(String::new());
        }
        if let Some(device_name) = sw.device_name() {
            record.push(device_name);
        } else {
            record.push(String::new());
        }
        record.push(kind(sw));
        if args.verbose {
            match sw.generation() {
                Some(generation @ 1..=3) => record.push(format!("Thunderbolt {generation}")),
                Some(4) => {
                    let version = sw.usb4_version().unwrap();
                    record.push(format!("USB4 {}.{}", version.major, version.minor));
                }
                _ => record.push(String::new()),
            }
        } else {
            record.push(String::new());
        }
    } else {
        if args.tree {
            print!("{indent}");
        }

        print!(
            "{}: {:04x}:{:04x}",
            color_name(sw),
            sw.vendor(),
            sw.device()
        );

        if let Some(vendor_name) = sw.vendor_name() {
            print!(" {vendor_name}");
        }
        if let Some(device_name) = sw.device_name() {
            print!(" {device_name}");
        }

        println!();

        if args.verbose {
            println!("{}  Type: {}", indent, color_kind(sw));

            if let Some(link_mode) = sw.link_mode() {
                println!("{indent}  Link: {link_mode}");
            }

            if sw.is_device_router() || sw.is_xdomain() {
                print!("{indent}  Speed (Rx/Tx): ");

                if let Some(rx_speed) = sw.rx_speed()
                    && let Some(rx_lanes) = sw.rx_lanes()
                {
                    print!("{}", rx_speed * rx_lanes);
                }

                print!("/");

                if let Some(tx_speed) = sw.tx_speed()
                    && let Some(tx_lanes) = sw.tx_lanes()
                {
                    print!("{}", tx_speed * tx_lanes);
                }

                println!(" Gb/s");
            }

            if sw.is_device_router() {
                println!(
                    "{}  Authorized: {}",
                    indent,
                    color_bool(sw.authorized().unwrap_or(false))
                );
            }

            if let Some(unique_id) = sw.unique_id() {
                println!("{indent}  UUID: {unique_id}");
            }

            if let Some(generation) = sw.generation() {
                print!("{indent}  Generation: ");
                match generation {
                    1..=3 => println!("Thunderbolt {generation}"),
                    4 => {
                        let version = sw.usb4_version().unwrap();
                        println!("USB4 {}.{}", version.major, version.minor)
                    }
                    _ => println!("Unknown"),
                }
            }

            if let Some(version) = sw.nvm_version() {
                println!(
                    "{}  NVM version: {:x}.{:x}",
                    indent, version.major, version.minor
                );
            }

            println!("{}  Kernel name: {}", indent, sw.kernel_name());
        }
    }
}

fn print_retimer(args: &Args, indent: &str, mut record: Option<&mut Vec<String>>, rt: &Device) {
    if let Some(ref mut record) = record {
        record.push(rt.domain_index().to_string());
        record.push(format!("{:x}", rt.route()));
        record.push(rt.adapter_num().to_string());
        record.push(rt.index().to_string());
        record.push(format!("{:04x}", rt.vendor()));
        record.push(format!("{:04x}", rt.device()));
        record.push(String::new());
        record.push(String::new());
        record.push(kind(rt));
        record.push(String::new());
    } else {
        if args.tree {
            print!("{indent}");
        }
        print!(
            "{}: {:04x}:{:04x}",
            color_name(rt),
            rt.vendor(),
            rt.device()
        );
        if let Some(vendor_name) = vendor::name(rt.vendor()) {
            print!(" {vendor_name}");
        }
        println!();

        if args.verbose {
            println!("{}  Type: {}", indent, color_kind(rt));
            if let Some(version) = rt.nvm_version() {
                println!(
                    "{}  NVM version: {:x}.{:x}",
                    indent, version.major, version.minor
                );
            }
            println!("{}  Kernel name: {}", indent, rt.kernel_name());
        }
    }
}

fn print_service(args: &Args, indent: &str, mut record: Option<&mut Vec<String>>, svc: &Device) {
    if let Some(ref mut record) = record {
        record.push(svc.domain_index().to_string());
        record.push(format!("{:x}", svc.route()));
        record.push(String::new());
        record.push(svc.index().to_string());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(String::new());
        record.push(kind(svc));
        record.push(String::new());
    } else {
        if args.tree {
            print!("{indent}");
        }
        println!("{}: {}", color_name(svc), svc.service_key().unwrap());

        if args.verbose {
            println!("{}  Type: {}", indent, color_kind(svc));
            if let Some(protocol_id) = svc.protocol_id() {
                println!("{}  Protocol ID: {}", indent, protocol_id);
            }
            if let Some(protocol_version) = svc.protocol_version() {
                println!("{}  Protocol version: {}", indent, protocol_version);
            }
            if let Some(protocol_revision) = svc.protocol_revision() {
                println!("{}  Protocol revision: {}", indent, protocol_revision);
            }
            if let Some(protocol_settings) = svc.protocol_settings() {
                println!("{}  Protocol settings: {:08x}", indent, protocol_settings);
            }
            println!("{}  Kernel name: {}", indent, svc.kernel_name());
        }
    }
}

fn list(args: &Args) -> io::Result<()> {
    let devices = match &args.input {
        Some(input) => State::read(input)?.into_devices(),
        None => tbtools::find_devices(None)?,
    };
    let mut devices: Vec<_> = devices
        .iter()
        .filter(|d| match d.kind() {
            Kind::Router => true,
            Kind::Retimer | Kind::Domain | Kind::Xdomain | Kind::Service => args.all,
            _ => false,
        })
        .collect();

    let tree = Tree::new(devices.iter().copied());
    if args.tree {
        devices.sort_by_key(|d| tree.path(d));
    }

    if !args.script && devices.is_empty() {
        println!("No Thunderbolt/USB4 devices found");
        return Ok(());
    }

    let mut writer = if args.script {
        let mut writer = Writer::from_writer(io::stdout());
        writer.write_record([
            "domain",
            "route",
            "adapter",
            "index",
            "vendor",
            "device",
            "vendor_name",
            "device_name",
            "type",
            "generation",
        ])?;
        Some(writer)
    } else {
        None
    };

    for (i, device) in devices.iter().enumerate() {
        let indent = if args.tree {
            // Domains are only shown if listing all devices.
            let level = tree::level(&tree.path(device)) - usize::from(!args.all);
            " ".repeat(level * 4)
        } else {
            String::new()
        };
        let mut record: Option<Vec<String>> = if writer.is_some() {
            Some(Vec::new())
        } else {
            None
        };

        match device.kind() {
            Kind::Domain => print_domain(args, record.as_mut(), device),
            Kind::Xdomain => print_router(args, &indent, record.as_mut(), device),
            Kind::Router => print_router(args, &indent, record.as_mut(), device),
            Kind::Retimer => print_retimer(args, &indent, record.as_mut(), device),
            Kind::Service => print_service(args, &indent, record.as_mut(), device),
            _ => (),
        }

        if !args.script && args.verbose && i < devices.len() - 1 {
            println!();
        }

        if let Some(ref mut writer) = writer {
            writer.write_record(record.unwrap())?;
        }
    }

    Ok(())
}

fn main() {
    let args = Args::parse();

    if let Err(err) = list(&args) {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}
