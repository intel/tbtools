// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2025, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

//! Implements functions to read tunnel configuration through `debugfs`.
//!
//! # Examples
//! Below is an example how to dump all tunnels of domain `0`.
//! ```no_run
//! # use std::io;
//! use tbtools::tunnel::{self, Tunnel};
//!
//! # fn main() -> io::Result<()> {
//! let devices = tunnel::read_devices(Some(0))?;
//!
//! for tunnel in Tunnel::discover_all(&devices) {
//!     println!(
//!         "{} adapter {} -> {} adapter {}: {}",
//!         tunnel.src_device().name(),
//!         tunnel.src_adapter().adapter(),
//!         tunnel.dst_device().name(),
//!         tunnel.dst_adapter().adapter(),
//!         tunnel.kind(),
//!     );
//! }
//! # Ok(())
//! # }
//! ```

use crate::{
    Device,
    debugfs::{self, Adapter, BitFields, PathEntry, Register},
};
use serde::Serialize;
use std::{
    fmt::{self, Display},
    io::{Error, ErrorKind, Result},
};

const USB3_GX_HOPID: u16 = 8;
const USB3_GT_HOPID: u16 = 8;
const DP_AUX_TX_HOPID: u16 = 8;
const DP_AUX_RX_HOPID: u16 = 8;
const DP_VIDEO_HOPID: u16 = 9;
const PCIE_HOPID: u16 = 8;

/// Type of the tunnel.
#[derive(Copy, Clone, PartialEq)]
pub enum Type {
    /// USB3 Gen X tunnel.
    Usb3Gx,
    /// USB3 Gen T tunnel.
    Usb3Gt,
    /// DisplayPort tunnel.
    DisplayPort,
    /// PCIe tunnel.
    Pcie,
    /// Host-to-host tunnel.
    Dma,
}

impl Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = match *self {
            Self::Usb3Gx => "USB3 Gen X",
            Self::Usb3Gt => "USB3 Gen T",
            Self::DisplayPort => "DisplayPort",
            Self::Pcie => "PCIe",
            Self::Dma => "DMA",
        };
        write!(f, "{s}")
    }
}

/// Direction of the tunnel (from host router perspective).
#[derive(Copy, Clone, PartialEq)]
pub enum Direction {
    /// Tunnel flows downstream from the host router.
    Downstream,
    /// Tunnel flows upstream towards the host router.
    Upstream,
}

/// Protocol specific details of a tunnel.
///
/// All bandwidths are in Mb/s.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum Details {
    /// USB3 Gen X tunnel.
    Usb3Gx {
        /// Bandwidth allocated for upstream direction.
        allocated_up: u32,
        /// Bandwidth allocated for downstream direction.
        allocated_down: u32,
    },
    /// USB3 Gen T tunnel.
    Usb3Gt {
        /// Gen T Port Index of the downstream adapter.
        down_index: u16,
        /// Gen T Port Index of the upstream adapter.
        up_index: u16,
        /// USB3 Host Controller Index.
        host_controller: u32,
        /// Gen T Port Number.
        port_number: u32,
        /// Active transmit link rate.
        tx_rate: String,
        /// Active receive link rate.
        rx_rate: String,
    },
    /// DisplayPort tunnel.
    DisplayPort {
        /// Link rate of a single lane in Mb/s.
        link_rate: u32,
        /// Number of lanes.
        lanes: u32,
    },
    /// DisplayPort tunnel with the bandwidth allocation mode enabled.
    DisplayPortBandwidth {
        /// Bandwidth group this tunnel belongs to.
        group: u32,
        /// Bandwidth estimated to be available for this tunnel.
        estimated: u32,
        /// Bandwidth allocated for this tunnel.
        allocated: u32,
        /// Bandwidth requested by the graphics driver.
        requested: u32,
    },
}

fn invalid_data(text: String) -> Error {
    Error::new(ErrorKind::InvalidData, text)
}

/// Reads everything that is needed to discover tunnels.
///
/// Returns routers and XDomains of `domain`, or all domains if it is `None`. Adapters and their
/// paths are read as well. This accesses the hardware a lot so it may take several seconds.
pub fn read_devices(domain: Option<u32>) -> Result<Vec<Device>> {
    let mut devices: Vec<_> = crate::find_devices(None)?
        .into_iter()
        .filter(|d| domain.is_none_or(|domain| d.domain_index() == domain))
        .filter(|d| d.is_router() || d.is_xdomain())
        .collect();

    for device in devices.iter_mut().filter(|d| d.is_router()) {
        device.read_adapters()?;
        if let Some(adapters) = device.adapters_mut() {
            for adapter in adapters.iter_mut().filter(|a| a.is_valid()) {
                adapter.read_paths()?;
            }
        }
    }

    Ok(devices)
}

/// Single extracted `Path` segment.
///
/// This holds the actual path register entry along with the actual routers and adapters involved.
pub struct Hop<'a> {
    entry: PathEntry,
    device: &'a Device,
}

impl<'a> Hop<'a> {
    fn new(path_entry: &PathEntry, device: &'a Device) -> Self {
        Self {
            entry: *path_entry,
            device,
        }
    }

    /// Returns the actual path register space entry.
    pub fn entry(&self) -> &PathEntry {
        &self.entry
    }

    /// Returns the device whose adapters are involved in this routing entry.
    pub fn device(&self) -> &'a Device {
        self.device
    }

    /// Returns the input adapter whose routing table this entry belongs to.
    pub fn in_adapter(&self) -> &'a Adapter {
        self.device.adapter(self.entry.in_adapter()).unwrap()
    }

    /// Returns the output adapter where the packets are routed to.
    pub fn out_adapter(&self) -> &'a Adapter {
        self.device.adapter(self.entry.out_adapter()).unwrap()
    }
}

/// Uni-directional path from source to destination.
///
/// This describes one uni-directional path from source adapter to destination adapter through the
/// USB4 fabric.
pub struct Path<'a> {
    name: String,
    hops: Vec<Hop<'a>>,
}

impl<'a> Path<'a> {
    fn new(name: &str, hops: Vec<Hop<'a>>) -> Self {
        Self {
            name: String::from(name),
            hops,
        }
    }

    /// Returns descriptive name of this path.
    ///
    /// Can be for example `AUX TX` and so on.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns starting device of this path.
    pub fn src_device(&self) -> &'a Device {
        self.hops[0].device()
    }

    /// Returns the adapter where this path starts.
    pub fn src_adapter(&self) -> &'a Adapter {
        self.hops[0].in_adapter()
    }

    /// Returns ending device of this path.
    pub fn dst_device(&self) -> &'a Device {
        self.hops.iter().last().unwrap().device()
    }

    /// Returns the adapter where this path ends.
    pub fn dst_adapter(&self) -> &'a Adapter {
        self.hops.iter().last().unwrap().out_adapter()
    }

    /// Returns all the segments in this path.
    pub fn hops(&self) -> &[Hop<'_>] {
        &self.hops
    }

    fn dst_hop(&self) -> u16 {
        self.hops.iter().last().unwrap().entry().out_hop()
    }
}

/// Describes one tunnel in the domain.
///
/// A Tunnel is formed from one or more [`Paths`](Path). All these together are then used as
/// "virtual" wire for the underlying native protocol. It is also possible to have "null" tunnels
/// between hosts which allow software traffic to be transferred between them.
pub struct Tunnel<'a> {
    kind: Type,
    paths: Vec<Path<'a>>,
}

impl<'a> Tunnel<'a> {
    /// Discovers all tunnels going through `devices`.
    ///
    /// The devices need to have their adapters and paths read, see [`read_devices()`].
    pub fn discover_all(devices: &'a [Device]) -> Vec<Self> {
        let mut tunnels = Vec::new();

        for device in devices.iter().filter(|d| d.is_router()) {
            for adapter in device.adapters().into_iter().flatten() {
                if adapter.is_valid()
                    && let Some(mut discovered) = Self::discover(device, adapter, devices)
                {
                    tunnels.append(&mut discovered);
                }
            }
        }

        tunnels
    }

    /// Discovers all tunnels starting from source adapter `adapter`.
    ///
    /// The `adapter` must belong to `device` and `devices` must contain all the devices in the
    /// domain or at least the ones that the tunnels pass through.
    pub fn discover(
        device: &'a Device,
        adapter: &'a Adapter,
        devices: &'a [Device],
    ) -> Option<Vec<Self>> {
        // Protocol adapters need to be enabled.
        if adapter.is_protocol() && !adapter.is_enabled() {
            return None;
        }

        match adapter.kind() {
            debugfs::Type::Usb3GxDown => Self::discover_usb3_gx(device, adapter, devices),
            debugfs::Type::Usb3GtDown => Self::discover_usb3_gt(device, adapter, devices),
            debugfs::Type::DisplayPortIn => Self::discover_dp(device, adapter, devices),
            debugfs::Type::PcieDown => Self::discover_pcie(device, adapter, devices),
            debugfs::Type::HostInterface => Self::discover_dma(device, adapter, devices),
            debugfs::Type::Lane if adapter.downstream_xdomain(devices).is_some() => {
                Self::discover_dma(device, adapter, devices)
            }
            _ => None,
        }
    }

    fn discover_usb3_gx(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        devices: &'a [Device],
    ) -> Option<Vec<Self>> {
        let mut paths = Vec::new();

        let down_path = Self::discover_path(
            "USB3 Gen X Down",
            src_device,
            src_adapter,
            USB3_GX_HOPID,
            devices,
        )?;
        let up_path = Self::discover_path(
            "USB3 Gen X Up",
            down_path.dst_device(),
            down_path.dst_adapter(),
            USB3_GX_HOPID,
            devices,
        )?;
        paths.push(down_path);
        paths.push(up_path);

        Some(vec![Self {
            kind: Type::Usb3Gx,
            paths,
        }])
    }

    fn discover_one_usb3_gt(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        index: u16,
        devices: &'a [Device],
    ) -> Option<Self> {
        let mut paths = Vec::new();

        let down_path = Self::discover_path(
            "USB3 Gen T Down",
            src_device,
            src_adapter,
            USB3_GT_HOPID + index,
            devices,
        )?;
        // The Gen T Port Index of the upstream adapter does not need to match the downstream one
        // so continue from the HopID the downstream path ended up in.
        let up_path = Self::discover_path(
            "USB3 Gen T Up",
            down_path.dst_device(),
            down_path.dst_adapter(),
            down_path.dst_hop(),
            devices,
        )?;
        paths.push(down_path);
        paths.push(up_path);

        Some(Self {
            kind: Type::Usb3Gt,
            paths,
        })
    }

    fn discover_usb3_gt(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        devices: &'a [Device],
    ) -> Option<Vec<Self>> {
        let mut tunnels = Vec::new();

        // Each Gen T Port of the adapter may have a tunnel of its own.
        for index in 0..src_adapter.usb3_gt_port_count()? {
            if !src_adapter.usb3_gt_port_is_enabled(index) {
                continue;
            }
            if let Some(tunnel) =
                Self::discover_one_usb3_gt(src_device, src_adapter, index, devices)
            {
                tunnels.push(tunnel);
            }
        }

        Some(tunnels)
    }

    fn discover_dp(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        devices: &'a [Device],
    ) -> Option<Vec<Self>> {
        let mut paths = Vec::new();

        let video_path =
            Self::discover_path("Video", src_device, src_adapter, DP_VIDEO_HOPID, devices)?;
        let aux_tx_path =
            Self::discover_path("AUX TX", src_device, src_adapter, DP_AUX_TX_HOPID, devices)?;
        let aux_rx_path = Self::discover_path(
            "AUX RX",
            aux_tx_path.dst_device(),
            aux_tx_path.dst_adapter(),
            DP_AUX_RX_HOPID,
            devices,
        )?;
        paths.push(video_path);
        paths.push(aux_tx_path);
        paths.push(aux_rx_path);

        Some(vec![Self {
            kind: Type::DisplayPort,
            paths,
        }])
    }

    fn discover_pcie(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        devices: &'a [Device],
    ) -> Option<Vec<Self>> {
        let mut paths = Vec::new();

        let down_path =
            Self::discover_path("PCIe Down", src_device, src_adapter, PCIE_HOPID, devices)?;
        let up_path = Self::discover_path(
            "PCIe Up",
            down_path.dst_device(),
            down_path.dst_adapter(),
            PCIE_HOPID,
            devices,
        )?;
        paths.push(down_path);
        paths.push(up_path);

        Some(vec![Self {
            kind: Type::Pcie,
            paths,
        }])
    }

    fn discover_one_dma(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        hopid: u16,
        devices: &'a [Device],
    ) -> Option<Self> {
        let mut paths = Vec::new();

        let down_path = Self::discover_path("DMA TX", src_device, src_adapter, hopid, devices)?;

        let dst_device = down_path.dst_device();
        let dst_adapter = down_path.dst_adapter();
        let dst_hop = down_path.dst_hop();
        let min_hop = dst_adapter.min_hop()?;
        let max_hop = dst_adapter.max_hop()?;

        paths.push(down_path);

        if src_adapter.kind() == debugfs::Type::HostInterface {
            // Walk the HopIDs of the other end and pick the path that leads back to the HopID we
            // started from.
            for hop in min_hop..=max_hop {
                if let Some(up_path) =
                    Self::discover_path("DMA RX", dst_device, dst_adapter, hop, devices)
                    && up_path.dst_device().route() == src_device.route()
                    && up_path.dst_adapter().adapter() == src_adapter.adapter()
                    && up_path.dst_hop() == hopid
                {
                    paths.push(up_path);
                    break;
                }
            }
        } else if dst_adapter.kind() == debugfs::Type::HostInterface {
            // This is the other direction of a tunnel of this host. It is reported from the host
            // interface side already unless that direction does not exist in which case it is
            // uni-directional tunnel and we report it.
            if let Some(up_path) =
                Self::discover_path("DMA TX", dst_device, dst_adapter, dst_hop, devices)
                && up_path.dst_device().route() == src_device.route()
                && up_path.dst_adapter().adapter() == src_adapter.adapter()
            {
                return None;
            }
        }

        Some(Self {
            kind: Type::Dma,
            paths,
        })
    }

    fn discover_dma(
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        devices: &'a [Device],
    ) -> Option<Vec<Self>> {
        let mut tunnels = Vec::new();

        let min_hop = src_adapter.min_hop()?;
        let max_hop = src_adapter.max_hop()?;

        // We don't have visibility for the rings but look at the host interface path entries and
        // if we find enabled, assume this is DMA tunnel.
        for hopid in min_hop..=max_hop {
            if let Some(tunnel) = Self::discover_one_dma(src_device, src_adapter, hopid, devices) {
                tunnels.push(tunnel);
            }
        }

        Some(tunnels)
    }

    fn discover_path(
        name: &str,
        src_device: &'a Device,
        src_adapter: &'a Adapter,
        in_hop: u16,
        devices: &'a [Device],
    ) -> Option<Path<'a>> {
        let mut in_hop = in_hop;
        let mut adapter = src_adapter;
        let mut device = src_device;
        let mut hops = Vec::new();

        while let Some(path_entry) = adapter.path(in_hop) {
            // Stale entries can lead back to where we have been already.
            if hops.iter().any(|h: &Hop| {
                h.device() == device
                    && h.entry().in_adapter() == path_entry.in_adapter()
                    && h.entry().in_hop() == path_entry.in_hop()
            }) {
                return None;
            }

            let out_adapter = device.adapter(path_entry.out_adapter())?;
            let hop = Hop::new(path_entry, device);
            let out_hop = hop.entry().out_hop();

            hops.push(hop);

            if out_adapter.is_upstream() {
                if let Some(dev) = out_adapter.upstream_device(devices) {
                    adapter = dev.adapter(dev.downstream_adapter(device)?)?;
                    device = dev;
                } else {
                    break;
                }
            } else if let Some(dev) = out_adapter.downstream_device(devices) {
                device = dev;
                adapter = device.adapter(dev.upstream_adapter()?)?;
            } else {
                break;
            }

            in_hop = out_hop;
        }

        if hops.is_empty() {
            return None;
        }

        Some(Path::new(name, hops))
    }

    /// Returns type of this tunnel.
    pub fn kind(&self) -> Type {
        self.kind
    }

    /// Returns starting point of this tunnel.
    pub fn src_device(&self) -> &Device {
        self.paths[0].src_device()
    }

    /// Returns starting adapter of this tunnel.
    pub fn src_adapter(&self) -> &Adapter {
        self.paths[0].src_adapter()
    }

    /// Returns ending point of this tunnel.
    pub fn dst_device(&self) -> &Device {
        self.paths[0].dst_device()
    }

    /// Returns ending adapter of this tunnel.
    pub fn dst_adapter(&self) -> &Adapter {
        self.paths[0].dst_adapter()
    }

    /// Returns the individual paths that make up this tunnel.
    pub fn paths(&self) -> &[Path<'_>] {
        &self.paths
    }

    /// Returns Gen T Port Index of the starting adapter of this tunnel.
    ///
    /// Returns `None` if this is not an [`Usb3Gt`](Type::Usb3Gt) tunnel.
    pub fn usb3_gt_down_index(&self) -> Option<u16> {
        if self.kind != Type::Usb3Gt {
            return None;
        }
        self.paths[0].hops[0]
            .entry()
            .in_hop()
            .checked_sub(USB3_GT_HOPID)
    }

    /// Returns Gen T Port Index of the ending adapter of this tunnel.
    ///
    /// This does not need to match [`usb3_gt_down_index()`](Self::usb3_gt_down_index).
    /// Returns `None` if this is not an [`Usb3Gt`](Type::Usb3Gt) tunnel.
    pub fn usb3_gt_up_index(&self) -> Option<u16> {
        if self.kind != Type::Usb3Gt {
            return None;
        }
        self.paths[0].dst_hop().checked_sub(USB3_GT_HOPID)
    }

    /// Returns direction of this tunnel.
    pub fn direction(&self) -> Direction {
        // Host-to-host tunnel can start and end in the same router.
        if self.src_adapter().kind() == debugfs::Type::HostInterface
            || self.src_device().depth() < self.dst_device().depth()
        {
            Direction::Downstream
        } else {
            Direction::Upstream
        }
    }

    /// If this tunnel is bi-directional.
    ///
    /// All other tunnels except [`Dma`](Type::Dma) are always bi-directional.
    pub fn bidirectional(&self) -> bool {
        self.paths.len() > 1
    }

    /// Returns protocol specific details of this tunnel.
    ///
    /// Returns `Ok(None)` if there is nothing more to tell about this tunnel. USB3 tunnels only have
    /// these if they start from the host router.
    pub fn details(&self) -> Result<Option<Details>> {
        match self.kind {
            Type::Usb3Gx if self.src_device().is_host_router() => self.usb3_gx_details().map(Some),
            Type::Usb3Gt if self.src_device().is_host_router() => self.usb3_gt_details().map(Some),
            Type::DisplayPort => self.dp_details().map(Some),
            _ => Ok(None),
        }
    }

    fn usb3_gx_details(&self) -> Result<Details> {
        let adapter = self.src_adapter();
        let registers = adapter
            .register_by_name("ADP_USB3_GX_CS_2")
            .zip(adapter.register_by_name("ADP_USB3_GX_CS_3"));
        let Some((cs2, cs3)) = registers else {
            return Err(invalid_data(format!(
                "invalid USB3 Gen X Down adapter: {}",
                adapter.adapter()
            )));
        };
        let scale = cs3.field("Scale");

        Ok(Details::Usb3Gx {
            allocated_up: usb3_bw_to_mbps(cs2.field("Allocated Upstream Bandwidth"), scale),
            allocated_down: usb3_bw_to_mbps(cs2.field("Allocated Downstream Bandwidth"), scale),
        })
    }

    fn usb3_gt_details(&self) -> Result<Details> {
        let adapter = self.src_adapter();

        if let Some(down_index) = self.usb3_gt_down_index()
            && let Some(up_index) = self.usb3_gt_up_index()
            && let Some(pcs0) = adapter.usb3_gt_port_cs_0(down_index)
            && let Some(pcs1) = adapter.usb3_gt_port_cs_1(down_index)
        {
            Ok(Details::Usb3Gt {
                down_index,
                up_index,
                host_controller: pcs0.field("USB3 Host Controller Index"),
                port_number: pcs0.field("Gen T Port Number"),
                tx_rate: usb3_gt_link_rate(pcs1, "Active Tx Link Rate"),
                rx_rate: usb3_gt_link_rate(pcs1, "Active Rx Link Rate"),
            })
        } else {
            Err(invalid_data(format!(
                "invalid USB3 Gen T Down adapter: {}",
                adapter.adapter()
            )))
        }
    }

    fn dp_details(&self) -> Result<Details> {
        let adapter = self.src_adapter();
        let Some(dp_status) = adapter.register_by_name("DP_STATUS") else {
            return Err(invalid_data(format!(
                "invalid DisplayPort adapter: {}",
                adapter.adapter()
            )));
        };

        if let Some(cs8) = adapter.register_by_name("ADP_DP_CS_8")
            && cs8.flag("DPME")
        {
            let Some(cs2) = adapter.register_by_name("ADP_DP_CS_2") else {
                return Err(invalid_data(String::from("failed to read ADP_DP_CS_2")));
            };
            let granularity = match cs2.field("GR") {
                0 => 250,
                1 => 500,
                2 => 1000,
                val => return Err(invalid_data(format!("unsupported granularity: {val}"))),
            };

            return Ok(Details::DisplayPortBandwidth {
                group: cs2.field("Group_ID"),
                estimated: cs2.field("Estimated BW") * granularity,
                allocated: dp_status.field("Allocated BW") * granularity,
                requested: cs8.field("Requested BW") * granularity,
            });
        }

        let link_rate = match dp_status.field("Link Rate") {
            0 => 1620,
            1 => 2700,
            2 => 5400,
            3 => 8100,
            4 => 10000,
            5 => 20000,
            6 => 13500,
            val => return Err(invalid_data(format!("unsupported rate: {val}"))),
        };

        Ok(Details::DisplayPort {
            link_rate,
            lanes: dp_status.field("Lane Count"),
        })
    }
}

fn usb3_bw_to_mbps(bw: u32, scale: u32) -> u32 {
    let uframes = (bw as u128 * 512) << scale;
    (uframes * 8000 / 1000000).try_into().unwrap_or(u32::MAX)
}

fn usb3_gt_link_rate(reg: &Register, name: &str) -> String {
    let rate = reg.field(name);

    reg.field_by_name(name)
        .and_then(|f| f.value_name(rate))
        .map_or_else(|| format!("unknown ({rate})"), String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb3_bandwidth() {
        assert_eq!(usb3_bw_to_mbps(0, 0), 0);
        assert_eq!(usb3_bw_to_mbps(220, 0), 901);
        assert_eq!(usb3_bw_to_mbps(220, 1), 1802);
        // Garbage must not overflow.
        assert_eq!(usb3_bw_to_mbps(0xfff, 0x3f), u32::MAX);
    }
}
