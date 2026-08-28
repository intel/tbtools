// Tune Thunderbolt/USB4 driver.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use clap::{self, ArgGroup, Parser, Subcommand, ValueEnum};
use libbpf_rs::{
    Error, MapCore, MapFlags,
    skel::{OpenSkel, SkelBuilder},
};
use num_traits::Num;
use std::{
    mem::{self, MaybeUninit},
    process, slice,
    str::FromStr,
};

use tbtools::{
    Device,
    tunnel::{Tunnel, Type},
    util,
};

mod fixup {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/bpf/fixup.skel.rs"
    ));

    // These match the flags in fixup.bpf.c.
    pub const USB3_GX_CREDITS: u32 = 1 << 0;
    pub const DP_AUX_CREDITS: u32 = 1 << 1;
    pub const DP_MAIN_CREDITS: u32 = 1 << 2;
    pub const PCIE_CREDITS: u32 = 1 << 3;
    pub const DMA_CREDITS: u32 = 1 << 4;
    pub const USB3_GT_CREDITS: u32 = 1 << 5;

    // These match the CL states in fixup.bpf.c.
    pub const TB_CL0S: u8 = 1 << 0;
    pub const TB_CL1: u8 = 1 << 1;
    pub const TB_CL2: u8 = 1 << 2;

    // See max_entries in fixup.bpf.c.
    pub const MAX_TUNNELS: usize = 10;
}

use fixup::{
    FixupSkel, FixupSkelBuilder,
    types::{adapter_fixup, rodata, tunnel},
};

/// Data path of a router that only supports a single one.
#[derive(Copy, Clone, Debug, ValueEnum)]
enum DataPath {
    /// Do not limit the number of data paths
    Any,
    /// Prefer PCIe tunneling
    Pcie,
    /// Prefer USB3 Gen T tunneling
    #[value(name = "usb3-gt")]
    Usb3GenT,
}

impl DataPath {
    // These match `enum tb_switch_data_path` in the kernel.
    fn as_u8(self) -> u8 {
        match self {
            Self::Any => 0,
            Self::Pcie => 1,
            Self::Usb3GenT => 2,
        }
    }
}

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

fn rodata_mut(rodata: Option<&mut rodata>) -> &mut rodata {
    match rodata {
        Some(rodata) => rodata,
        None => {
            eprintln!("Error: rodata is not memory mapped");
            process::exit(1);
        }
    }
}

fn to_bytes<T: Sized>(value: &T) -> &[u8] {
    let value: &[u8] =
        unsafe { slice::from_raw_parts(value as *const T as *const u8, mem::size_of::<T>()) };
    value
}

fn set_fixup(skel: &mut FixupSkel, fixup: &adapter_fixup) {
    let key = fixup.adapter as u32;
    let key = key.to_ne_bytes();
    let value = to_bytes(fixup);
    if let Err(e) = skel.maps.fixups.update(&key, value, MapFlags::ANY) {
        eprintln!("Error: failed to apply fixup: {e}");
        process::exit(1);
    }
}

fn set_tunnel(skel: &mut FixupSkel, index: u32, tunnel: &tunnel) {
    let key = index.to_ne_bytes();
    let value = to_bytes(tunnel);
    if let Err(e) = skel.maps.tunnels.update(&key, value, MapFlags::ANY) {
        eprintln!("Error: failed to apply tunnel preference: {e}");
        process::exit(1);
    }
}

fn discover_tunnels<'a>(
    device: &'a Device,
    devices: &'a [Device],
) -> Result<Vec<Tunnel<'a>>, Error> {
    let mut tunnels = Vec::new();

    if let Some(adapters) = device.adapters() {
        for adapter in adapters {
            if adapter.is_enabled()
                && let Some(tuns) = Tunnel::discover(device, adapter, devices)
            {
                let mut dp_tunnels = tuns
                    .into_iter()
                    .filter(|t| t.kind() == Type::DisplayPort)
                    .collect();
                tunnels.append(&mut dp_tunnels);
            }
        }
    }

    Ok(tunnels)
}

fn find_dp_tunnels(domain: u8, dp_tunnels: &mut Vec<tunnel>) -> Result<(), Error> {
    // Pull in all routers and XDomains in the domain.
    let mut devices: Vec<_> = tbtools::find_devices(None)?
        .into_iter()
        .filter(|d| d.domain_index() == domain as u32)
        .filter(|d| d.is_router() || d.is_xdomain())
        .collect();

    // Read the adapters as well so that we can figure out the starting and ending adapters.
    for device in &mut devices {
        if !device.is_router() {
            continue;
        }
        device.read_adapters()?;
        if let Some(adapters) = device.adapters_mut() {
            for adapter in adapters {
                if adapter.is_valid() {
                    adapter.read_paths()?;
                }
            }
        }
    }

    let mut tunnels = Vec::new();

    for device in &devices {
        if device.is_router() {
            tunnels.append(&mut discover_tunnels(device, &devices)?);
        }
    }

    for tunnel in tunnels {
        dp_tunnels.push(tunnel {
            domain,
            src_route: tunnel.src_device().route(),
            src_adapter: tunnel.src_adapter().adapter(),
            dst_route: tunnel.dst_device().route(),
            dst_adapter: tunnel.dst_adapter().adapter(),
            ..Default::default()
        });
    }

    Ok(())
}

fn main() -> Result<(), Error> {
    let args = Args::parse();

    let skel_builder = FixupSkelBuilder::default();
    let mut open_object = MaybeUninit::uninit();
    let mut open_skel = skel_builder.open(&mut open_object)?;

    let fixup_ops = open_skel.struct_ops.fixup_ops_mut();

    let mut fixup: Option<adapter_fixup> = None;
    let mut tunnels: Vec<tunnel> = Vec::new();

    match args.command {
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
            fixup_ops.vendor = vendor;
            fixup_ops.device = device;

            let rodata = rodata_mut(open_skel.maps.rodata_data.as_deref_mut());

            if let Some(usb3_gx_credits) = usb3_gx_credits {
                rodata.credits_mask |= fixup::USB3_GX_CREDITS;
                rodata.usb3_gx_credits = usb3_gx_credits;
            }
            if let Some(dp_aux_credits) = dp_aux_credits {
                rodata.credits_mask |= fixup::DP_AUX_CREDITS;
                rodata.dp_aux_credits = dp_aux_credits;
            }
            if let Some(dp_main_credits) = dp_main_credits {
                rodata.credits_mask |= fixup::DP_MAIN_CREDITS;
                rodata.dp_main_credits = dp_main_credits;
            }
            if let Some(pcie_credits) = pcie_credits {
                rodata.credits_mask |= fixup::PCIE_CREDITS;
                rodata.pcie_credits = pcie_credits;
            }
            if let Some(dma_credits) = dma_credits {
                rodata.credits_mask |= fixup::DMA_CREDITS;
                rodata.dma_credits = dma_credits;
            }
            if let Some(usb3_gt_credits) = usb3_gt_credits {
                rodata.credits_mask |= fixup::USB3_GT_CREDITS;
                rodata.usb3_gt_credits = usb3_gt_credits;
            }
        }
        Commands::Clx {
            domain,
            route,
            cl0s,
            cl1,
            cl2,
            disable,
        } => {
            let mut clx_states: u8 = 0;

            if !disable {
                // CL1 can only be enabled together with CL0s.
                if cl0s || cl1 {
                    clx_states |= fixup::TB_CL0S;
                }
                if cl1 {
                    clx_states |= fixup::TB_CL1;
                }
                if cl2 {
                    clx_states |= fixup::TB_CL2;
                }
            }

            let rodata = rodata_mut(open_skel.maps.rodata_data.as_deref_mut());
            rodata.apply_clx = true;
            rodata.clx_domain = domain;
            rodata.clx_route = route.unwrap_or(0);
            rodata.clx_states = clx_states;
        }
        Commands::DataPath {
            vendor,
            device,
            data_path,
        } => {
            fixup_ops.vendor = vendor;
            fixup_ops.device = device;

            let rodata = rodata_mut(open_skel.maps.rodata_data.as_deref_mut());
            rodata.apply_data_path = true;
            rodata.data_path = data_path.as_u8();
        }
        Commands::KeepDp { domain } => {
            find_dp_tunnels(domain, &mut tunnels)?;
            if tunnels.is_empty() {
                eprintln!("Warning: no DP tunnels found in domain {domain}, nothing to keep");
            }
        }
        Commands::LimitDp {
            vendor,
            device,
            out_adapter,
        } => {
            let rodata = rodata_mut(open_skel.maps.rodata_data.as_deref_mut());
            rodata.apply_dp_limit = true;
            rodata.dp_limit_vendor = vendor;
            rodata.dp_limit_device = device;
            rodata.dp_limit_adapters = out_adapter.iter().fold(0, |mask, a| mask | 1 << a);
        }
        Commands::ForceDp {
            domain,
            in_route,
            in_adapter,
            out_route,
            out_adapter,
        } => {
            tunnels.push(tunnel {
                domain,
                src_route: in_route,
                src_adapter: in_adapter,
                dst_route: out_route,
                dst_adapter: out_adapter,
                ..Default::default()
            });
        }
        Commands::ForceUsb3Gt {
            domain,
            down_adapter,
            up_route,
            up_adapter,
        } => {
            tunnels.push(tunnel {
                domain,
                // The downstream adapter is always in the host router.
                src_route: 0,
                src_adapter: down_adapter,
                dst_route: up_route,
                dst_adapter: up_adapter,
                ..Default::default()
            });
        }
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
            fixup_ops.vendor = vendor;
            fixup_ops.device = device;

            // 255 tells the BPF program to leave the current value alone.
            let order: u8 = order.unwrap_or(255);
            let power: u8 = power_rank.unwrap_or(255);
            let perf: u8 = performance_rank.unwrap_or(255);
            let embedded: u8 = embedded.map_or(255, u8::from);
            let shared_buffering: u8 = shared_buffering.map_or(255, u8::from);

            fixup = Some(adapter_fixup {
                adapter,
                order,
                power_rank: power,
                performance_rank: perf,
                embedded,
                shared_buffering,
            });
        }
        Commands::Quirk {
            vendor,
            device,
            quirks,
        } => {
            fixup_ops.vendor = vendor;
            fixup_ops.device = device;

            let rodata = rodata_mut(open_skel.maps.rodata_data.as_deref_mut());
            rodata.apply_quirks = true;
            rodata.quirks = quirks;
        }
    }

    let mut skel = open_skel.load()?;

    if let Some(fixup) = fixup {
        set_fixup(&mut skel, &fixup);
    }

    if tunnels.len() > fixup::MAX_TUNNELS {
        eprintln!(
            "Warning: found {} tunnels but only {} can be pinned, ignoring the rest",
            tunnels.len(),
            fixup::MAX_TUNNELS
        );
        tunnels.truncate(fixup::MAX_TUNNELS);
    }

    tunnels.iter().enumerate().for_each(|(i, t)| {
        set_tunnel(&mut skel, i as u32, t);
    });

    let _link = skel.maps.fixup_ops.attach_struct_ops()?;

    println!("Tunables loaded successfully, program is active");

    loop {
        std::thread::sleep(std::time::Duration::new(1, 0));
    }
}
