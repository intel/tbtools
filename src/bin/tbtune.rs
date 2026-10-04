// Tune Thunderbolt/USB4 driver.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use clap::{self, ArgGroup, Parser, Subcommand};
use num_traits::Num;
use std::{io, str::FromStr};

use tbtools::{
    tune::{self, AdapterFixup, AdapterPair, Credits, DataPath, PathFilter, PathKind},
    util,
};

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "Tune Thunderbolt/USB4 driver", long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Fixes up credits for given router.
    #[command(arg_required_else_help = true)]
    #[command(group(ArgGroup::new("credits").required(true).multiple(true)))]
    Credits {
        /// Router vendor ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        vendor: u16,
        /// Router device ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        device: u16,
        /// New USB3 Gen X credits.
        #[arg(short = 'U', long, value_parser = clap::value_parser!(u8).range(0..=127), group = "credits")]
        usb3_gx_credits: Option<u8>,
        /// New USB3 Gen T credits.
        #[arg(short = 'T', long, value_parser = clap::value_parser!(u8).range(0..=127), group = "credits")]
        usb3_gt_credits: Option<u8>,
        /// New DP AUX credits.
        #[arg(short = 'A', long, value_parser = clap::value_parser!(u8).range(0..=127), group = "credits")]
        dp_aux_credits: Option<u8>,
        /// New DP main credits.
        #[arg(short = 'M', long, value_parser = clap::value_parser!(u8).range(1..=127), group = "credits")]
        dp_main_credits: Option<u8>,
        /// New PCIe credits.
        #[arg(short = 'P', long, value_parser = clap::value_parser!(u8).range(0..=127), group = "credits")]
        pcie_credits: Option<u8>,
        /// New DMA credits.
        #[arg(short = 'D', long, value_parser = clap::value_parser!(u8).range(0..=127), group = "credits")]
        dma_credits: Option<u8>,
    },
    /// Selects the CL states the driver enables for a router.
    #[command(arg_required_else_help = true)]
    #[command(group(ArgGroup::new("states").required(true).multiple(true)))]
    Clx {
        /// Domain number.
        #[arg(short, long, default_value_t = 0)]
        domain: u8,
        /// Route string of the router. By default applies to all routers.
        #[arg(value_parser = util::parse_route, short, long)]
        route: Option<u64>,
        /// Enable CL0s.
        #[arg(long, group = "states")]
        cl0s: bool,
        /// Enable CL1. This also enables CL0s as required by the spec.
        #[arg(long, group = "states")]
        cl1: bool,
        /// Enable CL2. Both ends of the link need to be USB4 v2 routers.
        #[arg(long, group = "states")]
        cl2: bool,
        /// Do not enable any CL states.
        #[arg(long, group = "states", conflicts_with_all = ["cl0s", "cl1", "cl2"])]
        disable: bool,
    },
    /// Counts packets of the paths that are created after this.
    ///
    /// Router, adapter and HopID can be the source or the destination of the path. By default
    /// all paths are counted, but some adapters have only a few counters.
    Counters {
        /// Domain number.
        #[arg(short, long, default_value_t = 0)]
        domain: u8,
        /// Count only paths of this kind of tunnels.
        #[arg(short, long, value_enum)]
        kind: Option<PathKind>,
        /// Route string of the router.
        #[arg(value_parser = util::parse_route, short, long)]
        route: Option<u64>,
        /// Adapter number.
        #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..64))]
        adapter: Option<u8>,
        /// HopID in the adapter.
        #[arg(short = 'H', long, value_parser = clap::value_parser!(u16).range(1..2048))]
        hopid: Option<u16>,
    },
    /// Selects the data path of a router that only supports a single one.
    #[command(arg_required_else_help = true)]
    DataPath {
        /// Router vendor ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        vendor: u16,
        /// Router device ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        device: u16,
        /// Data path to use instead of the one the router advertises in its DROM.
        #[arg(value_enum)]
        data_path: DataPath,
    },
    /// Force a given DP IN/OUT pair for DP tunneling.
    ForceDp {
        /// Domain number.
        #[arg(short, long, default_value_t = 0)]
        domain: u8,
        /// Route string of the device with DP IN.
        #[arg(value_parser = util::parse_route, short, long)]
        in_route: u64,
        /// DP IN adapter.
        #[arg(short = 'I', long, value_parser = clap::value_parser!(u8).range(1..64))]
        in_adapter: u8,
        /// Route string of the device with DP OUT.
        #[arg(value_parser = util::parse_route, short, long)]
        out_route: u64,
        /// DP OUT adapter.
        #[arg(short = 'O', long, value_parser = clap::value_parser!(u8).range(1..64))]
        out_adapter: u8,
    },
    /// Only allow DP tunnels to the given DP OUT adapters of a router.
    ///
    /// Useful for monitors that expose multiple DP OUT adapters but can be driven through
    /// one, so that the remaining DP INs are left for other monitors.
    #[command(arg_required_else_help = true)]
    LimitDp {
        /// Router vendor ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        vendor: u16,
        /// Router device ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        device: u16,
        /// DP OUT adapter that is allowed to be tunneled. Can be given multiple times.
        #[arg(short = 'O', long, required = true, value_parser = clap::value_parser!(u8).range(1..64))]
        out_adapter: Vec<u8>,
    },
    /// Force a given USB3 Gen T adapter pair for USB3 Gen T tunneling.
    ForceUsb3Gt {
        /// Domain number.
        #[arg(short, long, default_value_t = 0)]
        domain: u8,
        /// Downstream USB3 Gen T adapter of the host router.
        #[arg(short = 'D', long, value_parser = clap::value_parser!(u8).range(1..64))]
        down_adapter: u8,
        /// Route string of the device router with the upstream USB3 Gen T adapter.
        #[arg(value_parser = util::parse_route, short, long)]
        up_route: u64,
        /// Upstream USB3 Gen T adapter of the device router.
        #[arg(short = 'U', long, value_parser = clap::value_parser!(u8).range(1..64))]
        up_adapter: u8,
    },
    /// Read the existing DP tunnel configuration and keep that in future hotplugs.
    KeepDp {
        /// Domain number.
        #[arg(short, long, default_value_t = 0)]
        domain: u8,
    },
    /// Performs fixup for given router.
    #[command(arg_required_else_help = true)]
    Fixup {
        /// Router vendor ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        vendor: u16,
        /// Router device ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        device: u16,
        /// Adapter number to apply the fixup.
        #[arg(short, long)]
        adapter: u8,
        /// New ranking order.
        #[arg(short, long)]
        order: Option<u8>,
        /// New power rank value.
        #[arg(short, long)]
        power_rank: Option<u8>,
        /// New performance rank value.
        #[arg(short = 'P', long)]
        performance_rank: Option<u8>,
        /// New embedded link value.
        #[arg(short = 'e', long)]
        embedded: Option<bool>,
        /// New shared buffering value.
        #[arg(short = 'b', long)]
        shared_buffering: Option<bool>,
    },
    /// Applies quirks for given router.
    #[command(arg_required_else_help = true)]
    Quirk {
        /// Router vendor ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        vendor: u16,
        /// Router device ID.
        #[arg(short, long, value_parser = parse_num::<u16>)]
        device: u16,
        /// Bitmask of quirks to apply.
        #[arg(value_parser = parse_num::<u32>)]
        quirks: u32,
    },
}

fn parse_num<T: Num + FromStr>(s: &str) -> Result<T, String> {
    util::parse_number::<T>(s).ok_or(String::from("invalid number"))
}

fn main() -> io::Result<()> {
    let args = Args::parse();

    // The program is active as long as this is around.
    let _tuning = match args.command {
        Commands::Credits {
            vendor,
            device,
            usb3_gx_credits,
            usb3_gt_credits,
            dp_aux_credits,
            dp_main_credits,
            pcie_credits,
            dma_credits,
        } => {
            let credits = Credits {
                usb3_gx: usb3_gx_credits,
                usb3_gt: usb3_gt_credits,
                dp_aux: dp_aux_credits,
                dp_main: dp_main_credits,
                pcie: pcie_credits,
                dma: dma_credits,
            };
            tune::credits(vendor, device, &credits)?
        }
        Commands::Clx {
            domain,
            route,
            cl0s,
            cl1,
            cl2,
            // Nothing else can be set with this.
            disable: _,
        } => tune::clx(domain, route, cl0s, cl1, cl2)?,
        Commands::Counters {
            domain,
            kind,
            route,
            adapter,
            hopid,
        } => tune::counters(&PathFilter {
            domain,
            kind,
            route,
            adapter,
            hopid,
        })?,
        Commands::DataPath {
            vendor,
            device,
            data_path,
        } => tune::data_path(vendor, device, data_path)?,
        Commands::KeepDp { domain } => {
            let mut pairs = tune::dp_tunnels(domain)?;
            if pairs.is_empty() {
                eprintln!("Warning: no DP tunnels found in domain {domain}, nothing to keep");
            }
            if pairs.len() > tune::MAX_TUNNELS {
                eprintln!(
                    "Warning: found {} tunnels but only {} can be pinned, ignoring the rest",
                    pairs.len(),
                    tune::MAX_TUNNELS
                );
                pairs.truncate(tune::MAX_TUNNELS);
            }
            tune::force_tunnels(&pairs)?
        }
        Commands::LimitDp {
            vendor,
            device,
            out_adapter,
        } => tune::limit_dp(vendor, device, &out_adapter)?,
        Commands::ForceDp {
            domain,
            in_route,
            in_adapter,
            out_route,
            out_adapter,
        } => tune::force_tunnels(&[AdapterPair {
            domain,
            src_route: in_route,
            src_adapter: in_adapter,
            dst_route: out_route,
            dst_adapter: out_adapter,
        }])?,
        Commands::ForceUsb3Gt {
            domain,
            down_adapter,
            up_route,
            up_adapter,
        } => tune::force_tunnels(&[AdapterPair {
            domain,
            // The downstream adapter is always in the host router.
            src_route: 0,
            src_adapter: down_adapter,
            dst_route: up_route,
            dst_adapter: up_adapter,
        }])?,
        Commands::Fixup {
            vendor,
            device,
            adapter,
            order,
            power_rank,
            performance_rank,
            embedded,
            shared_buffering,
        } => {
            let fixup = AdapterFixup {
                adapter,
                order,
                power_rank,
                performance_rank,
                embedded,
                shared_buffering,
            };
            tune::fixup(vendor, device, &fixup)?
        }
        Commands::Quirk {
            vendor,
            device,
            quirks,
        } => tune::quirks(vendor, device, quirks)?,
    };

    println!("Tunables loaded successfully, program is active");

    loop {
        std::thread::sleep(std::time::Duration::new(1, 0));
    }
}
