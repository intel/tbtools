// Dump tunnels in the Thunderbolt/USB4 domain.
//
// Copyright (C) 2025, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::Parser;
use nix::unistd::Uid;
use nu_ansi_term::{
    Color::{Cyan, Yellow},
    Style,
};
use std::{
    io::{self, ErrorKind, IsTerminal},
    path::PathBuf,
    process,
};

use tbtools::{
    debugfs,
    state::State,
    tunnel::{self, Details, Hop, Path, Tunnel},
};

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "Dump tunnels in the Thunderbolt/USB4 domain", long_about = None)]
struct Args {
    /// Domain number
    #[arg(short, long, default_value_t = 0)]
    domain: u8,
    /// Read from file saved with tbdump --export instead of this system
    #[arg(short = 'I', long, value_name = "FILE")]
    input: Option<PathBuf>,
    /// Verbose output (use multiple times to get more detailed output)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

fn color_type_name(type_name: &str) -> String {
    if io::stdout().is_terminal() {
        Yellow.bold().paint(type_name).to_string()
    } else {
        String::from(type_name)
    }
}

fn color_number(num: u32) -> String {
    let s = format!("{num}");
    if io::stdout().is_terminal() {
        Cyan.paint(s).to_string()
    } else {
        s
    }
}

fn dump_hop(index: usize, hop: &Hop, args: &Args) {
    if args.verbose <= 1 {
        return;
    }

    let bold: Option<Style> = if io::stdout().is_terminal() {
        Some(Style::new().bold())
    } else {
        None
    };

    let index = format!("{index}");
    let route = format!("{:x}", hop.device().route());
    let in_adapter = format!("{}", hop.in_adapter().adapter());
    let in_hop = format!("{}", hop.entry().in_hop());
    let out_adapter = format!("{}", hop.out_adapter().adapter());
    let out_hop = format!("{}", hop.entry().out_hop());

    println!(
        "    {}: Route {} Adapter {} In HopID {} ⇒ Adapter {} Out HopID {}",
        bold.map_or(index.clone(), |b| b.paint(index).to_string()),
        bold.map_or(route.clone(), |b| b.paint(route).to_string()),
        bold.map_or(in_adapter.clone(), |b| b.paint(in_adapter).to_string()),
        bold.map_or(in_hop.clone(), |b| b.paint(in_hop).to_string()),
        bold.map_or(out_adapter.clone(), |b| b.paint(out_adapter).to_string()),
        bold.map_or(out_hop.clone(), |b| b.paint(out_hop).to_string())
    );
}

fn dump_path(path: &Path, args: &Args) {
    if args.verbose == 0 {
        return;
    }

    let bold: Option<Style> = if io::stdout().is_terminal() {
        Some(Style::new().bold())
    } else {
        None
    };

    let src_route = format!("{:x}", path.src_device().route());
    let src_adapter = format!("{}", path.src_adapter().adapter());
    let dst_route = format!("{:x}", path.dst_device().route());
    let dst_adapter = format!("{}", path.dst_adapter().adapter());

    println!(
        "  Route {} Adapter {} ⇒  Route {} Adapter {}: {}",
        bold.map_or(src_route.clone(), |b| b.paint(src_route).to_string()),
        bold.map_or(src_adapter.clone(), |b| b.paint(src_adapter).to_string()),
        bold.map_or(dst_route.clone(), |b| b.paint(dst_route).to_string()),
        bold.map_or(dst_adapter.clone(), |b| b.paint(dst_adapter).to_string()),
        color_type_name(path.name())
    );

    for (i, hop) in path.hops().iter().enumerate() {
        dump_hop(i, hop, args);
    }
}

fn dump_details(tunnel: &Tunnel, args: &Args) {
    if args.verbose == 0 {
        return;
    }

    match tunnel.details() {
        Ok(None) => (),
        Ok(Some(Details::Usb3Gx {
            allocated_up,
            allocated_down,
        })) => {
            let allocated_up = color_number(allocated_up);
            let allocated_down = color_number(allocated_down);

            println!("  Allocated Upstream Bandwidth: {allocated_up} Mb/s");
            println!("  Allocated Downstream Bandwidth: {allocated_down} Mb/s");
        }
        Ok(Some(Details::Usb3Gt {
            down_index,
            up_index,
            host_controller,
            port_number,
            tx_rate,
            rx_rate,
        })) => {
            let down_index = color_number(down_index.into());
            let up_index = color_number(up_index.into());
            let host_controller = color_number(host_controller);
            let port_number = color_number(port_number);

            println!("  Downstream Gen T Port Index: {down_index}");
            println!("  Upstream Gen T Port Index: {up_index}");
            println!("  USB3 Host Controller Index: {host_controller}");
            println!("  Gen T Port Number: {port_number}");
            println!("  Active Tx Link Rate: {tx_rate}");
            println!("  Active Rx Link Rate: {rx_rate}");
        }
        Ok(Some(Details::DisplayPort { link_rate, lanes })) => {
            let link_rate = color_number(link_rate);
            let lanes = color_number(lanes);

            println!("Rate: {link_rate} Mb/s * {lanes}");
        }
        Ok(Some(Details::DisplayPortBandwidth {
            group,
            estimated,
            allocated,
            requested,
        })) => {
            let group = color_number(group);
            let estimated = color_number(estimated);
            let allocated = color_number(allocated);
            let requested = color_number(requested);

            println!("  Group ID: {group}");
            println!("  Estimated Bandwidth: {estimated} Mb/s");
            println!("  Allocated Bandwidth: {allocated} Mb/s");
            println!("  Requested Bandwidth: {requested} Mb/s");
        }
        Err(err) => eprintln!("Warning: {err}"),
    }
}

fn dump_tunnel(tunnel: &Tunnel, args: &Args) {
    let bold: Option<Style> = if io::stdout().is_terminal() {
        Some(Style::new().bold())
    } else {
        None
    };

    let src_domain = tunnel.src_device().domain_index().to_string();
    let src_route = format!("{:x}", tunnel.src_device().route());
    let src_adapter = format!("{}", tunnel.src_adapter().adapter());
    let dst_domain = tunnel.dst_device().domain_index().to_string();
    let dst_route = format!("{:x}", tunnel.dst_device().route());
    let dst_adapter = format!("{}", tunnel.dst_adapter().adapter());

    // The source is always on the left.
    let arrow = if tunnel.bidirectional() {
        "⇔ "
    } else {
        "⇒ "
    };

    println!(
        "Domain {} Route {} Adapter {} {arrow} Domain {} Route {} Adapter {}: {}",
        bold.map_or(src_domain.clone(), |b| b.paint(src_domain).to_string()),
        bold.map_or(src_route.clone(), |b| b.paint(src_route).to_string()),
        bold.map_or(src_adapter.clone(), |b| b.paint(src_adapter).to_string()),
        bold.map_or(dst_domain.clone(), |b| b.paint(dst_domain).to_string()),
        bold.map_or(dst_route.clone(), |b| b.paint(dst_route).to_string()),
        bold.map_or(dst_adapter.clone(), |b| b.paint(dst_adapter).to_string()),
        color_type_name(&tunnel.kind().to_string()),
    );

    dump_details(tunnel, args);

    for path in tunnel.paths() {
        dump_path(path, args);
    }
}

fn dump(args: &Args) -> io::Result<()> {
    let devices = match &args.input {
        Some(input) => {
            let mut devices = State::read(input)?.into_devices();
            devices.retain(|d| d.domain_index() == u32::from(args.domain));
            devices
        }
        None => tunnel::read_devices(Some(args.domain.into()))?,
    };
    let tunnels = Tunnel::discover_all(&devices);

    if tunnels.is_empty() {
        println!("No tunnels found");
        return Ok(());
    }

    for (i, tunnel) in tunnels.iter().enumerate() {
        dump_tunnel(tunnel, args);
        if args.verbose > 0 && i < tunnels.len() - 1 {
            println!();
        }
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

        if let Err(err) = debugfs::mount() {
            eprintln!("Error: failed to mount debugfs: {err}");
            process::exit(1);
        }
    }

    if let Err(err) = dump(&args) {
        eprintln!("Error: {err}");
        if err.kind() == ErrorKind::Unsupported {
            eprintln!("Error: device does not support register access");
        }
        process::exit(1);
    }
}
