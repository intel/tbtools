// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Tune the driver through its BPF hooks.
//!
//! This needs root and a kernel with `CONFIG_USB4_BPF=y`. All functions return [`Tuning`] that
//! keeps the BPF program attached to the driver. Several of them can be active at the same time.
//!
//! What the program tells the driver to prefer applies only when the driver asks for it, for example
//! when a tunnel is created. Values that are changed in the routers and adapters, such as credits,
//! stay after the program is detached.

use std::{
    io::{Error, ErrorKind, Result},
    mem::{self, MaybeUninit},
    ptr, slice,
    str::FromStr,
};

use clap::ValueEnum;
use libbpf_rs::{
    Link, MapCore, MapFlags,
    skel::{OpenSkel, SkelBuilder},
};

use crate::tunnel::{self, Tunnel, Type};

mod fixup {
    #![allow(clippy::all)]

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
}

use fixup::{
    FixupSkelBuilder,
    types::{adapter_fixup, rodata, tb_bpf_ops, tunnel as tunnel_pair},
};

/// How many tunnels can be forced at once, see `max_entries` in `fixup.bpf.c`.
pub const MAX_TUNNELS: usize = 10;

/// Keeps the BPF program attached to the driver until this is dropped.
#[derive(Debug)]
#[must_use = "the program is detached when this is dropped"]
pub struct Tuning(#[allow(dead_code)] Link);

/// Credits of a router, the ones that are `None` are not changed.
#[derive(Clone, Debug, Default)]
pub struct Credits {
    pub usb3_gx: Option<u8>,
    pub usb3_gt: Option<u8>,
    pub dp_aux: Option<u8>,
    pub dp_main: Option<u8>,
    pub pcie: Option<u8>,
    /// Applies only to host routers.
    pub dma: Option<u8>,
}

/// Data path of a router that only supports a single one.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum DataPath {
    /// Do not limit the number of data paths
    Any,
    /// Prefer PCIe tunneling
    Pcie,
    /// Prefer USB3 Gen T tunneling
    #[value(name = "usb3-gt")]
    Usb3GenT,
}

impl FromStr for DataPath {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        <Self as ValueEnum>::from_str(s, false)
            .map_err(|_| invalid_input(format!("unsupported data path: {s}")))
    }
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

/// What kind of tunnel the path is part of.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum PathKind {
    Pcie,
    Usb3,
    Dp,
    /// Paths between hosts
    Dma,
}

impl FromStr for PathKind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        <Self as ValueEnum>::from_str(s, true)
            .map_err(|_| invalid_input(format!("unsupported kind: {s}")))
    }
}

impl PathKind {
    // These match PATH_* in fixup.bpf.c.
    fn as_u8(self) -> u8 {
        match self {
            Self::Pcie => 1,
            Self::Usb3 => 2,
            Self::Dp => 3,
            Self::Dma => 4,
        }
    }
}

/// Selects paths, the ones that are `None` match all of them.
///
/// The `route`, `adapter` and `hopid` need to match either the source or the destination of the
/// path, so both directions are selected.
#[derive(Clone, Debug, Default)]
pub struct PathFilter {
    pub domain: u8,
    pub kind: Option<PathKind>,
    pub route: Option<u64>,
    pub adapter: Option<u8>,
    pub hopid: Option<u16>,
}

/// Source and destination adapter of a tunnel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterPair {
    pub domain: u8,
    pub src_route: u64,
    pub src_adapter: u8,
    pub dst_route: u64,
    pub dst_adapter: u8,
}

/// Settings of an adapter, the ones that are `None` are not changed.
#[derive(Clone, Debug, Default)]
pub struct AdapterFixup {
    pub adapter: u8,
    /// Order of the DP IN adapter.
    pub order: Option<u8>,
    /// Power rank of the DP IN adapter.
    pub power_rank: Option<u8>,
    /// Performance rank of the DP IN adapter.
    pub performance_rank: Option<u8>,
    /// Is the link of the lane adapter embedded.
    pub embedded: Option<bool>,
    /// Does the lane adapter support shared buffering.
    pub shared_buffering: Option<bool>,
}

fn invalid_input(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn bpf_error(err: libbpf_rs::Error) -> Error {
    let kind = match err.kind() {
        libbpf_rs::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
        _ => ErrorKind::Other,
    };
    // The alternate format has the reason too.
    Error::new(kind, format!("failed to load the BPF program: {err:#}"))
}

fn check_adapter(adapter: u8) -> Result<()> {
    match adapter {
        1..64 => Ok(()),
        _ => Err(invalid_input(format!("invalid adapter: {adapter}"))),
    }
}

fn to_bytes<T: Sized>(value: &T) -> &[u8] {
    unsafe { slice::from_raw_parts(value as *const T as *const u8, mem::size_of::<T>()) }
}

/// Loads and attaches the program after `setup` has filled in what it should do.
fn attach(
    pairs: &[AdapterPair],
    fixup: Option<adapter_fixup>,
    setup: impl FnOnce(&mut tb_bpf_ops, &mut rodata),
) -> Result<Tuning> {
    let mut object = MaybeUninit::uninit();
    let mut skel = FixupSkelBuilder::default()
        .open(&mut object)
        .map_err(bpf_error)?;

    let rodata = skel
        .maps
        .rodata_data
        .as_deref_mut()
        .ok_or_else(|| Error::other("rodata is not memory mapped"))?;
    let ops = skel.struct_ops.fixup_ops_mut();
    setup(ops, rodata);
    // Allows the rest to work with kernels that do not have this one.
    if !rodata.apply_counters {
        ops.counter_preference = ptr::null_mut();
    }

    let mut skel = skel.load().map_err(bpf_error)?;

    if let Some(fixup) = fixup {
        let key = u32::from(fixup.adapter).to_ne_bytes();
        skel.maps
            .fixups
            .update(&key, to_bytes(&fixup), MapFlags::ANY)
            .map_err(bpf_error)?;
    }

    for (index, pair) in (0u32..).zip(pairs) {
        let pair = tunnel_pair {
            domain: pair.domain,
            src_route: pair.src_route,
            src_adapter: pair.src_adapter,
            dst_route: pair.dst_route,
            dst_adapter: pair.dst_adapter,
            ..Default::default()
        };
        skel.maps
            .tunnels
            .update(&index.to_ne_bytes(), to_bytes(&pair), MapFlags::ANY)
            .map_err(bpf_error)?;
    }

    // The link keeps the program and its maps so the rest is not needed after this.
    let link = skel.maps.fixup_ops.attach_struct_ops().map_err(bpf_error)?;
    Ok(Tuning(link))
}

/// Changes how many credits the driver allocates in the given router.
pub fn credits(vendor: u16, device: u16, credits: &Credits) -> Result<Tuning> {
    let all = [
        credits.usb3_gx,
        credits.usb3_gt,
        credits.dp_aux,
        credits.dp_main,
        credits.pcie,
        credits.dma,
    ];
    if let Some(value) = all.into_iter().flatten().find(|value| *value > 127) {
        return Err(invalid_input(format!("too many credits: {value}")));
    }
    if credits.dp_main == Some(0) {
        return Err(invalid_input("DP main needs credits".to_string()));
    }

    attach(&[], None, |ops, rodata| {
        ops.vendor = vendor;
        ops.device = device;

        if let Some(usb3_gx) = credits.usb3_gx {
            rodata.credits_mask |= fixup::USB3_GX_CREDITS;
            rodata.usb3_gx_credits = usb3_gx;
        }
        if let Some(usb3_gt) = credits.usb3_gt {
            rodata.credits_mask |= fixup::USB3_GT_CREDITS;
            rodata.usb3_gt_credits = usb3_gt;
        }
        if let Some(dp_aux) = credits.dp_aux {
            rodata.credits_mask |= fixup::DP_AUX_CREDITS;
            rodata.dp_aux_credits = dp_aux;
        }
        if let Some(dp_main) = credits.dp_main {
            rodata.credits_mask |= fixup::DP_MAIN_CREDITS;
            rodata.dp_main_credits = dp_main;
        }
        if let Some(pcie) = credits.pcie {
            rodata.credits_mask |= fixup::PCIE_CREDITS;
            rodata.pcie_credits = pcie;
        }
        if let Some(dma) = credits.dma {
            rodata.credits_mask |= fixup::DMA_CREDITS;
            rodata.dma_credits = dma;
        }
    })
}

/// Selects the CL states the driver enables.
///
/// Applies to all routers of the domain if there is no `route`. Enabling CL1 enables CL0s too as
/// required by the spec. If all are `false` no CL states are enabled.
pub fn clx(domain: u8, route: Option<u64>, cl0s: bool, cl1: bool, cl2: bool) -> Result<Tuning> {
    let mut states = 0;

    if cl0s || cl1 {
        states |= fixup::TB_CL0S;
    }
    if cl1 {
        states |= fixup::TB_CL1;
    }
    if cl2 {
        states |= fixup::TB_CL2;
    }

    attach(&[], None, |_, rodata| {
        rodata.apply_clx = true;
        rodata.clx_domain = domain;
        rodata.clx_route = route.unwrap_or(0);
        rodata.clx_states = states;
    })
}

/// Selects the data path of a router that only supports a single one.
///
/// This is used instead of the one the router has in its DROM.
pub fn data_path(vendor: u16, device: u16, data_path: DataPath) -> Result<Tuning> {
    attach(&[], None, |ops, rodata| {
        ops.vendor = vendor;
        ops.device = device;
        rodata.apply_data_path = true;
        rodata.data_path = data_path.as_u8();
    })
}

/// Enables packet counters for the paths that match `filter`.
///
/// Applies to paths that are created after this. They are counted in each router they go through,
/// as long as the adapter where the packets come in has counters left.
pub fn counters(filter: &PathFilter) -> Result<Tuning> {
    if let Some(adapter) = filter.adapter {
        check_adapter(adapter)?;
    }
    if filter.hopid == Some(0) {
        return Err(invalid_input("HopID 0 is not used by tunnels".to_string()));
    }

    attach(&[], None, |_, rodata| {
        rodata.apply_counters = true;
        rodata.counters_domain = filter.domain;
        rodata.counters_kind = filter.kind.map_or(0, PathKind::as_u8);
        rodata.counters_any_route = filter.route.is_none();
        rodata.counters_route = filter.route.unwrap_or(0);
        rodata.counters_adapter = filter.adapter.unwrap_or(0);
        rodata.counters_hopid = filter.hopid.unwrap_or(0);
    })
}

/// Returns adapters of the DP tunnels there are now, these can be passed to [`force_tunnels()`].
pub fn dp_tunnels(domain: u8) -> Result<Vec<AdapterPair>> {
    let devices = tunnel::read_devices(Some(domain.into()))?;

    Ok(Tunnel::discover_all(&devices)
        .iter()
        .filter(|tunnel| tunnel.kind() == Type::DisplayPort)
        .map(|tunnel| AdapterPair {
            domain,
            src_route: tunnel.src_device().route(),
            src_adapter: tunnel.src_adapter().adapter(),
            dst_route: tunnel.dst_device().route(),
            dst_adapter: tunnel.dst_adapter().adapter(),
        })
        .collect())
}

/// Uses the source adapters only for tunnels to the given destination adapters.
///
/// There can be up to [`MAX_TUNNELS`] of them.
pub fn force_tunnels(pairs: &[AdapterPair]) -> Result<Tuning> {
    if pairs.len() > MAX_TUNNELS {
        return Err(invalid_input(format!("too many tunnels: {}", pairs.len())));
    }
    for pair in pairs {
        check_adapter(pair.src_adapter)?;
        check_adapter(pair.dst_adapter)?;
    }

    attach(pairs, None, |_, _| {})
}

/// Allows DP tunnels only to the given DP OUT adapters of a router.
pub fn limit_dp(vendor: u16, device: u16, out_adapters: &[u8]) -> Result<Tuning> {
    let mut mask = 0u64;

    for adapter in out_adapters {
        check_adapter(*adapter)?;
        mask |= 1 << adapter;
    }

    attach(&[], None, |_, rodata| {
        rodata.apply_dp_limit = true;
        rodata.dp_limit_vendor = vendor;
        rodata.dp_limit_device = device;
        rodata.dp_limit_adapters = mask;
    })
}

/// Changes settings of one adapter of a router.
pub fn fixup(vendor: u16, device: u16, fixup: &AdapterFixup) -> Result<Tuning> {
    check_adapter(fixup.adapter)?;

    // 255 tells the BPF program to leave the current value alone.
    let fixup = adapter_fixup {
        adapter: fixup.adapter,
        order: fixup.order.unwrap_or(255),
        power_rank: fixup.power_rank.unwrap_or(255),
        performance_rank: fixup.performance_rank.unwrap_or(255),
        embedded: fixup.embedded.map_or(255, u8::from),
        shared_buffering: fixup.shared_buffering.map_or(255, u8::from),
    };

    attach(&[], Some(fixup), |ops, _| {
        ops.vendor = vendor;
        ops.device = device;
    })
}

/// Replaces quirks of a router with the given bitmask.
pub fn quirks(vendor: u16, device: u16, quirks: u32) -> Result<Tuning> {
    attach(&[], None, |ops, rodata| {
        ops.vendor = vendor;
        ops.device = device;
        rodata.apply_quirks = true;
        rodata.quirks = quirks;
    })
}
