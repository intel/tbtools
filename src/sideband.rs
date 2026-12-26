// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

//! Access to the sideband registers of USB4 ports and retimers.
//!
//! The registers are accessed through the kernel `debugfs` interface. Port operations are started
//! by writing the `Opcode` register, so for these the kernel must be compiled with
//! `CONFIG_USB4_DEBUGFS_WRITE=y`.

use crate::{
    Address, Device,
    debugfs::{self, BitField, BitFields, DATA_DIR, Name, State, read_only_problem},
    device::{find_device, saved_error},
    util,
};
use serde_json::Value;
use std::{
    fmt::{self, Display, Write as _},
    fs::{self, OpenOptions},
    io::{Error, ErrorKind, Result, Write},
    ops::RangeInclusive,
    path::{Path, PathBuf},
    str::FromStr,
    sync::LazyLock,
    thread,
    time::{Duration, Instant},
};

static REGISTERS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(
        DATA_DIR
            .get_file("sideband.json")
            .unwrap()
            .contents_utf8()
            .unwrap(),
    )
    .unwrap()
});

const DEBUGFS_SB_REGS: &str = "sb_regs";
const DEBUGFS_REGS: &str = "regs";
const DEBUGFS_MANAGED: &str = "managed";

/// Offset of the `Opcode` register.
pub const OPCODE: u8 = 8;
/// Offset of the `Metadata` register.
pub const METADATA: u8 = 9;
/// Offset of the `Data` register.
pub const DATA: u8 = 18;

const DATA_SIZE: usize = 64;

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long to wait for the link after the port is reset.
const LINK_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the link must stay up before it is used.
const LINK_STABLE: Duration = Duration::from_secs(1);
const LINK_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Registers of a retimer and their sizes. This is the same list the kernel uses.
const RETIMER_REGS: &[(u8, u8)] = &[
    (0, 4),
    (1, 4),
    (2, 4),
    (7, 4),
    (OPCODE, 4),
    (METADATA, 4),
    (13, 4),
    (14, 4),
    (15, 4),
    (DATA, DATA_SIZE as u8),
];

const USB4_PORT_CAP_ID: u16 = 0x06;

const PORT_CS_1: usize = 1;
const PORT_CS_1_LENGTH_SHIFT: u32 = 8;
const PORT_CS_1_TARGET_RETIMER: u32 = 2 << 16;
const PORT_CS_1_RETIMER_INDEX_SHIFT: u32 = 20;
const PORT_CS_1_WNR: u32 = 1 << 24;
const PORT_CS_1_NR: u32 = 1 << 25;
const PORT_CS_1_RC: u32 = 1 << 26;
const PORT_CS_1_PND: u32 = 1 << 31;
const PORT_CS_2: usize = 2;

/// How long single register access can take.
const ACCESS_TIMEOUT: Duration = Duration::from_millis(500);

/// Port operation opcode.
///
/// Can be converted from the FourCC format used in the USB4 spec, or from a hexadecimal number.
/// Any opcode is accepted, including the vendor specific ones.
///
/// # Examples
/// ```
/// use tbtools::sideband::Opcode;
///
/// let opcode: Opcode = "SBER".parse().unwrap();
/// assert_eq!(opcode, Opcode(0x52454253));
/// assert_eq!(opcode, "0x52454253".parse().unwrap());
/// assert_eq!(opcode.to_string(), "SBER");
/// assert!(!opcode.is_vendor_specific());
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Opcode(pub u32);

impl Opcode {
    /// The operation completed successfully.
    const DONE: Self = Self(0);
    /// The operation is supported but failed.
    const ERR: Self = Self(u32::from_le_bytes(*b"ERR "));
    /// The operation is not supported.
    const ONS: Self = Self(u32::from_le_bytes(*b"!CMD"));

    /// Returns `true` if this is in the range reserved for vendor specific operations.
    pub fn is_vendor_specific(&self) -> bool {
        self.0.to_le_bytes()[1].is_ascii_lowercase()
    }

    /// Converts what is in the `Opcode` register when the operation is not running anymore.
    pub(crate) fn completion(&self) -> Option<Completion> {
        match *self {
            Self::DONE => Some(Completion::Success),
            Self::ERR => Some(Completion::Failed),
            Self::ONS => Some(Completion::NotSupported),
            _ => None,
        }
    }
}

impl FromStr for Opcode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        // Four characters is always FourCC even if it happens to be a valid number as well.
        if !s.starts_with("0x")
            && let Ok(bytes) = <[u8; 4]>::try_from(s.as_bytes())
            && bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
        {
            return Ok(Self(u32::from_le_bytes(bytes)));
        }

        util::parse_hex(s)
            .map(Self)
            .ok_or_else(|| format!("invalid opcode {s}"))
    }
}

impl Display for Opcode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.0.to_le_bytes();

        if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            write!(f, "{}", String::from_utf8_lossy(&bytes))
        } else {
            write!(f, "{:#x}", self.0)
        }
    }
}

/// How a port operation completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Completion {
    /// Completed successfully.
    Success,
    /// The operation is supported but it could not be completed.
    Failed,
    /// The operation is not supported.
    NotSupported,
}

#[derive(Clone, Debug)]
struct Metadata {
    name: String,
    fields: Option<Vec<BitField>>,
}

impl Metadata {
    fn lookup(target: &str, offset: u8) -> Option<Self> {
        let desc = REGISTERS.as_array()?.iter().find(|r| {
            r["offset"].as_u64() == Some(offset.into())
                && r.get("target").is_none_or(|t| t.as_str() == Some(target))
        })?;

        Some(Self {
            name: desc["name"].as_str()?.to_string(),
            fields: BitField::parse(desc),
        })
    }
}

/// Single sideband register.
///
/// These are from 3 to 64 bytes long. The bits are numbered from the first bit of the first byte.
#[derive(Clone, Debug)]
pub struct SidebandRegister {
    offset: u8,
    bytes: Vec<u8>,
    metadata: Option<Metadata>,
}

impl SidebandRegister {
    pub(crate) fn new(offset: u8, bytes: Vec<u8>, target: &str) -> Self {
        Self {
            offset,
            bytes,
            metadata: Metadata::lookup(target, offset),
        }
    }

    fn parse_debugfs(line: &str, target: &str) -> Option<Self> {
        let mut values = line.split_ascii_whitespace();
        let offset = util::parse_hex(values.next()?)?;
        // Skips also the registers the kernel reports as not accessible.
        let bytes = values.map(util::parse_hex).collect::<Option<Vec<u8>>>()?;

        if bytes.is_empty() {
            return None;
        }

        Some(Self::new(offset, bytes, target))
    }

    /// Returns register offset in the sideband register space.
    pub fn offset(&self) -> u8 {
        self.offset
    }

    /// Returns contents of the register.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns contents of the register as double words.
    ///
    /// The last one is padded with zeroes if the register size is not multiple of 4.
    pub fn dwords(&self) -> Vec<u32> {
        to_dwords(&self.bytes)
    }

    /// Sets double word `index` of the register.
    pub fn set_dword(&mut self, index: usize, value: u32) -> Result<()> {
        let size = self.bytes.len();
        let start = index * 4;

        if start >= size {
            return Err(invalid_input(format!("{self} does not have {index}")));
        }

        let len = (size - start).min(4);
        let value = value.to_le_bytes();

        if value[len..].iter().any(|b| *b != 0) {
            return Err(invalid_input(format!("value does not fit into {self}")));
        }

        self.bytes[start..start + len].copy_from_slice(&value[..len]);
        Ok(())
    }

    /// Sets field value by name or short name.
    pub fn set_field(&mut self, name: &str, value: u32) -> Result<()> {
        let range = self
            .field_by_name(name)
            .ok_or_else(|| invalid_input(format!("{self} does not have field {name}")))?
            .range()
            .clone();

        if u64::from(value) >> range.len() != 0 {
            return Err(invalid_input(format!("value does not fit into {name}")));
        }

        for (i, bit) in range.enumerate() {
            let (byte, mask) = (usize::from(bit / 8), 1 << (bit % 8));

            if value >> i & 1 != 0 {
                self.bytes[byte] |= mask;
            } else {
                self.bytes[byte] &= !mask;
            }
        }

        Ok(())
    }
}

impl Display for SidebandRegister {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => write!(f, "{name}"),
            None => write!(f, "{:#04x}", self.offset),
        }
    }
}

impl Name for SidebandRegister {
    fn name(&self) -> Option<&str> {
        Some(&self.metadata.as_ref()?.name)
    }
}

impl BitFields<u32> for SidebandRegister {
    fn fields(&self) -> Option<&Vec<BitField>> {
        self.metadata.as_ref()?.fields.as_ref()
    }

    fn field_value(&self, field: &BitField) -> u32 {
        extract_bits(&self.bytes, field.range()) as u32
    }
}

/// Reads registers of the router the USB4 port, or the retimer belongs to. Returns the adapter
/// number as well.
fn read_router(address: &Address) -> Result<(Device, u8)> {
    let (Address::Adapter {
        domain,
        route,
        adapter,
    }
    | Address::Retimer {
        domain,
        route,
        adapter,
        ..
    }) = *address
    else {
        unreachable!();
    };

    let mut device = find_device(&Address::Router { domain, route })?
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "no such device found"))?;
    device.read_adapters()?;

    Ok((device, adapter))
}

/// Registers of the USB4 Port Capability.
#[derive(Debug, PartialEq)]
struct PortCap {
    /// Offset of the first register in the adapter config space.
    base: u16,
    values: Vec<u32>,
}

impl PortCap {
    fn parse_debugfs(regs: &str) -> Option<Self> {
        let mut base = None;
        let mut values = Vec::new();

        for line in regs.lines() {
            // Offset, relative offset, capability ID, vendor specific capability ID and value.
            let columns: Vec<_> = line.split_ascii_whitespace().collect();
            let [offset, relative, cap_id, _, value] = columns[..] else {
                continue;
            };

            if util::parse_hex(cap_id) != Some(USB4_PORT_CAP_ID) {
                continue;
            }
            // All of them need to be there.
            if relative.parse() != Ok(values.len()) {
                return None;
            }
            if values.is_empty() {
                base = util::parse_hex(offset);
            }
            values.push(util::parse_hex(value)?);
        }

        if values.len() < PORT_CS_2 + DATA_SIZE / 4 {
            return None;
        }

        Some(Self {
            base: base?,
            values,
        })
    }

    fn read(path: &Path) -> Result<Self> {
        Self::parse_debugfs(&fs::read_to_string(path)?)
            .ok_or_else(|| Error::other("USB4 port registers are not accessible"))
    }

    /// Waits until the hardware has completed the previous sideband access.
    fn wait(path: &Path) -> Result<Self> {
        let start = Instant::now();

        loop {
            let cap = Self::read(path)?;

            if cap.values[PORT_CS_1] & PORT_CS_1_PND == 0 {
                return Ok(cap);
            }
            if start.elapsed() >= ACCESS_TIMEOUT {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    "sideband register access timed out",
                ));
            }
        }
    }
}

/// Accesses sideband registers of a retimer through the USB4 port it is connected to.
#[derive(Clone, Debug)]
struct PortAccess {
    path: PathBuf,
    base: u16,
    index: u8,
}

impl PortAccess {
    fn new(path: PathBuf, index: u8) -> Result<Self> {
        let base = PortCap::wait(&path)?.base;
        Ok(Self { path, base, index })
    }

    /// Runs single access and returns the USB4 port registers after it.
    ///
    /// Returns `None` if the retimer did not respond.
    fn run(&self, access: &str) -> Result<Option<PortCap>> {
        // The kernel writes all the lines without anything else in the middle.
        OpenOptions::new()
            .write(true)
            .open(&self.path)?
            .write_all(access.as_bytes())?;

        let cap = PortCap::wait(&self.path)?;
        let failed = cap.values[PORT_CS_1] & (PORT_CS_1_NR | PORT_CS_1_RC) != 0;

        Ok((!failed).then_some(cap))
    }

    fn read(&self, offset: u8, size: u8) -> Result<Option<Vec<u8>>> {
        let cap = self.run(&format_port_access(
            self.base, self.index, offset, size, None,
        ))?;

        Ok(cap.map(|cap| {
            cap.values[PORT_CS_2..]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .take(size.into())
                .collect()
        }))
    }

    fn write(&self, offset: u8, bytes: &[u8]) -> Result<()> {
        let size = bytes.len() as u8;
        let access = format_port_access(self.base, self.index, offset, size, Some(bytes));

        match self.run(&access)? {
            Some(_) => Ok(()),
            None => Err(Error::other("retimer does not respond")),
        }
    }
}

fn format_port_access(base: u16, index: u8, offset: u8, size: u8, bytes: Option<&[u8]>) -> String {
    let mut s = String::new();
    let mut line = |reg: usize, value: u32| {
        writeln!(s, "{:#06x} {value:#010x}", usize::from(base) + reg).unwrap();
    };

    for (i, value) in to_dwords(bytes.unwrap_or_default()).into_iter().enumerate() {
        line(PORT_CS_2 + i, value);
    }

    // This starts the access so it must be the last.
    let mut value = PORT_CS_1_PND
        | u32::from(index) << PORT_CS_1_RETIMER_INDEX_SHIFT
        | PORT_CS_1_TARGET_RETIMER
        | u32::from(size) << PORT_CS_1_LENGTH_SHIFT
        | u32::from(offset);
    if bytes.is_some() {
        value |= PORT_CS_1_WNR;
    }
    line(PORT_CS_1, value);

    s
}

#[derive(Clone, Debug)]
enum Access {
    /// Through `sb_regs` of the port or retimer.
    Kernel(PathBuf),
    /// Through the USB4 port because the kernel does not know about the retimer.
    Port(PortAccess),
    /// Part of a saved state so there is no access to the hardware.
    Saved,
}

/// Returns `true` if the kernel connection manager uses the USB4 port, `false` if it was told not
/// to, and `None` if the kernel does not support this for the port.
pub(crate) fn read_managed(port: &Path) -> Option<bool> {
    match fs::read_to_string(port.join(DEBUGFS_MANAGED)).ok()?.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// Sideband registers of a USB4 port or a retimer.
///
/// The kernel does not add retimers of a port that is not managed by its connection manager. These
/// are accessed directly through the USB4 port. In that case nothing else should access the
/// sideband of the port at the same time.
///
/// # Examples
/// Check if a retimer is the last one before the Type-C connector.
/// ```no_run
/// # use std::{io, time::Duration};
/// use tbtools::{Address, sideband::{self, Completion, Opcode}};
///
/// # fn main() -> io::Result<()> {
/// # if let Some(mut device) = tbtools::find_device(&Address::Router { domain: 0, route: 0 })? {
/// // Must be called before accessing adapters.
/// device.read_adapters()?;
///
/// if let Some(adapter) = device.adapter(1) {
///     // Use adapter.sideband() to access registers of the USB4 port itself.
///     let mut sb = adapter.retimer_sideband(1)?;
///     let opcode: Opcode = "LAST".parse().unwrap();
///
///     sb.write(&[
///         (sideband::METADATA, vec![0; 4]),
///         (sideband::OPCODE, opcode.0.to_le_bytes().to_vec()),
///     ])?;
///
///     if sb.wait(opcode, Duration::from_secs(1))? == Completion::Success {
///         sb.read()?;
///         let metadata = sb.register_by_offset(sideband::METADATA).unwrap();
///         println!("last: {}", metadata.dwords()[0] & 1);
///     }
/// }
/// # }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Sideband {
    // Not set if this is part of a saved state.
    address: Option<Address>,
    access: Access,
    port: PathBuf,
    target: &'static str,
    regs: Vec<SidebandRegister>,
}

impl Sideband {
    /// Reads the sideband registers of `address`.
    ///
    /// This must be either lane 0 adapter of a USB4 port, or a retimer.
    pub fn new(address: &Address) -> Result<Self> {
        let root = debugfs::path_buf()?;

        let (target, port, access) = match address {
            Address::Adapter {
                domain,
                route,
                adapter,
            } => {
                let port = root.join(format!("{domain}-{route:x}/port{adapter}"));
                let path = port.join(DEBUGFS_SB_REGS);

                if !path.exists() {
                    return Err(Error::new(
                        ErrorKind::NotFound,
                        format!("adapter {adapter} is not lane 0 adapter of a USB4 port"),
                    ));
                }
                ("port", port, Access::Kernel(path))
            }
            Address::Retimer {
                domain,
                route,
                adapter,
                index,
            } => {
                let port = root.join(format!("{domain}-{route:x}/port{adapter}"));
                let path = root
                    .join(format!("{domain}-{route:x}:{adapter}.{index}"))
                    .join(DEBUGFS_SB_REGS);

                // The kernel removes the retimers in the background so check this first.
                let access = if read_managed(&port) == Some(false) {
                    let access = PortAccess::new(port.join(DEBUGFS_REGS), *index)?;
                    // Only way to find out if there is one.
                    if access.read(0, 4)?.is_none() {
                        return Err(no_retimer());
                    }
                    Access::Port(access)
                } else if path.exists() {
                    Access::Kernel(path)
                } else {
                    return Err(no_retimer());
                };
                ("retimer", port, access)
            }
            _ => {
                return Err(invalid_input(String::from("USB4 port or retimer expected")));
            }
        };

        let mut sideband = Self {
            address: Some(*address),
            access,
            port,
            target,
            regs: Vec::new(),
        };
        sideband.read()?;

        Ok(sideband)
    }

    pub(crate) fn from_saved(retimer: bool, regs: Vec<(u8, Vec<u8>)>) -> Self {
        let target = if retimer { "retimer" } else { "port" };

        Self {
            address: None,
            access: Access::Saved,
            port: PathBuf::new(),
            target,
            regs: regs
                .into_iter()
                .map(|(offset, bytes)| SidebandRegister::new(offset, bytes, target))
                .collect(),
        }
    }

    pub(crate) fn set_saved(&mut self) {
        self.address = None;
        self.access = Access::Saved;
    }

    fn check_access(&self) -> Result<()> {
        match self.access {
            Access::Saved => Err(saved_error()),
            _ => Ok(()),
        }
    }

    /// Returns `true` if these are registers of a retimer.
    pub fn is_retimer(&self) -> bool {
        self.target == "retimer"
    }

    /// Returns `true` if the registers can be written.
    pub fn is_writable(&self) -> bool {
        let path = match &self.access {
            Access::Kernel(path) => path,
            Access::Port(access) => &access.path,
            Access::Saved => return false,
        };
        fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
    }

    /// Returns `true` if the kernel connection manager uses the USB4 port, and `false` if it was
    /// told not to.
    ///
    /// Returns `None` if the kernel does not support this, or it does not apply to the port.
    pub fn is_managed(&self) -> Option<bool> {
        self.check_access().ok()?;
        read_managed(&self.port)
    }

    /// Returns state of lane 0 or 1 of the USB4 port.
    pub(crate) fn lane_state(&self, lane: u8) -> Result<State> {
        let address = self.address.ok_or_else(saved_error)?;
        let (device, adapter) = read_router(&address)?;

        Ok(device
            .adapter(adapter + lane)
            .map_or(State::Unknown, |lane| lane.state()))
    }

    /// Tells the kernel connection manager if it can use the USB4 port.
    ///
    /// This resets the port, and disconnects everything behind it. The link comes back up a bit
    /// later, also when the port is not managed. Retimers must be opened again after this. Fails
    /// if [`is_managed()`](Self::is_managed) returns `None`.
    pub fn set_managed(&self, managed: bool) -> Result<()> {
        self.check_access()?;
        OpenOptions::new()
            .write(true)
            .open(self.port.join(DEBUGFS_MANAGED))?
            .write_all(if managed { b"1" } else { b"0" })
    }

    /// Tells the kernel to leave the USB4 port alone, and waits for the link to come back up.
    ///
    /// This can be used with retimers too. Returns `false` if the link did not come up. This can be
    /// expected if there is test equipment connected. If this fails the port is returned back to
    /// the kernel, otherwise call [`set_managed()`](Self::set_managed) once done.
    pub fn reserve(&mut self) -> Result<bool> {
        let address = self.address.ok_or_else(saved_error)?;
        self.check_writable()?;

        self.set_managed(false)?;
        let result = self.reopen(&address);
        if result.is_err() {
            self.set_managed(true)?;
        }
        result
    }

    fn reopen(&mut self, address: &Address) -> Result<bool> {
        let (mut device, adapter) = read_router(address)?;
        let start = Instant::now();
        let mut up_since = None;
        let link_up = loop {
            let mut up = true;
            for lane in [adapter, adapter + 1] {
                up &= match device.adapter_mut(lane) {
                    Some(lane) => {
                        lane.read_registers()?;
                        lane.state() == State::Cl0
                    }
                    None => false,
                };
            }

            // It can go down again when it is still being initialized.
            if !up {
                up_since = None;
            } else if up_since.get_or_insert_with(Instant::now).elapsed() >= LINK_STABLE {
                break true;
            }
            if !up && start.elapsed() >= LINK_TIMEOUT {
                break false;
            }
            thread::sleep(LINK_POLL_INTERVAL);
        };

        // Retimers respond only when the sideband of the other end is up.
        loop {
            match Self::new(address) {
                Err(_) if start.elapsed() < LINK_TIMEOUT => thread::sleep(LINK_POLL_INTERVAL),
                Err(err) => return Err(err),
                Ok(sideband) => {
                    *self = sideband;
                    return Ok(link_up);
                }
            }
        }
    }

    /// Returns error that tells what is missing if the registers cannot be written.
    pub(crate) fn check_writable(&self) -> Result<()> {
        self.check_access()?;
        if !self.is_writable() {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "sideband registers are not writable, is CONFIG_USB4_DEBUGFS_WRITE=y set?",
            ));
        }
        Ok(())
    }

    /// Reads all the registers again from the hardware.
    ///
    /// If they are part of a saved state this keeps what was saved.
    pub fn read(&mut self) -> Result<()> {
        self.regs = match &self.access {
            Access::Kernel(path) => fs::read_to_string(path)?
                .lines()
                .filter_map(|line| SidebandRegister::parse_debugfs(line, self.target))
                .collect(),
            Access::Port(access) => {
                let mut regs = Vec::new();
                for (offset, size) in RETIMER_REGS {
                    if let Some(bytes) = access.read(*offset, *size)? {
                        regs.push(SidebandRegister::new(*offset, bytes, self.target));
                    }
                }
                regs
            }
            Access::Saved => return Ok(()),
        };
        Ok(())
    }

    /// Reads current opcode from the hardware. Returns `None` if it is not accessible.
    fn read_opcode(&mut self) -> Result<Option<Opcode>> {
        if let Access::Port(access) = &self.access {
            // Reading all of them one by one takes long.
            return Ok(access
                .read(OPCODE, 4)?
                .map(|bytes| Opcode(to_dwords(&bytes)[0])));
        }

        self.read()?;
        Ok(self
            .register_by_offset(OPCODE)
            .map(|reg| Opcode(reg.dwords()[0])))
    }

    /// Returns all registers that are accessible.
    pub fn registers(&self) -> &[SidebandRegister] {
        &self.regs
    }

    /// Returns register by offset.
    pub fn register_by_offset(&self, offset: u8) -> Option<&SidebandRegister> {
        self.regs.iter().find(|r| r.offset == offset)
    }

    /// Returns register by name. The match is case insensitive.
    pub fn register_by_name(&self, name: &str) -> Option<&SidebandRegister> {
        self.regs
            .iter()
            .find(|r| r.name().is_some_and(|n| n.eq_ignore_ascii_case(name)))
    }

    /// Finds register by hexadecimal offset or by name.
    pub fn find(&self, reg: &str) -> Result<&SidebandRegister> {
        match util::parse_hex(reg) {
            Some(offset) => self.register_by_offset(offset),
            None => self.register_by_name(reg),
        }
        .ok_or_else(|| invalid_input(format!("register {reg} not found or not accessible")))
    }

    /// Parses values given by user into a list that can be passed to [`write()`](Self::write).
    ///
    /// Each value is in format `register=value`, `register.field=value` or `register.index=value`
    /// where index is the double word inside the register. For whole registers the value can be a
    /// comma separated list of double words. The order is preserved.
    pub fn parse_values(&self, values: &[String]) -> Result<Vec<(u8, Vec<u8>)>> {
        let mut regs: Vec<SidebandRegister> = Vec::new();
        let mut writes: Vec<(u8, Vec<u8>)> = Vec::new();

        for value in values {
            let (name, value) = value
                .split_once('=')
                .ok_or_else(|| invalid_input(format!("{value} is not in format name=value")))?;
            let (name, field) = match name.split_once('.') {
                Some((name, field)) => (name, Some(field)),
                None => (name, None),
            };

            let offset = self.find(name)?.offset();
            let i = match regs.iter().position(|r| r.offset() == offset) {
                Some(i) => i,
                None => {
                    regs.push(self.find(name)?.clone());
                    regs.len() - 1
                }
            };
            let reg = &mut regs[i];
            let mut len = set_value(reg, field, value)?;

            // Setting several fields of the same register in a row is a single write.
            if let Some((_, bytes)) = writes.pop_if(|(o, _)| *o == offset) {
                len = len.max(bytes.len());
            }
            writes.push((offset, reg.bytes()[..len].to_vec()));
        }

        Ok(writes)
    }

    /// Returns what in writing `regs` is against the USB4 spec. These are the same as for
    /// [`write()`](Self::write).
    pub fn write_problems(&self, regs: &[(u8, Vec<u8>)]) -> Vec<String> {
        let mut problems = Vec::new();

        for (offset, bytes) in regs {
            let Some(reg) = self.register_by_offset(*offset) else {
                continue;
            };
            let changed = |bit: u8| {
                let byte = usize::from(bit / 8);
                bytes
                    .get(byte)
                    .is_some_and(|b| (b ^ reg.bytes[byte]) >> (bit % 8) & 1 != 0)
            };
            let read_only = reg.read_only_fields(&changed);
            if !read_only.is_empty() {
                problems.push(read_only_problem(&reg.to_string(), &read_only));
            }
        }

        problems
    }

    /// Writes registers to the hardware in the given order.
    ///
    /// Each entry is register offset and the bytes to write starting from the beginning of the
    /// register. Everything is passed to the kernel at once so that it does not run its own port
    /// operations in the middle. This is not possible with retimers of a port that is not managed
    /// by the kernel, but there it does not run any.
    pub fn write(&self, regs: &[(u8, Vec<u8>)]) -> Result<()> {
        self.check_writable()?;
        match &self.access {
            Access::Kernel(path) => OpenOptions::new()
                .write(true)
                .open(path)?
                .write_all(format_debugfs(regs).as_bytes()),
            Access::Port(access) => regs
                .iter()
                .try_for_each(|(offset, bytes)| access.write(*offset, bytes)),
            Access::Saved => Err(saved_error()),
        }
    }

    /// Runs port operation and waits for it to complete.
    ///
    /// The rest of the `Data` register is filled with zeroes as the USB4 spec requires. The
    /// completion metadata and data can be read from the registers after this.
    pub fn run(
        &mut self,
        opcode: Opcode,
        metadata: u32,
        data: &[u32],
        timeout: Duration,
    ) -> Result<Completion> {
        let mut bytes: Vec<_> = data.iter().flat_map(|d| d.to_le_bytes()).collect();

        if bytes.len() > DATA_SIZE {
            return Err(invalid_input(String::from("too much data")));
        }
        bytes.resize(DATA_SIZE, 0);

        self.write(&[
            (METADATA, metadata.to_le_bytes().to_vec()),
            (DATA, bytes),
            (OPCODE, opcode.0.to_le_bytes().to_vec()),
        ])?;

        let completion = self.wait(opcode, timeout)?;
        if completion == Completion::Success {
            // Now that it is complete make sure the registers are from after that.
            self.read()?;
        }

        Ok(completion)
    }

    /// Waits for port operation `opcode` to complete.
    ///
    /// Returns [`ErrorKind::TimedOut`] if this takes longer than `timeout`. Call
    /// [`read()`](Self::read) after this to get the completion metadata and data.
    pub fn wait(&mut self, opcode: Opcode, timeout: Duration) -> Result<Completion> {
        self.check_access()?;
        let start = Instant::now();

        loop {
            // It may not be accessible all the time when the operation affects the link.
            if let Some(current) = self.read_opcode()? {
                match current {
                    Opcode::DONE => return Ok(Completion::Success),
                    Opcode::ERR => return Ok(Completion::Failed),
                    Opcode::ONS => return Ok(Completion::NotSupported),
                    current if current != opcode => {
                        return Err(Error::other(format!(
                            "unexpected opcode {current} when waiting for {opcode}"
                        )));
                    }
                    _ => (),
                }
            }

            if start.elapsed() >= timeout {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    format!("operation {opcode} timed out"),
                ));
            }

            thread::sleep(POLL_INTERVAL);
        }
    }
}

/// Returns value of the bits in `range`, counting from the first bit of the first byte.
pub(crate) fn extract_bits(bytes: &[u8], range: &RangeInclusive<u8>) -> u64 {
    range.clone().rev().fold(0, |value, bit| {
        let byte = bytes.get(usize::from(bit / 8)).unwrap_or(&0);
        value << 1 | u64::from(byte >> (bit % 8) & 1)
    })
}

pub(crate) fn invalid_input(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// Applies `value` to `reg` and returns how many bytes need to be written.
fn set_value(reg: &mut SidebandRegister, field: Option<&str>, value: &str) -> Result<usize> {
    let size = reg.bytes().len();
    let parse = |v: &str| {
        util::parse_hex::<u32>(v).ok_or_else(|| invalid_input(format!("invalid value {v}")))
    };

    let len = match field {
        None if reg.offset() == OPCODE => {
            let opcode: Opcode = value.parse().map_err(invalid_input)?;
            reg.set_dword(0, opcode.0)?;
            size
        }
        None => {
            let mut len = 0;
            for (i, v) in value.split(',').enumerate() {
                reg.set_dword(i, parse(v)?)?;
                len = (i + 1) * 4;
            }
            len
        }
        Some(field) => {
            if let Ok(index) = field.parse::<usize>() {
                reg.set_dword(index, parse(value)?)?;
                (index + 1) * 4
            } else {
                reg.set_field(field, parse(value)?)?;
                // The field is known to exist now.
                usize::from(*reg.field_by_name(field).unwrap().range().end()) / 8 + 1
            }
        }
    };

    // Write the short ones always completely.
    Ok(if size <= 4 { size } else { len.min(size) })
}

fn no_retimer() -> Error {
    Error::new(ErrorKind::NotFound, "no such retimer found")
}

/// Converts to double words. The last one is padded with zeroes if needed.
fn to_dwords(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks(4)
        .map(|chunk| {
            let mut dword = [0; 4];
            dword[..chunk.len()].copy_from_slice(chunk);
            u32::from_le_bytes(dword)
        })
        .collect()
}

fn format_debugfs(regs: &[(u8, Vec<u8>)]) -> String {
    let mut s = String::new();

    for (offset, bytes) in regs {
        write!(s, "{offset:#04x}").unwrap();
        for byte in bytes {
            write!(s, " {byte:#04x}").unwrap();
        }
        s.push('\n');
    }

    s
}

#[cfg(test)]
mod test {
    use super::*;

    fn parse(line: &str) -> SidebandRegister {
        SidebandRegister::parse_debugfs(line, "port").unwrap()
    }

    #[test]
    fn metadata() {
        for target in ["port", "retimer"] {
            for offset in [0, 1, 7, 8, 9, 13, 14, 15, 18] {
                assert!(Metadata::lookup(target, offset).is_some());
            }
        }
        assert!(Metadata::lookup("port", 12).is_some());
        assert!(Metadata::lookup("retimer", 12).is_none());
        assert!(Metadata::lookup("port", 2).is_none());
        assert!(Metadata::lookup("retimer", 2).is_some());
    }

    #[test]
    fn skipped_lines() {
        for line in ["# register value", "0x05 <not accessible>", "0x05", ""] {
            assert!(SidebandRegister::parse_debugfs(line, "port").is_none());
        }
    }

    #[test]
    fn fields() {
        let mut reg = parse("0x0c 0x03 0xf3 0x03");

        assert_eq!(reg.name(), Some("Link Configuration"));
        assert_eq!(reg.dwords(), [0x03f303]);
        assert!(reg.flag("Enabling Decision (Lane 1)"));
        assert!(reg.flag("Bonding Support"));
        assert!(reg.flag("TBT3-Compatible Speeds Support"));
        assert!(!reg.flag("Gen 4 Support"));

        reg.set_field("Gen 4 Support", 1).unwrap();
        reg.set_field("Bonding Support", 0).unwrap();
        assert_eq!(reg.bytes(), [0x03, 0xe3, 0x07]);

        assert!(reg.set_field("Gen 4 Support", 2).is_err());
        assert!(reg.set_field("Nope", 0).is_err());
        assert!(reg.set_dword(0, 0x1000000).is_err());
        assert!(reg.set_dword(1, 0).is_err());

        let reg = parse("0x00 0x87 0x80 0x00 0x00");
        assert_eq!(reg.field("Vendor ID"), 0x8087);
        let field = reg.field_by_name("Vendor ID").unwrap();
        assert_eq!(field.value_name(0x8087), Some("Intel"));
        assert_eq!(field.value_name(0xffff), None);
    }

    #[test]
    fn dwords() {
        let mut reg = parse("0x12 0x01 0x02 0x03 0x04 0x05 0x06");

        assert_eq!(reg.dwords(), [0x04030201, 0x0605]);
        reg.set_dword(1, 0xaabb).unwrap();
        assert_eq!(reg.bytes(), [1, 2, 3, 4, 0xbb, 0xaa]);
    }

    #[test]
    fn opcodes() {
        assert_eq!("LAST".parse(), Ok(Opcode(0x5453414c)));
        assert_eq!("0x4E45534C".parse(), Ok(Opcode(0x4e45534c)));
        assert_eq!("0".parse(), Ok(Opcode(0)));
        // Would be a valid number too.
        assert_eq!("FACE".parse(), Ok(Opcode(0x45434146)));
        assert!("LASTS".parse::<Opcode>().is_err());
        assert!("XxYZ".parse::<Opcode>().unwrap().is_vendor_specific());
        assert_eq!(Opcode(0x10).to_string(), "0x10");
    }

    #[test]
    fn write_format() {
        assert_eq!(
            format_debugfs(&[(METADATA, vec![0, 1, 0, 0]), (OPCODE, b"SBER".to_vec())]),
            "0x09 0x00 0x01 0x00 0x00\n0x08 0x53 0x42 0x45 0x52\n"
        );
    }

    #[test]
    fn port_access() {
        assert_eq!(
            format_port_access(0x9c, 1, OPCODE, 4, None),
            "0x009d 0x80120408\n"
        );
        assert_eq!(
            format_port_access(0x9c, 2, DATA, 6, Some(&[1, 2, 3, 4, 5, 6])),
            "0x009e 0x04030201\n0x009f 0x00000605\n0x009d 0x81220612\n"
        );
    }

    #[test]
    fn port_cap() {
        let cap = |count: usize| {
            let mut s = String::from("# offset relative_offset cap_id vs_cap_id value\n");
            s += "0x0000    0 0x00 0x00 0x15ef8087\n0x0036    0 0x01 0x00 0x00000100\n";
            for i in 0..count {
                writeln!(s, "{:#06x} {i:4} 0x06 0x00 {:#010x}", 0x9c + i, i * 2).unwrap();
            }
            s
        };

        let parsed = PortCap::parse_debugfs(&cap(20)).unwrap();
        assert_eq!(parsed.base, 0x9c);
        assert_eq!(parsed.values.len(), 20);
        assert_eq!(parsed.values[PORT_CS_2], 4);

        // Not a USB4 port, or something could not be read.
        assert_eq!(PortCap::parse_debugfs(&cap(0)), None);
        assert_eq!(PortCap::parse_debugfs(&cap(10)), None);
        assert_eq!(
            PortCap::parse_debugfs(
                &cap(20).replace("   2 0x06 0x00 0x00000004", "<not accessible>")
            ),
            None
        );
    }

    fn parse_values(values: &[&str]) -> Result<Vec<(u8, Vec<u8>)>> {
        let sideband = Sideband {
            address: None,
            access: Access::Kernel(PathBuf::new()),
            port: PathBuf::new(),
            target: "port",
            regs: vec![
                parse("0x05 0x05 0x00 0x00 0x00"),
                parse("0x06 0x00 0xaa 0x00 0x00 0x00 0x00"),
                parse("0x08 0x00 0x00 0x00 0x00"),
                parse("0x09 0x00 0x00 0x00 0x00"),
                parse("0x0c 0x03 0xf3 0x03"),
                parse(&format!("0x12{}", " 0xff".repeat(64))),
            ],
        };
        let values: Vec<_> = values.iter().map(|v| v.to_string()).collect();

        sideband.parse_values(&values)
    }

    #[test]
    fn values() {
        // Order is preserved, and only the given part of the long registers is written.
        assert_eq!(
            parse_values(&[
                "Metadata=0x123",
                "Data=0x11,0x22",
                "Data.2=0x33",
                "Opcode=XxYZ"
            ])
            .unwrap(),
            [
                (METADATA, vec![0x23, 1, 0, 0]),
                (DATA, vec![0x11, 0, 0, 0, 0x22, 0, 0, 0, 0x33, 0, 0, 0]),
                (OPCODE, b"XxYZ".to_vec()),
            ]
        );
        // Same register twice but not in a row.
        assert_eq!(
            parse_values(&["9=1", "8=SBER", "metadata=2"]).unwrap(),
            [
                (METADATA, vec![1, 0, 0, 0]),
                (OPCODE, b"SBER".to_vec()),
                (METADATA, vec![2, 0, 0, 0]),
            ]
        );
        // Fields keep rest of the register.
        assert_eq!(
            parse_values(&[
                "Link Configuration.Gen 4 Support=1",
                "Link Configuration.Bonding Support=0",
                "Debug.Debug Capability ID=1",
            ])
            .unwrap(),
            [(12, vec![0x03, 0xe3, 0x07]), (6, vec![1])]
        );
        assert_eq!(
            parse_values(&["Debug Configuration.ESRS23=1", "Debug.ID=1"]).unwrap(),
            [(5, vec![0x15, 0, 0, 0]), (6, vec![1])]
        );
        assert_eq!(
            parse_values(&["Data.1=1"]).unwrap(),
            [(DATA, vec![0xff, 0xff, 0xff, 0xff, 1, 0, 0, 0])]
        );
    }

    #[test]
    fn invalid_values() {
        for value in [
            "Metadata",
            "Metadata=",
            "Metadata=xyz",
            "Metadata=1,2",
            "Nope=1",
            "Data.16=0",
            "Data.Nope=0",
            "Link Configuration=0x1000000",
            "Opcode=TOOLONG",
        ] {
            assert!(parse_values(&[value]).is_err(), "{value}");
        }
    }
}
