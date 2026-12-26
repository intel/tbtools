// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! State of all the devices saved in a file.
//!
//! The state can be captured on one system and then looked at on another one, that does not need to
//! have the hardware. The devices of a saved state work the same way as the ones returned by
//! [`find_devices()`](crate::find_devices), except that they are never read from or written to the
//! hardware.
//!
//! The file is JSON so that it can be used outside of this library too. Each register has the raw
//! value but also the name and the fields if they are known. When the file is read back only the raw
//! values are used, and the fields come from the register descriptions of this library. Registers
//! that could not be read are left out.
//!
//! The sideband registers, trace buffer and kernel log are only there if they were asked for with
//! [`CaptureOptions`]. The sideband registers have the contents as hexadecimal string, starting from
//! the first byte. The trace is in the same text format as the kernel has it, and the log is the
//! same as output of `dmesg -r`. Both are split into lines.
//!
//! The challenge keys of the routers are not saved. The file still has information that identifies
//! the devices, such as their UUIDs, and the trace and the kernel log can have sensitive data.
//!
//! # Examples
//! Save the state of the current system.
//! ```no_run
//! # use std::{fs::File, io};
//! use tbtools::state::State;
//!
//! # fn main() -> io::Result<()> {
//! State::capture()?.write(File::create("state.json")?)?;
//! # Ok(())
//! # }
//! ```
//!
//! List all the PCIe adapters that have their path enabled.
//! ```no_run
//! # use std::{io, path::Path};
//! use tbtools::{debugfs::BitFields, state::State};
//!
//! # fn main() -> io::Result<()> {
//! let state = State::read(Path::new("state.json"))?;
//!
//! for device in state.devices() {
//!     for adapter in device.adapters().into_iter().flatten() {
//!         if let Some(reg) = adapter.register_by_name("ADP_PCIE_CS_0")
//!             && reg.flag("PE")
//!         {
//!             println!("{} adapter {}", device.kernel_name(), adapter.adapter());
//!         }
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use crate::{
    debugfs::{self, Adapter, BitFields, Credits, Name, Register, Type},
    device::{Address, Device, Kind, LinkMode, SecurityLevel, Version, find_devices},
    drom::Drom,
    kmsg,
    sideband::{Sideband, SidebandRegister},
    trace, util,
};
use serde::{Deserialize, Serialize, Serializer};
use std::{
    fs,
    io::{BufWriter, Error, ErrorKind, Read, Result, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

// Increase this only if the older versions cannot read the file anymore. Adding new fields is fine.
const FORMAT: u32 = 1;

#[derive(Deserialize)]
struct Header {
    format: u32,
}

#[derive(Deserialize, Serialize)]
struct SavedState {
    format: u32,
    tbtools: String,
    kernel: String,
    time: i64,
    boot_time: Option<i64>,
    errors: Vec<String>,
    devices: Vec<SavedDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dmesg: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
struct SavedDevice {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    path: PathBuf,
    domain: u32,
    route: u64,
    adapter: u8,
    index: u8,
    vendor: u16,
    device: u16,
    vendor_name: Option<String>,
    device_name: Option<String>,
    unique_id: Option<String>,
    authorized: Option<bool>,
    generation: Option<u8>,
    usb4_version: Option<Version>,
    nvm_version: Option<Version>,
    security: Option<SecurityLevel>,
    iommu_dma_protection: Option<bool>,
    deauthorization: Option<bool>,
    link_mode: Option<LinkMode>,
    rx_speed: Option<u32>,
    rx_lanes: Option<u32>,
    tx_speed: Option<u32>,
    tx_lanes: Option<u32>,
    service_key: Option<String>,
    protocol_id: Option<u32>,
    protocol_version: Option<u32>,
    protocol_revision: Option<u32>,
    protocol_settings: Option<u32>,
    registers: Option<Vec<SavedRegister>>,
    adapters: Option<Vec<SavedAdapter>>,
    /// Hexadecimal string.
    drom: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct SavedAdapter {
    adapter: u8,
    /// Only for the other users, we get this from the registers.
    #[serde(rename = "type", skip_deserializing)]
    kind: String,
    registers: Option<Vec<SavedRegister>>,
    paths: Option<Vec<SavedRegister>>,
    counters: Option<Vec<SavedRegister>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credits: Option<Credits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sideband: Option<Vec<SavedSidebandRegister>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retimers: Vec<SavedRetimer>,
    /// Only the lane 0 adapters have this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    margining: Option<bool>,
    /// What the port and its retimers support, only the lane 0 adapters have this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    margining_caps: Option<Vec<SavedMarginingCaps>>,
}

#[derive(Deserialize, Serialize)]
struct SavedMarginingCaps {
    /// `None` is the port.
    retimer: Option<u8>,
    /// Same as in the kernel.
    values: [u32; 3],
}

#[derive(Deserialize, Serialize)]
struct SavedRetimer {
    index: u8,
    sideband: Vec<SavedSidebandRegister>,
}

#[derive(Deserialize, Serialize)]
struct SavedSidebandRegister {
    offset: u8,
    /// Hexadecimal string, starting from the first byte.
    bytes: String,
    /// Only for the other users.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Only for the other users.
    #[serde(
        skip_deserializing,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_fields"
    )]
    fields: Vec<(String, u32)>,
}

#[derive(Deserialize, Serialize)]
struct SavedRegister {
    offset: u16,
    relative_offset: u16,
    #[serde(default, skip_serializing_if = "is_zero")]
    cap_id: u16,
    #[serde(default, skip_serializing_if = "is_zero")]
    vs_cap_id: u16,
    value: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Only for the other users.
    #[serde(
        skip_deserializing,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_fields"
    )]
    fields: Vec<(String, u32)>,
}

fn is_zero(value: &u16) -> bool {
    *value == 0
}

// Keeps the order of the fields.
fn serialize_fields<S>(
    fields: &[(String, u32)],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_map(fields.iter().map(|(name, value)| (name, value)))
}

fn invalid_data(text: String) -> Error {
    Error::new(ErrorKind::InvalidData, text)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

impl From<&Register> for SavedRegister {
    fn from(reg: &Register) -> Self {
        Self {
            offset: reg.offset(),
            relative_offset: reg.relative_offset(),
            cap_id: reg.cap_id(),
            vs_cap_id: reg.vs_cap_id(),
            value: reg.value(),
            name: reg.name().map(String::from),
            fields: reg
                .fields()
                .into_iter()
                .flatten()
                .map(|f| (f.name().to_string(), reg.field_value(f)))
                .collect(),
        }
    }
}

impl From<SavedRegister> for Register {
    fn from(reg: SavedRegister) -> Self {
        Self::from_saved(
            reg.offset,
            reg.relative_offset,
            reg.cap_id,
            reg.vs_cap_id,
            reg.value,
            reg.name,
        )
    }
}

impl From<&SidebandRegister> for SavedSidebandRegister {
    fn from(reg: &SidebandRegister) -> Self {
        Self {
            offset: reg.offset(),
            bytes: to_hex(reg.bytes()),
            name: reg.name().map(String::from),
            fields: reg
                .fields()
                .into_iter()
                .flatten()
                .map(|f| (f.name().to_string(), reg.field_value(f)))
                .collect(),
        }
    }
}

fn save_sideband(sideband: &Sideband) -> Vec<SavedSidebandRegister> {
    sideband
        .registers()
        .iter()
        .map(SavedSidebandRegister::from)
        .collect()
}

fn load_sideband(retimer: bool, regs: Vec<SavedSidebandRegister>) -> Result<Sideband> {
    let regs = regs
        .into_iter()
        .map(|reg| match from_hex(&reg.bytes) {
            Some(bytes) if !bytes.is_empty() => Ok((reg.offset, bytes)),
            _ => Err(invalid_data(format!(
                "invalid sideband register {:#04x}",
                reg.offset
            ))),
        })
        .collect::<Result<_>>()?;

    Ok(Sideband::from_saved(retimer, regs))
}

fn save_registers(regs: Option<&Vec<Register>>) -> Option<Vec<SavedRegister>> {
    regs.map(|regs| regs.iter().map(SavedRegister::from).collect())
}

fn load_registers(regs: Vec<SavedRegister>) -> Vec<Register> {
    regs.into_iter().map(Register::from).collect()
}

impl From<&Adapter> for SavedAdapter {
    fn from(adapter: &Adapter) -> Self {
        Self {
            adapter: adapter.adapter(),
            kind: adapter.kind().to_string(),
            registers: save_registers(adapter.registers()),
            paths: save_registers(adapter.path_registers()),
            counters: save_registers(adapter.counter_registers()),
            credits: adapter.credits().cloned(),
            sideband: adapter
                .saved_sideband()
                .iter()
                .find(|(retimer, _)| retimer.is_none())
                .map(|(_, sideband)| save_sideband(sideband)),
            retimers: adapter
                .saved_sideband()
                .iter()
                .filter_map(|(retimer, sideband)| {
                    Some(SavedRetimer {
                        index: (*retimer)?,
                        sideband: save_sideband(sideband),
                    })
                })
                .collect(),
            margining: adapter.has_margining().filter(|_| adapter.is_lane0()),
            margining_caps: adapter.saved_margining_caps().map(|caps| {
                caps.iter()
                    .map(|&(retimer, values)| SavedMarginingCaps { retimer, values })
                    .collect()
            }),
        }
    }
}

impl SavedAdapter {
    fn load(self, device: &Device) -> Result<Adapter> {
        let mut adapter = Adapter::new(
            device.domain_index(),
            device.route(),
            device.depth(),
            self.adapter,
            Type::Inactive,
            None,
            device.usb4_version().is_some(),
            device.upstream_adapter() == Some(self.adapter),
        );

        // Finding out the paths needs the adapter registers so this must be first.
        if let Some(regs) = self.registers {
            adapter.set_registers(load_registers(regs))?;
        }
        if let Some(regs) = self.paths {
            adapter.set_path_registers(load_registers(regs));
        }
        if let Some(regs) = self.counters {
            adapter.set_counter_registers(load_registers(regs));
        }
        if let Some(credits) = self.credits {
            adapter.set_credits(credits);
        }
        if let Some(regs) = self.sideband {
            adapter.add_saved_sideband(None, load_sideband(false, regs)?);
        }
        for retimer in self.retimers {
            let sideband = load_sideband(true, retimer.sideband)?;
            adapter.add_saved_sideband(Some(retimer.index), sideband);
        }
        adapter.set_saved_margining(self.margining);
        adapter.set_saved_margining_caps(
            self.margining_caps
                .map(|caps| caps.into_iter().map(|c| (c.retimer, c.values)).collect()),
        );

        Ok(adapter)
    }
}

impl From<&Device> for SavedDevice {
    fn from(device: &Device) -> Self {
        Self {
            name: device.kernel_name(),
            kind: device.kind().to_string(),
            path: device.sysfs_path(),
            domain: device.domain_index(),
            route: device.route(),
            adapter: device.adapter_num(),
            index: device.index(),
            vendor: device.vendor(),
            device: device.device(),
            vendor_name: device.vendor_name(),
            device_name: device.device_name(),
            unique_id: device.unique_id(),
            authorized: device.authorized(),
            generation: device.generation(),
            usb4_version: device.usb4_version(),
            nvm_version: device.nvm_version(),
            security: device.security_level(),
            iommu_dma_protection: device.iommu_dma_protection(),
            deauthorization: device.deauthorization(),
            link_mode: device.link_mode(),
            rx_speed: device.rx_speed(),
            rx_lanes: device.rx_lanes(),
            tx_speed: device.tx_speed(),
            tx_lanes: device.tx_lanes(),
            service_key: device.service_key(),
            protocol_id: device.protocol_id(),
            protocol_version: device.protocol_version(),
            protocol_revision: device.protocol_revision(),
            protocol_settings: device.protocol_settings(),
            registers: save_registers(device.registers()),
            adapters: device
                .adapters()
                .map(|adapters| adapters.iter().map(SavedAdapter::from).collect()),
            drom: device.drom().map(|drom| to_hex(drom.bytes())),
        }
    }
}

impl SavedDevice {
    fn load(self) -> Result<Device> {
        let mut device = Device::new(
            self.name,
            Kind::from(self.kind.as_str()),
            self.domain,
            self.route,
            self.adapter,
            self.index,
            self.vendor,
            self.device,
            self.device_name,
            self.vendor_name,
            self.authorized,
            self.unique_id,
            self.generation,
            self.security,
            self.iommu_dma_protection,
            self.deauthorization,
            self.usb4_version,
            self.rx_speed,
            self.rx_lanes,
            self.tx_speed,
            self.tx_lanes,
            self.nvm_version,
            None,
            self.service_key,
            self.protocol_id,
            self.protocol_version,
            self.protocol_revision,
            self.protocol_settings,
            self.path,
        );
        device.set_saved(self.link_mode);

        if let Some(regs) = self.registers {
            device.set_registers(load_registers(regs))?;
        }
        if let Some(adapters) = self.adapters {
            let adapters = adapters
                .into_iter()
                .map(|adapter| adapter.load(&device))
                .collect::<Result<_>>()?;
            device.adapters = Some(adapters);
        }
        if let Some(drom) = self.drom {
            let bytes = from_hex(&drom).ok_or_else(|| invalid_data("invalid DROM".to_string()))?;
            let adapters = device.adapters().map_or(&[][..], Vec::as_slice);
            device.drom = Some(Drom::parse(&bytes, adapters)?);
        }

        Ok(device)
    }
}

/// What to include in the state in addition to the devices and their registers.
///
/// # Examples
/// ```no_run
/// # use std::io;
/// use tbtools::state::{CaptureOptions, State};
///
/// # fn main() -> io::Result<()> {
/// let state = State::capture_with(&CaptureOptions {
///     trace: true,
///     ..Default::default()
/// })?;
///
/// for entry in state.trace().into_iter().flatten() {
///     println!("{} route {:x}", entry.pdf(), entry.route());
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureOptions {
    /// Sideband registers of the USB4 ports and their retimers.
    ///
    /// Unlike the other registers, reading these from the retimers causes transactions on the
    /// sideband channel.
    pub sideband: bool,
    /// Current trace buffer. `tracefs` must be mounted, see [`trace::mount()`].
    ///
    /// This is read before anything else so it does not have the traffic caused by reading the
    /// registers.
    pub trace: bool,
    /// Kernel log. This is all of it, not just the messages from the Thunderbolt/USB4 driver.
    pub dmesg: bool,
}

impl CaptureOptions {
    /// Returns options that include everything.
    pub fn all() -> Self {
        Self {
            sideband: true,
            trace: true,
            dmesg: true,
        }
    }
}

/// State of all the devices at some point of time.
#[derive(Clone, Debug)]
pub struct State {
    tbtools: String,
    kernel: String,
    time: i64,
    boot_time: Option<i64>,
    errors: Vec<String>,
    devices: Vec<Device>,
    trace: Option<String>,
    dmesg: Option<Vec<kmsg::Message>>,
}

impl State {
    /// Captures state of all the devices of this system.
    ///
    /// Reads all the registers and DROMs so this may take several seconds. User must be `root` and
    /// `debugfs` must be mounted. If something cannot be read it is left out and added to
    /// [`errors()`](Self::errors).
    ///
    /// This does not include everything, see [`capture_with()`](Self::capture_with).
    pub fn capture() -> Result<Self> {
        Self::capture_with(&CaptureOptions::default())
    }

    /// Same as [`capture()`](Self::capture) but includes also what is selected in `options`.
    pub fn capture_with(options: &CaptureOptions) -> Result<Self> {
        let mut errors = Vec::new();

        // These must be first because accessing the devices can add more entries.
        let dmesg = if options.dmesg {
            kmsg::live()
                .map_err(|err| errors.push(format!("kernel log: {err}")))
                .ok()
        } else {
            None
        };
        let trace = if options.trace {
            Self::capture_trace()
                .map_err(|err| errors.push(format!("trace: {err}")))
                .ok()
        } else {
            None
        };

        let mut devices = find_devices(None)?;
        let retimers: Vec<_> = devices
            .iter()
            .filter(|d| options.sideband && d.kind() == Kind::Retimer)
            .map(|d| (d.domain_index(), d.route(), d.adapter_num(), d.index()))
            .collect();

        // Fail early if there is no access to debugfs.
        debugfs::path_buf()?;

        for device in &mut devices {
            // Needs to be read before the device is marked as saved.
            let link_mode = device.link_mode();

            if device.is_router() {
                Self::capture_router(device, &mut errors);
                if options.sideband {
                    Self::capture_sideband(device, &retimers, &mut errors);
                }
                for adapter in device.adapters_mut().into_iter().flatten() {
                    adapter.set_saved();
                }
            }
            device.set_saved(link_mode);
        }

        Ok(Self {
            tbtools: env!("CARGO_PKG_VERSION").to_string(),
            kernel: fs::read_to_string("/proc/sys/kernel/osrelease")?
                .trim()
                .to_string(),
            time: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |time| time.as_secs() as i64),
            boot_time: util::system_boot_time().ok().map(|time| time.tv_sec()),
            errors,
            devices,
            trace,
            dmesg,
        })
    }

    fn capture_trace() -> Result<String> {
        let mut bytes = Vec::new();
        trace::live_reader()?.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn capture_router(device: &mut Device, errors: &mut Vec<String>) {
        let name = device.kernel_name();

        // This reads the adapters too so do it before reading the paths.
        let drom = device.read_drom();

        if let Err(err) = device.read_adapters_cached() {
            errors.push(format!("{name}: {err}"));
            return;
        }
        // Not all the kernels and routers have it.
        if let Err(err) = drom
            && err.kind() != ErrorKind::NotFound
        {
            errors.push(format!("{name} DROM: {err}"));
        }

        for adapter in device.adapters_mut().into_iter().flatten() {
            if adapter.is_valid() {
                for (what, result) in [
                    ("paths", adapter.read_paths()),
                    ("counters", adapter.read_counters()),
                    ("credits", adapter.read_credits()),
                ] {
                    if let Err(err) = result
                        && err.kind() != ErrorKind::NotFound
                    {
                        errors.push(format!(
                            "{name} adapter {} {what}: {err}",
                            adapter.adapter()
                        ));
                    }
                }
            }
        }
    }

    fn capture_sideband(
        device: &mut Device,
        retimers: &[(u32, u64, u8, u8)],
        errors: &mut Vec<String>,
    ) {
        let name = device.kernel_name();
        let (domain, route) = (device.domain_index(), device.route());

        for adapter in device.adapters_mut().into_iter().flatten() {
            if !adapter.has_sideband() {
                continue;
            }

            let port = adapter.adapter();

            match adapter.sideband() {
                Ok(sideband) => adapter.add_saved_sideband(None, sideband),
                Err(err) => errors.push(format!("{name} adapter {port} sideband: {err}")),
            }

            for index in retimers
                .iter()
                .filter(|(d, r, a, _)| (*d, *r, *a) == (domain, route, port))
                .map(|(_, _, _, index)| *index)
            {
                match adapter.retimer_sideband(index) {
                    Ok(sideband) => adapter.add_saved_sideband(Some(index), sideband),
                    Err(err) => errors.push(format!("{name}:{port}.{index} sideband: {err}")),
                }
            }
        }
    }

    /// Reads the state from file `path`.
    pub fn read(path: &Path) -> Result<Self> {
        Self::parse(&fs::read_to_string(path)?)
    }

    /// Parses the state from contents of the file.
    pub fn parse(contents: &str) -> Result<Self> {
        // Check this first because the rest can be different.
        let header: Header = serde_json::from_str(contents)
            .map_err(|err| invalid_data(format!("not a saved state: {err}")))?;
        if header.format != FORMAT {
            return Err(invalid_data(format!(
                "unsupported state format {}",
                header.format
            )));
        }

        let state: SavedState = serde_json::from_str(contents)
            .map_err(|err| invalid_data(format!("invalid state: {err}")))?;

        let devices = state
            .devices
            .into_iter()
            .map(|device| {
                let name = device.name.clone();
                device
                    .load()
                    .map_err(|err| invalid_data(format!("{name}: {err}")))
            })
            .collect::<Result<_>>()?;

        Ok(Self {
            tbtools: state.tbtools,
            kernel: state.kernel,
            time: state.time,
            boot_time: state.boot_time,
            errors: state.errors,
            devices,
            trace: state.trace.map(|lines| lines.join("\n")),
            dmesg: state.dmesg.map(|lines| kmsg::parse(&lines.join("\n"))),
        })
    }

    /// Writes the state to `out`.
    pub fn write<W: Write>(&self, out: W) -> Result<()> {
        let state = SavedState {
            format: FORMAT,
            tbtools: self.tbtools.clone(),
            kernel: self.kernel.clone(),
            time: self.time,
            boot_time: self.boot_time,
            errors: self.errors.clone(),
            devices: self.devices.iter().map(SavedDevice::from).collect(),
            trace: self
                .trace
                .as_ref()
                .map(|trace| trace.lines().map(String::from).collect()),
            dmesg: self.dmesg.as_ref().map(|messages| {
                messages
                    .iter()
                    .flat_map(|m| m.format().lines().map(String::from).collect::<Vec<_>>())
                    .collect()
            }),
        };
        let mut out = BufWriter::new(out);

        serde_json::to_writer(&mut out, &state)?;
        writeln!(out)?;
        out.flush()
    }

    /// Returns all the devices in the same order as [`find_devices()`](crate::find_devices).
    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    /// Finds a given device in the same way as [`find_device()`](crate::find_device).
    pub fn find_device(&self, address: &Address) -> Option<&Device> {
        self.devices.iter().find(|d| match *address {
            Address::Domain { domain } => d.is_domain() && d.domain_index() == u32::from(domain),
            Address::Router { domain, route } | Address::Adapter { domain, route, .. } => {
                d.is_router() && d.domain_index() == u32::from(domain) && d.route() == route
            }
            Address::Xdomain { domain, route } => {
                d.is_xdomain() && d.domain_index() == u32::from(domain) && d.route() == route
            }
            Address::Retimer {
                domain,
                route,
                adapter,
                index,
            } => {
                d.kind() == Kind::Retimer
                    && d.domain_index() == u32::from(domain)
                    && d.route() == route
                    && d.adapter_num() == adapter
                    && d.index() == index
            }
            Address::Service {
                domain,
                route,
                index,
            } => {
                d.kind() == Kind::Service
                    && d.domain_index() == u32::from(domain)
                    && d.route() == route
                    && d.index() == index
            }
        })
    }

    /// Returns the saved sideband registers in the same way as [`Sideband::new()`].
    pub fn sideband(&self, address: &Address) -> Result<Sideband> {
        let (domain, route, adapter, retimer) = match *address {
            Address::Adapter {
                domain,
                route,
                adapter,
            } => (domain, route, adapter, None),
            Address::Retimer {
                domain,
                route,
                adapter,
                index,
            } => (domain, route, adapter, Some(index)),
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "USB4 port or retimer expected",
                ));
            }
        };

        let adapter = self
            .find_device(&Address::Router { domain, route })
            .and_then(|device| device.adapter(adapter))
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "no such adapter found"))?;

        match retimer {
            Some(index) => adapter.retimer_sideband(index),
            None => adapter.sideband(),
        }
    }

    /// Consumes the state and returns the devices.
    pub fn into_devices(self) -> Vec<Device> {
        self.devices
    }

    /// Returns version of the library that captured the state.
    pub fn tbtools(&self) -> &str {
        &self.tbtools
    }

    /// Returns release of the kernel the state was captured on.
    pub fn kernel(&self) -> &str {
        &self.kernel
    }

    /// Returns seconds since the Unix epoch when the state was captured.
    pub fn time(&self) -> i64 {
        self.time
    }

    /// Returns when the system was booted, in seconds since the Unix epoch.
    ///
    /// Timestamps of the trace and the kernel log are relative to this.
    pub fn boot_time(&self) -> Option<i64> {
        self.boot_time
    }

    /// Returns the saved trace buffer in the same way as [`trace::live_buffer()`].
    ///
    /// Returns `None` if it was not included in the state.
    pub fn trace(&self) -> Option<trace::Buffer<&[u8]>> {
        let trace = self.trace.as_ref()?;
        Some(trace::Buffer::from_reader(trace.as_bytes()))
    }

    /// Returns the saved trace buffer as text, in the format of the kernel.
    pub fn trace_text(&self) -> Option<&str> {
        self.trace.as_deref()
    }

    /// Returns the saved kernel log in the same way as [`kmsg::live()`].
    ///
    /// Returns `None` if it was not included in the state.
    pub fn dmesg(&self) -> Option<&[kmsg::Message]> {
        self.dmesg.as_deref()
    }

    /// Returns descriptions of what could not be read when the state was captured.
    pub fn errors(&self) -> &[String] {
        &self.errors
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use serde_json::{Value, json};

    fn regs(values: &[(u16, u16, u16, u32)]) -> Value {
        values
            .iter()
            .map(|(offset, relative_offset, cap_id, value)| {
                json!({
                    "offset": offset,
                    "relative_offset": relative_offset,
                    "cap_id": cap_id,
                    "value": value,
                })
            })
            .collect()
    }

    fn state() -> Value {
        json!({
            "format": 1,
            "tbtools": "0.8.0",
            "kernel": "7.1.0",
            "time": 1_798_272_000,
            "errors": ["0-1 adapter 9 counters: some error"],
            "devices": [{
                "name": "0-1",
                "type": "thunderbolt_device",
                "path": "/sys/devices/domain0/0-0/0-1",
                "domain": 0,
                "route": 1,
                "adapter": 0,
                "index": 0,
                "vendor": 0x8087,
                "device": 0x1234,
                "generation": 4,
                "usb4_version": { "major": 2, "minor": 0 },
                "link_mode": "thunderbolt",
                "registers": regs(&[
                    (0, 0, 0, 0x5786_8087),
                    (1, 1, 0, 0x8415_c16b),
                    (2, 2, 0, 0x0000_0001),
                    (3, 3, 0, 0x8000_0000),
                ]),
                "adapters": [{
                    "adapter": 1,
                    "registers": regs(&[
                        (0, 0, 0, 0x5780_0000),
                        (1, 1, 0, 0x0008_040a),
                        (2, 2, 0, 0x0100_0001),
                        (0x36, 0, 1, 0x1cfe_01c0),
                        (0x37, 1, 1, 0x4824_0c3e),
                    ]),
                    "paths": regs(&[
                        (0x10, 0, 0, 0x8028_a008),
                        (0x11, 1, 0, 0x017f_f302),
                    ]),
                    "credits": {
                        "pools": [{ "name": "common", "used": 56, "total": 118 }],
                        "shared": { "pool": "common", "credits": 14, "users": 3, "paths": 3 },
                    },
                }, {
                    "adapter": 9,
                    "registers": regs(&[
                        (0, 0, 0, 0x5780_0000),
                        (2, 2, 0, 0x0110_0102),
                    ]),
                }, {
                    "adapter": 13,
                }],
            }],
        })
    }

    fn check(state: &State) {
        assert_eq!(state.kernel(), "7.1.0");
        assert_eq!(state.errors().len(), 1);
        assert_eq!(state.devices().len(), 1);

        let device = &state.devices()[0];
        assert!(device.is_saved());
        assert!(device.is_device_router());
        assert_eq!(device.link_mode(), Some(LinkMode::Thunderbolt));
        let cs_0 = device.register_by_name("ROUTER_CS_0").unwrap();
        assert_eq!(cs_0.field("Vendor ID"), 0x8087);
        assert_eq!(device.upstream_adapter(), Some(1));

        let adapter = device.adapter(1).unwrap();
        assert_eq!(adapter.kind(), Type::Lane);
        assert!(adapter.is_upstream());
        assert_eq!(
            adapter.state(),
            debugfs::State::Cl0,
            "state comes from the capability registers"
        );
        let path = adapter.path(8).unwrap();
        assert_eq!((path.out_adapter(), path.out_hop()), (20, 8));
        let credits = adapter.credits().unwrap();
        assert_eq!(credits.pools()[0].used(), 56);
        assert_eq!(credits.shared().unwrap().pool(), Some("common"));
        assert!(device.adapter(9).unwrap().credits().is_none());

        assert_eq!(device.adapter(9).unwrap().kind(), Type::PcieUp);
        assert!(device.adapter(13).unwrap().registers().is_none());
    }

    #[test]
    fn read_write() {
        let state = State::parse(&state().to_string()).unwrap();
        check(&state);

        let mut out = Vec::new();
        state.write(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        check(&State::parse(&out).unwrap());

        // Other users need the names too.
        let value: Value = serde_json::from_str(&out).unwrap();
        let device = &value["devices"][0];
        assert_eq!(device["registers"][0]["name"], "ROUTER_CS_0");
        assert_eq!(device["registers"][0]["fields"]["Vendor ID"], 0x8087);
        assert_eq!(device["adapters"][0]["type"], "Lane");
    }

    #[test]
    fn find_device() {
        let state = State::parse(&state().to_string()).unwrap();
        let find = |address| state.find_device(&address).map(Device::kernel_name);

        let route = 1;
        assert_eq!(
            find(Address::Router { domain: 0, route }).as_deref(),
            Some("0-1")
        );
        assert!(find(Address::Router { domain: 1, route }).is_none());
        assert!(
            find(Address::Router {
                domain: 0,
                route: 0
            })
            .is_none()
        );
        assert!(find(Address::Xdomain { domain: 0, route }).is_none());
        assert!(find(Address::Domain { domain: 0 }).is_none());

        // Returns the router of the adapter.
        assert_eq!(
            find(Address::Adapter {
                domain: 0,
                route,
                adapter: 1
            })
            .as_deref(),
            Some("0-1")
        );
        assert!(
            find(Address::Service {
                domain: 0,
                route,
                index: 0
            })
            .is_none()
        );
    }

    #[test]
    fn no_hardware_access() {
        let mut device = State::parse(&state().to_string())
            .unwrap()
            .into_devices()
            .remove(0);

        // These keep what was saved.
        device.read_registers().unwrap();
        device.read_adapters().unwrap();
        assert!(device.registers().is_some());
        assert_eq!(device.read_drom().unwrap_err().kind(), ErrorKind::NotFound);

        assert!(!device.registers_writable());
        assert!(device.udev().is_err());
        assert!(device.write_changed().is_err());
        assert!(
            device
                .run_operation(0x22, Some(0), &[], std::time::Duration::ZERO)
                .is_err()
        );

        let adapter = device.adapter_mut(1).unwrap();
        adapter.read_registers().unwrap();
        adapter.read_paths().unwrap();
        assert!(adapter.path(8).is_some());
        adapter.read_credits().unwrap();
        assert!(adapter.credits().is_some());
        assert!(adapter.read_counters().is_err());
        assert!(adapter.clear_counters().is_err());
        assert!(adapter.write_changed().is_err());
        assert!(!adapter.has_sideband());
        assert!(adapter.sideband().is_err());
        assert!(adapter.retimer_sideband(1).is_err());
    }

    #[test]
    fn margining_caps() {
        let old = State::parse(&state().to_string()).unwrap();
        let adapter = old.devices()[0].adapter(1).unwrap();
        assert!(adapter.margining_caps(None).is_err());
        let adapter = old.devices()[0].adapter(9).unwrap();
        assert!(adapter.margining_caps(None).unwrap().is_none());

        let mut state = state();
        // The first retimer does not have time margining, and the second does not have anything.
        state["devices"][0]["adapters"][0]["margining_caps"] = json!([
            {"retimer": null, "values": [0x23, 0, 0]},
            {"retimer": 1, "values": [0x1, 0, 0]},
            {"retimer": 2, "values": [0, 0, 0]},
        ]);
        let mut out = Vec::new();
        State::parse(&state.to_string())
            .unwrap()
            .write(&mut out)
            .unwrap();
        let state = State::parse(std::str::from_utf8(&out).unwrap()).unwrap();
        let adapter = state.devices()[0].adapter(1).unwrap();
        let caps = adapter.margining_caps(None).unwrap().unwrap();
        assert!(caps.hardware && caps.software && caps.time.is_some());
        assert!(
            adapter
                .margining_caps(Some(1))
                .unwrap()
                .unwrap()
                .time
                .is_none()
        );
        assert!(adapter.margining_caps(Some(2)).unwrap().is_none());
        assert!(adapter.margining_caps(Some(3)).unwrap().is_none());
    }

    #[test]
    fn margining() {
        // Earlier versions did not save this.
        let old = State::parse(&state().to_string()).unwrap();
        assert_eq!(old.devices()[0].adapter(1).unwrap().has_margining(), None);
        assert_eq!(
            old.devices()[0].adapter(9).unwrap().has_margining(),
            Some(false)
        );

        for value in [true, false] {
            let mut state = state();
            state["devices"][0]["adapters"][0]["margining"] = json!(value);

            let mut out = Vec::new();
            let state = State::parse(&state.to_string()).unwrap();
            state.write(&mut out).unwrap();
            let state = State::parse(std::str::from_utf8(&out).unwrap()).unwrap();
            let adapter = state.devices()[0].adapter(1).unwrap();
            assert_eq!(adapter.has_margining(), Some(value));
            // No access to the hardware.
            assert!(adapter.margining(None).is_err());

            let out: Value = serde_json::from_slice(&out).unwrap();
            for adapter in out["devices"][0]["adapters"].as_array().unwrap() {
                let adapter = adapter.as_object().unwrap();
                assert_eq!(adapter.contains_key("margining"), adapter["adapter"] == 1);
            }
        }
    }

    #[test]
    fn sideband() {
        let port = Address::Adapter {
            domain: 0,
            route: 1,
            adapter: 1,
        };
        let retimer = |index| Address::Retimer {
            domain: 0,
            route: 1,
            adapter: 1,
            index,
        };

        // Not saved by default.
        let without = State::parse(&state().to_string()).unwrap();
        assert_eq!(
            without.sideband(&port).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let mut out = Vec::new();
        without.write(&mut out).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        let adapter = out["devices"][0]["adapters"][0].as_object().unwrap();
        assert!(!adapter.contains_key("sideband") && !adapter.contains_key("retimers"));

        let mut state = state();
        let adapter = &mut state["devices"][0]["adapters"][0];
        adapter["sideband"] = json!([
            { "offset": 0, "bytes": "87800000" },
            { "offset": 12, "bytes": "03f303" },
        ]);
        adapter["retimers"] = json!([
            { "index": 2, "sideband": [{ "offset": 0, "bytes": "86800000" }] },
        ]);

        let mut out = Vec::new();
        let state = State::parse(&state.to_string()).unwrap();
        state.write(&mut out).unwrap();
        let mut value: Value = serde_json::from_slice(&out).unwrap();
        let state = State::parse(&value.to_string()).unwrap();

        let mut sideband = state.sideband(&port).unwrap();
        assert!(!sideband.is_retimer());
        sideband.read().unwrap();
        let reg = sideband.register_by_name("Link Configuration").unwrap();
        assert_eq!(reg.bytes(), [0x03, 0xf3, 0x03]);
        assert!(state.devices()[0].adapter(1).unwrap().has_sideband());
        assert!(!state.devices()[0].adapter(9).unwrap().has_sideband());

        // No access to the hardware.
        let opcode = "LAST".parse().unwrap();
        let timeout = std::time::Duration::ZERO;
        assert!(!sideband.is_writable());
        assert!(sideband.is_managed().is_none());
        assert!(sideband.set_managed(true).is_err());
        assert!(sideband.write(&[(8, vec![0; 4])]).is_err());
        assert!(sideband.run(opcode, 0, &[], timeout).is_err());
        let err = sideband.wait(opcode, timeout).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);

        let sideband = state.sideband(&retimer(2)).unwrap();
        assert!(sideband.is_retimer());
        assert_eq!(sideband.find("0").unwrap().field("Vendor ID"), 0x8086);
        assert!(state.sideband(&retimer(1)).is_err());

        let saved = &mut value["devices"][0]["adapters"][0]["sideband"][1];
        assert_eq!(saved["name"], "Link Configuration");
        assert_eq!(saved["fields"]["Bonding Support"], 1);
        for invalid in ["", "0", "0x"] {
            value["devices"][0]["adapters"][0]["sideband"][1]["bytes"] = json!(invalid);
            assert!(State::parse(&value.to_string()).is_err());
        }
    }

    #[test]
    fn trace() {
        let without = State::parse(&state().to_string()).unwrap();
        assert!(without.trace().is_none());
        assert!(without.boot_time().is_none());
        let mut out = Vec::new();
        without.write(&mut out).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert!(!out.as_object().unwrap().contains_key("trace"));

        let lines = json!([
            "# tracer: nop",
            "# entries-in-buffer/entries-written: 2/5   #P:14",
            " kworker/0:1-10 [000] .....    59.259896: tb_tx: type=TB_CFG_PKG_READ, size=3, domain=0, \
             route=1, offset=0x1, len=1, port=0, config=0x2, seq=0, \
             data=[0x00000000, 0x00000001, 0x04002001]",
            " kworker/0:1-10 [000] .....    59.260001: something: \"else\" \\ here",
        ]);
        let mut state = state();
        state["boot_time"] = json!(1_798_200_000);
        state["trace"] = lines.clone();

        let mut out = Vec::new();
        let state = State::parse(&state.to_string()).unwrap();
        state.write(&mut out).unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["trace"], lines, "nothing is lost");

        let state = State::parse(&value.to_string()).unwrap();
        assert_eq!(state.boot_time(), Some(1_798_200_000));
        let mut trace = state.trace().unwrap();
        let records: Vec<_> = trace.records().collect();
        assert_eq!(trace.written(), Some((2, 5)));
        assert_eq!(records.len(), 2);

        let trace::Record::Control(entry) = &records[0] else {
            panic!("control packet expected");
        };
        // Must not try to read anything from the hardware.
        let mut devices = state.into_devices();
        let device = trace::find_device(&mut devices, entry).unwrap().unwrap();
        assert_eq!(
            device.register_by_offset(1).unwrap().name(),
            Some("ROUTER_CS_1")
        );

        devices[0].adapters = None;
        assert!(trace::find_device(&mut devices, entry).unwrap().is_some());
    }

    #[test]
    fn dmesg() {
        let without = State::parse(&state().to_string()).unwrap();
        assert!(without.dmesg().is_none());

        let lines = json!([
            "<6>[    1.000002] thunderbolt 0-1: new device found",
            "<4>[    2.000000] first",
            "second",
        ]);
        let mut state = state();
        state["dmesg"] = lines.clone();

        let mut out = Vec::new();
        let state = State::parse(&state.to_string()).unwrap();
        state.write(&mut out).unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["dmesg"], lines);

        let messages = state.dmesg().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].level(), Some(6));
        assert_eq!(messages[1].text(), "first\nsecond");
    }

    #[test]
    fn unknown_register_name() {
        let mut state = state();
        let regs = &mut state["devices"][0]["registers"];
        // The name is only used if we don't have one.
        regs[0]["name"] = json!("OTHER_NAME");
        regs.as_array_mut().unwrap().push(json!({
            "offset": 0x500, "relative_offset": 0x40, "cap_id": 5, "vs_cap_id": 0xee,
            "value": 1, "name": "VENDOR_NAME",
        }));

        let state = State::parse(&state.to_string()).unwrap();
        let device = &state.devices()[0];
        assert!(device.register_by_name("OTHER_NAME").is_none());
        assert_eq!(device.register_by_name("VENDOR_NAME").unwrap().value(), 1);
    }

    #[test]
    fn invalid() {
        let mut newer = state();
        newer["format"] = json!(2);
        newer["devices"] = json!("something else");
        let err = State::parse(&newer.to_string()).unwrap_err();
        assert_eq!(err.to_string(), "unsupported state format 2");

        assert!(State::parse("").is_err());
        assert!(State::parse("{}").is_err());

        let mut drom = state();
        drom["devices"][0]["drom"] = json!("0x");
        assert!(State::parse(&drom.to_string()).is_err());
    }

    #[test]
    fn hex() {
        assert_eq!(to_hex(&[0, 0x1f, 0xff]), "001fff");
        assert_eq!(from_hex("001fff").unwrap(), [0, 0x1f, 0xff]);
        assert!(from_hex("001").is_none());
        assert!(from_hex("å").is_none());
    }
}
