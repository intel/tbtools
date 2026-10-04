// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

//! Implements register read and write support through kernel `debugfs` interface.
//!
//! For certain functionality, such as writing of the registers, to be available the kernel must be
//! compiled with `CONFIG_USB4_DEBUGFS_WRITE=y` and possibly with
//! `CONFIG_USB4_DEBUGFS_MARGINING=y`.
//!
//! Calling [`Device`]'s [`registers_writable()`](Device::registers_writable()) can be used to determine whether registers can be
//! written to.

use crate::{
    device::{Address, ConfigSpace, Device, saved_error},
    drom::Drom,
    genmask_t,
    margining::{self, MARGINING_DIR, Margining},
    sideband::{self, Sideband},
    usb4, util, vendor,
};
use include_dir::{Dir, include_dir};
use num_traits::Num;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fmt::{self, Display},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Error, ErrorKind, Read, Result, Write},
    iter,
    ops::RangeInclusive,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};

pub(crate) static DATA_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/data");

// Pull in the register descriptions.
static NAMES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(
        DATA_DIR
            .get_file("registers.json")
            .unwrap()
            .contents_utf8()
            .unwrap(),
    )
    .unwrap()
});

// Pull in optional vendor specific registers.
static VENDOR_REGS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    DATA_DIR
        .find("*-registers.json")
        .unwrap()
        .filter_map(|e| {
            e.as_file()
                .and_then(|f| serde_json::from_str(f.contents_utf8()?).ok())
        })
        .collect()
});

const DEBUGFS_ROOT: &str = "/sys/kernel/debug/thunderbolt";
const DEBUGFS_DROM: &str = "drom";
const DEBUGFS_REGS: &str = "regs";
const DEBUGFS_PATH: &str = "path";
const DEBUGFS_COUNTERS: &str = "counters";
const DEBUGFS_CREDITS: &str = "credits";

// Router operation registers.
const ROUTER_CS_9: u16 = 9;
const ROUTER_CS_25: u16 = 25;
const ROUTER_CS_26: u16 = 26;
const ROUTER_CS_26_STATUS_SHIFT: u32 = 24;
const ROUTER_CS_26_STATUS_MASK: u32 = 0x3f << ROUTER_CS_26_STATUS_SHIFT;
const ROUTER_CS_26_ONS: u32 = 1 << 30;
const ROUTER_CS_26_OV: u32 = 1 << 31;

const DEBUGFS_HELP: &str = "Note debugfs may not be mounted. To do that manually
you can run following command as root:

  mount -t debugfs none /sys/kernel/debug
";

/// Type of an adapter.
#[derive(Copy, Clone, Debug, PartialEq, PartialOrd, Eq, Hash, Ord)]
pub enum Type {
    /// Unknown adapter.
    Unknown,
    /// Not implemented adapter.
    Inactive,
    /// Lane adapter.
    Lane,
    /// Host interface adapter.
    HostInterface,
    /// DisplayPort IN adapter.
    DisplayPortIn,
    /// DisplayPort OUT adapter.
    DisplayPortOut,
    /// PCIe downstream adapter.
    PcieDown,
    /// PCIe upstream adapter.
    PcieUp,
    /// USB3 Gen X downstream adapter.
    Usb3GxDown,
    /// USB3 Gen X upstream adapter.
    Usb3GxUp,
    /// USB3 Gen T downstream adapter.
    Usb3GtDown,
    /// USB3 Gen T upstream adapter.
    Usb3GtUp,
}

impl From<&str> for Type {
    fn from(s: &str) -> Self {
        match s {
            "Inactive" => Self::Inactive,
            "Lane" => Self::Lane,
            "Host Interface" => Self::HostInterface,
            "DisplayPort IN" => Self::DisplayPortIn,
            "DisplayPort OUT" => Self::DisplayPortOut,
            "PCIe Down" => Self::PcieDown,
            "PCIe Up" => Self::PcieUp,
            // Recorded traces can have the old names too.
            "USB3 Gen X Down" | "USB 3 Down" => Self::Usb3GxDown,
            "USB3 Gen X Up" | "USB 3 Up" => Self::Usb3GxUp,
            "USB3 Gen T Down" | "USB 3 Gen T Down" => Self::Usb3GtDown,
            "USB3 Gen T Up" | "USB 3 Gen T Up" => Self::Usb3GtUp,
            _ => Self::Unknown,
        }
    }
}

impl Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = match *self {
            Self::Inactive => "Inactive",
            Self::Lane => "Lane",
            Self::HostInterface => "Host Interface",
            Self::DisplayPortIn => "DisplayPort IN",
            Self::DisplayPortOut => "DisplayPort OUT",
            Self::PcieDown => "PCIe Down",
            Self::PcieUp => "PCIe Up",
            Self::Usb3GxDown => "USB3 Gen X Down",
            Self::Usb3GxUp => "USB3 Gen X Up",
            Self::Usb3GtDown => "USB3 Gen T Down",
            Self::Usb3GtUp => "USB3 Gen T Up",
            _ => "Unknown",
        };
        write!(f, "{s}")
    }
}

/// How a field can be accessed according to the USB4 spec.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Read and write (`R/W`).
    ReadWrite,
    /// Read and write but reading may return something else than was written (`R/W S`).
    ReadWriteStatus,
    /// Writing `1` starts an action, and it reads as `0` once completed (`R/W SC`).
    ReadWriteSelfClearing,
    /// Writes have no effect (`RO`).
    ReadOnly,
    /// Cleared by reading, writes have no effect (`R/Clr`).
    ReadClear,
    /// Cleared by writing (`W/Clr`).
    WriteClear,
    /// Reserved, writes have no effect (`Rsvd`).
    Reserved,
    /// Reserved, only `0` can be written (`RsvdZ`).
    ReservedZero,
    /// Vendor defined, the value must not be changed (`VD`).
    VendorDefined,
}

impl Access {
    fn parse(value: &Value) -> Option<Self> {
        let access = value.get("access")?.as_str()?;

        Some(match access {
            "R/W" => Self::ReadWrite,
            "R/W S" => Self::ReadWriteStatus,
            "R/W SC" => Self::ReadWriteSelfClearing,
            "RO" => Self::ReadOnly,
            "R/Clr" => Self::ReadClear,
            "W/Clr" => Self::WriteClear,
            "Rsvd" => Self::Reserved,
            "RsvdZ" => Self::ReservedZero,
            "VD" => Self::VendorDefined,
            _ => {
                eprintln!("Warning: invalid access type {access}");
                return None;
            }
        })
    }

    /// Returns `true` if writing can have an effect.
    pub fn is_writable(&self) -> bool {
        !matches!(self, Self::ReadOnly | Self::ReadClear | Self::Reserved)
    }
}

/// Bits of a register that are special when it is written.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessMask {
    read_only: u32,
    reserved_zero: u32,
    vendor_defined: u32,
}

impl AccessMask {
    fn add(&mut self, range: &RangeInclusive<u8>, access: Access) {
        let mask = genmask_t!(u32, *range.end() as u32, *range.start() as u32);

        match access {
            Access::ReservedZero => self.reserved_zero |= mask,
            Access::VendorDefined => self.vendor_defined |= mask,
            _ if !access.is_writable() => self.read_only |= mask,
            _ => (),
        }
    }

    /// Finds the register by name. This is for the registers that are not from the router.
    pub(crate) fn with_name(space: &str, name: &str, adapter_type: Option<Type>) -> Self {
        // Parsing the metadata is slow so do it only once.
        static METADATA: LazyLock<HashMap<String, Vec<(&str, Metadata)>>> = LazyLock::new(|| {
            let mut map: HashMap<_, Vec<_>> = HashMap::new();
            for space in ["router", "adapter", "path"] {
                let descs = NAMES[space].as_array().unwrap();
                for metadata in descs.iter().filter_map(Metadata::parse) {
                    map.entry(metadata.name.clone())
                        .or_default()
                        .push((space, metadata));
                }
            }
            map
        });

        METADATA
            .get(name)
            .into_iter()
            .flatten()
            .find(|(s, m)| {
                *s == space
                    && (m.adapter_types.is_none() || adapter_type.is_some_and(|t| m.match_type(t)))
            })
            .map(|(_, m)| m.access)
            .unwrap_or_default()
    }

    /// Returns the bits where writing has no effect.
    pub fn read_only(&self) -> u32 {
        self.read_only
    }

    /// Returns the bits where only `0` can be written.
    pub fn reserved_zero(&self) -> u32 {
        self.reserved_zero
    }

    /// Returns the bits that must be written back as they were.
    pub fn vendor_defined(&self) -> u32 {
        self.vendor_defined
    }
}

/// Field metadata description.
#[derive(Clone, Debug)]
pub struct BitField {
    range: RangeInclusive<u8>,
    name: String,
    short_name: Option<String>,
    value_names: Option<HashMap<u32, String>>,
    usb_vendor_id: bool,
    access: Option<Access>,
}

impl BitField {
    pub fn new(
        range: RangeInclusive<u8>,
        name: &str,
        short_name: Option<&str>,
        value_names: Option<HashMap<u32, String>>,
    ) -> Self {
        Self {
            range,
            name: String::from(name),
            short_name: short_name.map(String::from),
            value_names,
            usb_vendor_id: false,
            access: None,
        }
    }

    /// Returns start and end bit range of the field (inclusive).
    pub fn range(&self) -> &RangeInclusive<u8> {
        &self.range
    }

    /// Returns long name of the field extracted from the USB4 spec.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns short name of the field from the USB4 spec.
    pub fn short_name(&self) -> Option<&str> {
        self.short_name.as_deref()
    }

    /// Returns name for the value if it is known.
    pub fn value_name(&self, value: u32) -> Option<&str> {
        if self.usb_vendor_id {
            return vendor::name(value.try_into().ok()?);
        }
        self.value_names.as_ref()?.get(&value).map(|s| s.as_str())
    }

    /// Returns all the known values and their names.
    ///
    /// For vendor IDs this returns `None`, see [`is_usb_vendor_id()`](Self::is_usb_vendor_id).
    pub fn value_names(&self) -> Option<&HashMap<u32, String>> {
        self.value_names.as_ref()
    }

    /// Returns `true` if the field is vendor ID assigned by the USB-IF.
    pub fn is_usb_vendor_id(&self) -> bool {
        self.usb_vendor_id
    }

    /// Returns how the field can be accessed if it is known.
    pub fn access(&self) -> Option<Access> {
        self.access
    }

    fn parse_range(value: &Value) -> Option<RangeInclusive<u8>> {
        let start_bit = value.get("start_bit")?.as_u64().unwrap() as u8;
        let end_bit = value.get("end_bit")?.as_u64().unwrap() as u8;

        Some(start_bit..=end_bit)
    }

    fn parse_enum(value: &Value) -> Option<HashMap<u32, String>> {
        let values = value.get("values")?.as_array()?;

        let mut map = HashMap::new();

        for v in values {
            let value = v.get("value")?.as_u64()? as u32;
            let name = v.get("name")?.as_str()?;

            map.insert(value, name.to_string());
        }

        Some(map)
    }

    pub(crate) fn parse_one(value: &Value) -> Option<BitField> {
        let range = Self::parse_range(value)?;
        let name = value.get("name")?.as_str().unwrap();
        let value_names = Self::parse_enum(value);

        if range.is_empty() {
            eprintln!(
                "Warning: invalid range {} > {} in {name}",
                range.start(),
                range.end()
            );
            return None;
        }

        let short_name = value.get("short_name").map(|c| c.as_str().unwrap());

        Some(BitField {
            usb_vendor_id: value
                .get("usb_vendor_id")
                .and_then(Value::as_bool)
                .unwrap_or_default(),
            access: Access::parse(value),
            ..BitField::new(range, name, short_name, value_names)
        })
    }

    pub(crate) fn parse(value: &Value) -> Option<Vec<BitField>> {
        value
            .get("bitfields")?
            .as_array()
            .map(|fields| fields.iter().filter_map(Self::parse_one).collect())
    }
}

/// Register metadata description. These are parsed from `registers.json`.
#[derive(Clone, Debug)]
struct Metadata {
    /// Maps to field `cap_id` in `registers.json` or `None` if not present.
    cap_id: Option<u16>,
    /// Maps to field `vs_cap_id` in `registers.json` or `None` if not present.
    vs_cap_id: Option<u16>,
    /// Vendor IDs if this is vendor specific capability.
    vendor_id: Option<Vec<u16>>,
    /// Adapter types that this metadate applies to or `None` if applies to all adapters.
    adapter_types: Option<Vec<Type>>,
    /// USB4 spec name for the register.
    name: String,
    /// Separate fields of the register.
    fields: Option<Vec<BitField>>,
    /// Combined from the fields and the bits that are not part of any of them.
    access: AccessMask,
}

impl Metadata {
    /// Returns `true` if the `adapter_type` is included in this metadata. Also if there is no
    /// `adapter_type` it is treated as match.
    fn match_type(&self, adapter_type: Type) -> bool {
        if let Some(ref adapter_types) = self.adapter_types {
            return adapter_types.contains(&adapter_type);
        }
        true
    }

    fn match_vendor(&self, vendor_id: u16) -> bool {
        self.vendor_id
            .as_ref()
            .is_some_and(|v| v.contains(&vendor_id))
    }

    fn parse(value: &Value) -> Option<Self> {
        let name = String::from(value.get("name")?.as_str().unwrap());

        let cap_id = value.get("cap_id").map(|c| c.as_u64().unwrap() as u16);
        let vs_cap_id = value.get("vs_cap_id").map(|c| c.as_u64().unwrap() as u16);

        let vendor_id = if vs_cap_id.is_some() {
            value.get("vendor_id").map(|vendor_id| {
                vendor_id
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| id.as_u64().unwrap() as u16)
                    .collect()
            })
        } else {
            None
        };

        let adapter_types = if let Some(adapter_type) = value.get("adapter_type") {
            let adapter_type = adapter_type.as_array().unwrap();
            Some(
                adapter_type
                    .iter()
                    .map(|at| at.as_str().unwrap().into())
                    .collect(),
            )
        } else {
            None
        };

        let fields = BitField::parse(value);

        let mut access = AccessMask::default();
        for field in fields.iter().flatten() {
            if let Some(kind) = field.access {
                access.add(&field.range, kind);
            }
        }
        // Reserved and vendor defined bits are not fields so that they are not shown.
        for bits in value
            .get("unnamed")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(kind) = Access::parse(bits) {
                access.add(&BitField::parse_range(bits)?, kind);
            }
        }

        Some(Self {
            cap_id,
            vs_cap_id,
            vendor_id,
            adapter_types,
            name,
            fields,
            access,
        })
    }

    fn lookup_from_json(
        value: &Value,
        offset: u16,
        adapter_type: Option<Type>,
    ) -> Option<Vec<Self>> {
        let mut metadata = Vec::new();

        for desc in value.as_array().unwrap() {
            // Offset is always relative to the capability.
            let desc_offset = desc.get("offset").unwrap().as_u64().unwrap() as u16;

            if offset == desc_offset {
                let md = Self::parse(desc)?;

                // Match with the type if it is given.
                if let Some(adapter_type) = adapter_type {
                    if md.match_type(adapter_type) {
                        metadata.push(md);
                    }
                } else {
                    metadata.push(md);
                }
            }
        }

        if metadata.is_empty() {
            None
        } else {
            Some(metadata)
        }
    }

    fn with_router_offset(offset: u16) -> Option<Vec<Self>> {
        Self::lookup_from_json(NAMES.get("router").unwrap(), offset, None)
    }

    fn with_router_vendor_offset(
        vendor_id: u16,
        cap_id: u16,
        vs_cap_id: u16,
        offset: u16,
    ) -> Option<Vec<Self>> {
        for v in VENDOR_REGS.iter() {
            if let Some(metadata) = Self::lookup_from_json(v.get("router").unwrap(), offset, None) {
                for md in &metadata {
                    if md.match_vendor(vendor_id)
                        && md.cap_id == Some(cap_id)
                        && md.vs_cap_id == Some(vs_cap_id)
                    {
                        return Some(metadata);
                    }
                }
            }
        }
        None
    }

    fn with_adapter_type_and_offset(
        name: &str,
        adapter_type: Type,
        offset: u16,
    ) -> Option<Vec<Self>> {
        Self::lookup_from_json(NAMES.get(name).unwrap(), offset, Some(adapter_type))
    }
}

/// [`Register`] or similar with optional name attached.
pub trait Name {
    /// Returns the name from metadata if known.
    fn name(&self) -> Option<&str>;
}

fn match_name(field: &BitField, name: &str) -> bool {
    let name = name.to_lowercase();

    if field.name.to_lowercase() == name {
        return true;
    }
    if let Some(short_name) = &field.short_name
        && short_name.to_lowercase() == name
    {
        return true;
    }
    false
}

/// Value that can be split into bit fields.
pub trait BitFields<T: PartialOrd + Num> {
    /// Returns the field metadata if known.
    fn fields(&self) -> Option<&Vec<BitField>>;

    /// Returns field value.
    fn field_value(&self, field: &BitField) -> T;

    /// Returns field metadata by field name or short name. The match is case insensitive.
    fn field_by_name(&self, name: &str) -> Option<&BitField> {
        self.fields().as_ref()?.iter().find(|f| match_name(f, name))
    }

    /// Returns `true` if field with given name exists.
    fn has_field(&self, name: &str) -> bool {
        self.field_by_name(name).is_some()
    }

    /// Returns field value by name or short name.
    ///
    /// # Panics
    /// Panics if field with given name (or short name) does not exist.
    fn field(&self, name: &str) -> T {
        if let Some(field) = self.field_by_name(name) {
            return self.field_value(field);
        }
        panic!("BitField {name} does not exist\n");
    }

    /// Returns names of the read-only fields that have any bits for which `changed` returns `true`.
    fn read_only_fields(&self, changed: &dyn Fn(u8) -> bool) -> Vec<&str> {
        self.fields()
            .into_iter()
            .flatten()
            .filter(|f| f.access().is_some_and(|a| !a.is_writable()))
            .filter(|f| f.range().clone().any(changed))
            .map(|f| f.name())
            .collect()
    }

    /// Returns field value as bit flag by name or short name.
    ///
    /// # Panics
    /// Panics if field with given name (or short name) does not exist, or it is not bit field.
    /// # Examples
    /// ```no_run
    /// # use std::io;
    /// # use tbtools::{debugfs::BitFields, Address};
    /// # fn main() -> io::Result<()> {
    /// # if let Some(device) = tbtools::find_device(&Address::Router { domain: 0, route: 0 })? {
    /// let reg = device.register_by_name("TMU_RTR_CS_0").unwrap();
    /// // Expect the router TMU supports uni-directional time-sync.
    /// assert!(reg.flag("UCAP"));
    /// # }
    /// # Ok(())
    /// # }
    /// ```
    fn flag(&self, name: &str) -> bool {
        if let Some(field) = self.field_by_name(name) {
            if field.range.len() != 1 {
                panic!("BitField {name} is not bit flag\n");
            }
            return !self.field_value(field).is_zero();
        }
        panic!("BitField {name} does not exist\n");
    }
}

/// Config space register value.
#[derive(Clone, Debug)]
pub struct Register {
    /// Register absolute offset.
    offset: u16,
    /// Relative offset inside capability.
    relative_offset: u16,
    /// Register capability ID.
    cap_id: u16,
    /// Vendor specific capability ID. Only present in router and adapter config space registers.
    vs_cap_id: u16,
    /// Register value.
    value: u32,
    /// Is this register changed.
    changed: bool,
    /// Metadata for the register if available.
    metadata: Option<Metadata>,
}

impl Register {
    fn set_metadata(&mut self, metadata: Vec<Metadata>) {
        let mut matches: Vec<_> = metadata
            .into_iter()
            .filter(|d| {
                // Match `cap_id` if it is non-zero.
                if self.cap_id != 0 {
                    if let Some(cap_id) = d.cap_id {
                        return self.cap_id == cap_id;
                    } else {
                        return false;
                    }
                } else if d.cap_id.is_none() && d.vs_cap_id.is_none() {
                    return true;
                }
                false
            })
            .filter(|d| {
                // Match `vs_cap_id` if it is non-zero.
                if self.vs_cap_id != 0 {
                    if let Some(vs_cap_id) = d.vs_cap_id {
                        return self.vs_cap_id == vs_cap_id;
                    } else {
                        return false;
                    }
                }
                true
            })
            .collect();

        // There needs to be unique match.
        if matches.len() == 1 {
            self.metadata = Some(matches.remove(0));
        }
    }

    /// Returns register that is not part of any capability.
    ///
    /// The caller needs to make sure `offset` is not inside a capability.
    pub(crate) fn basic(
        cs: ConfigSpace,
        kind: Option<Type>,
        offset: u16,
        value: u32,
    ) -> Option<Self> {
        type Key = (u8, Option<Type>, u16);

        // Parsing the metadata is slow so do it only once for each.
        static CACHE: LazyLock<Mutex<HashMap<Key, Option<Metadata>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));

        let (space, relative_offset) = match cs {
            ConfigSpace::Router => (0, offset),
            ConfigSpace::Adapter => (1, offset),
            // Each entry is two double words.
            ConfigSpace::Path => (2, offset % 2),
            _ => return None,
        };
        let mut register = Self {
            offset,
            relative_offset,
            cap_id: 0,
            vs_cap_id: 0,
            value,
            changed: false,
            metadata: None,
        };

        register.metadata = CACHE
            .lock()
            .unwrap()
            .entry((space, kind, relative_offset))
            .or_insert_with(|| {
                let kind = kind.unwrap_or(Type::Unknown);
                let metadata = match cs {
                    ConfigSpace::Router => Metadata::with_router_offset(relative_offset),
                    ConfigSpace::Adapter => {
                        Metadata::with_adapter_type_and_offset("adapter", kind, relative_offset)
                    }
                    _ => Metadata::with_adapter_type_and_offset("path", kind, relative_offset),
                };
                let mut register = register.clone();
                register.set_metadata(metadata?);
                register.metadata
            })
            .clone();

        register.metadata.is_some().then_some(register)
    }

    /// Returns register without metadata, except for the `name` if given.
    ///
    /// The metadata is filled in when the register is added to the device or adapter. The `name` is
    /// used only if we don't know the register.
    pub(crate) fn from_saved(
        offset: u16,
        relative_offset: u16,
        cap_id: u16,
        vs_cap_id: u16,
        value: u32,
        name: Option<String>,
    ) -> Self {
        Self {
            offset,
            relative_offset,
            cap_id,
            vs_cap_id,
            value,
            changed: false,
            metadata: name.map(|name| Metadata {
                cap_id: None,
                vs_cap_id: None,
                vendor_id: None,
                adapter_types: None,
                name,
                fields: None,
                access: AccessMask::default(),
            }),
        }
    }

    fn parse_debugfs(regs: &str) -> Option<Self> {
        if regs.starts_with('#') {
            return None;
        }

        let values: Vec<&str> = regs.split_ascii_whitespace().collect();
        if values.len() < 4 {
            return None;
        }

        let offset = util::parse_hex::<u16>(values[0])?;
        let relative_offset = values[1].parse::<u16>().ok()?;
        let cap_id: u16;
        let vs_cap_id: u16;
        let value: u32;

        if values.len() == 4 {
            // Path and Counters, no caps.
            cap_id = 0;
            vs_cap_id = 0;
            value = util::parse_hex::<u32>(values[3])?;
        } else {
            cap_id = util::parse_hex::<u16>(values[2])?;
            vs_cap_id = util::parse_hex::<u16>(values[3])?;
            value = util::parse_hex::<u32>(values[4])?;
        }

        Some(Self {
            offset,
            relative_offset,
            cap_id,
            vs_cap_id,
            value,
            changed: false,
            metadata: None,
        })
    }

    /// Returns register absolute offset in the config space.
    pub fn offset(&self) -> u16 {
        self.offset
    }

    /// Returns capability relative offset.
    pub fn relative_offset(&self) -> u16 {
        self.relative_offset
    }

    /// Returns capability ID.
    pub fn cap_id(&self) -> u16 {
        self.cap_id
    }

    /// Returns vendor specific capability (VSEC) ID.
    pub fn vs_cap_id(&self) -> u16 {
        self.vs_cap_id
    }

    /// Returns current register value.
    pub fn value(&self) -> u32 {
        self.value
    }

    /// Sets the current register value.
    ///
    /// It is written to the hardware even if the value is the same as before.
    pub fn set_value(&mut self, value: u32) {
        self.value = value;
        self.changed = true;
    }

    /// Sets field value by name or short name.
    ///
    /// Fails if there is no such field or if the value does not fit into it.
    pub fn set_field(&mut self, name: &str, value: u32) -> Result<()> {
        let field = self
            .field_by_name(name)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, format!("no such field {name}")))?;
        let mask = genmask_t!(u32, *field.range.end() as u32, *field.range.start() as u32);
        let shift = *field.range.start();

        if value > mask >> shift {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("value {value:#x} does not fit into {name}"),
            ));
        }

        self.value &= !mask;
        self.value |= value << shift;
        self.changed = true;

        Ok(())
    }

    /// Returns how the bits of this register can be accessed.
    ///
    /// This is empty if it is not known. Describes USB4 routers, some of the registers are different
    /// in Thunderbolt 3 ones.
    pub fn access(&self) -> AccessMask {
        self.metadata.as_ref().map(|m| m.access).unwrap_or_default()
    }

    /// Returns what in changing the value from `old` is against the USB4 spec.
    ///
    /// The access types are not valid for Thunderbolt 3 routers so this should be used only if
    /// [`usb4_version()`](Device::usb4_version) returns something.
    pub fn write_problems(&self, old: u32) -> Vec<String> {
        let Some(name) = self.name() else {
            return Vec::new();
        };
        let changed = old ^ self.value;
        let mut problems = Vec::new();

        let read_only = self.read_only_fields(&|bit| changed >> bit & 1 != 0);
        if !read_only.is_empty() {
            problems.push(read_only_problem(name, &read_only));
        }

        // DP_LOCAL_CAP is supposed to be copied here as is, and that can have these set.
        let reserved_zero = if name == "DP_REMOTE_CAP" {
            0
        } else {
            self.access().reserved_zero()
        };
        problems.extend(
            access_problems(
                self.access().vendor_defined(),
                reserved_zero,
                old,
                self.value,
            )
            .into_iter()
            .map(|problem| format!("writing {name} {problem}")),
        );

        problems
    }

    /// Returns true if the register value has been changed.
    pub fn is_changed(&self) -> bool {
        self.changed
    }
}

impl Name for Register {
    /// If the register name is known it is returned here.
    ///
    /// All the USB4 spec registers are known currently. These can be added by modifying the
    /// `registers.json`.
    fn name(&self) -> Option<&str> {
        Some(&self.metadata.as_ref()?.name)
    }
}

impl BitFields<u32> for Register {
    /// Returns the field metadata for this register if known.
    fn fields(&self) -> Option<&Vec<BitField>> {
        self.metadata.as_ref()?.fields.as_ref()
    }

    fn field_value(&self, field: &BitField) -> u32 {
        let mask = genmask_t!(u32, *field.range.end() as u32, *field.range.start() as u32);
        let shift = *field.range.start();

        (self.value & mask) >> shift
    }
}

/// Returns what in changing `old` to `new` is against the USB4 spec.
pub(crate) fn read_only_problem(register: &str, fields: &[&str]) -> String {
    format!(
        "writing read-only fields of {register} has no effect: {}",
        fields.join(", ")
    )
}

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

/// Returns debugfs root as PathBuf
pub(crate) fn path_buf() -> Result<PathBuf> {
    let path_buf = PathBuf::from(DEBUGFS_ROOT);

    if !path_buf.exists() {
        eprintln!("{DEBUGFS_HELP}");
        return Err(Error::from(ErrorKind::NotFound));
    }

    Ok(path_buf)
}

// The kernel leaves out the values it could not read, for example if the router was just unplugged.
fn not_accessible() -> Error {
    Error::other("registers are not accessible")
}

fn router_path_buf(router: &Device) -> Result<PathBuf> {
    let mut path_buf = path_buf()?;
    path_buf.push(router.kernel_name());
    path_buf.push(DEBUGFS_REGS);
    Ok(path_buf)
}

/// Mounts debugfs if not already mounted. User must be `root`.
pub fn mount() -> Result<()> {
    util::mount_fs("debugfs", "/sys/kernel/debug")
}

fn read(path_buf: &PathBuf, offset: Option<u16>, nregs: Option<usize>) -> Result<Vec<Register>> {
    let file = File::open(path_buf)?;
    let reader = BufReader::new(file);
    let offset = offset.unwrap_or(0);
    let mut regs = Vec::new();

    // Initially we just read all the registers as that's pretty much the same anyway.
    for line in reader.lines() {
        if let Some(reg) = Register::parse_debugfs(&line?) {
            regs.push(reg);
        }
    }

    // Then filter out what was asked.
    let num = regs.len();

    let mut regs: Vec<_> = regs
        .into_iter()
        .filter(|r| r.offset >= offset)
        .enumerate()
        .filter(|(i, _)| *i < nregs.unwrap_or(num))
        .map(|(_, r)| r)
        .collect();

    // Kernel reports them by capability so sort them out here by the actual offset.
    regs.sort_by_key(|a| a.offset);

    Ok(regs)
}

/// Credits, or buffers, of a lane adapter that are set aside for one purpose.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CreditPool {
    name: String,
    used: u32,
    total: u32,
}

impl CreditPool {
    /// Name of the pool such as "common" or "PCIe".
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of credits allocated from the pool.
    pub fn used(&self) -> u32 {
        self.used
    }

    /// Number of credits in the pool, including the used ones.
    pub fn total(&self) -> u32 {
        self.total
    }
}

/// Credits that are shared by several paths.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SharedCredits {
    pool: Option<String>,
    credits: u32,
    users: u32,
    paths: u32,
}

impl SharedCredits {
    /// Name of the pool the credits were allocated from, or `None` if there are not any.
    pub fn pool(&self) -> Option<&str> {
        self.pool.as_deref()
    }

    /// Number of credits. These are part of the used credits of the pool too.
    pub fn credits(&self) -> u32 {
        self.credits
    }

    /// Number of paths that have allocated the credits.
    pub fn users(&self) -> u32 {
        self.users
    }

    /// Number of paths through the adapter that use shared buffering.
    pub fn paths(&self) -> u32 {
        self.paths
    }
}

/// How the connection manager has divided credits of a lane adapter.
///
/// This is bookkeeping of the kernel and not read from the hardware. The reserved pools are taken from
/// the common one so they are counted as used there, even if there are no tunnels.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Credits {
    pools: Vec<CreditPool>,
    shared: Option<SharedCredits>,
}

impl Credits {
    /// Returns all the pools, including the empty ones.
    pub fn pools(&self) -> &[CreditPool] {
        &self.pools
    }

    fn common(&self) -> Option<&CreditPool> {
        self.pools.iter().find(|p| p.name == "common")
    }

    /// Returns number of all the credits that can be allocated.
    pub fn total(&self) -> u32 {
        self.common().map_or(0, CreditPool::total)
    }

    /// Returns number of credits that are set aside but not allocated.
    pub fn reserved(&self) -> u32 {
        self.pools
            .iter()
            .filter(|p| p.name != "common")
            .map(|p| p.total.saturating_sub(p.used))
            .sum()
    }

    /// Returns number of credits that are allocated from any of the pools.
    pub fn used(&self) -> u32 {
        self.common()
            .map_or(0, |p| p.used.saturating_sub(self.reserved()))
    }

    /// Returns the shared credits, or `None` if the adapter does not support shared buffering.
    pub fn shared(&self) -> Option<&SharedCredits> {
        self.shared.as_ref()
    }

    fn parse_line(&mut self, line: &str) -> Option<()> {
        let fields: Vec<_> = line.split_whitespace().collect();

        match fields[..] {
            ["shared", pool, credits, users, paths] => {
                self.shared = Some(SharedCredits {
                    pool: (pool != "-").then(|| pool.to_string()),
                    credits: credits.parse().ok()?,
                    users: users.parse().ok()?,
                    paths: paths.parse().ok()?,
                });
            }
            [name, used, total] => self.pools.push(CreditPool {
                name: name.to_string(),
                used: used.parse().ok()?,
                total: total.parse().ok()?,
            }),
            _ => return None,
        }

        Some(())
    }

    fn parse(contents: &str) -> Result<Self> {
        let mut credits = Self::default();

        for line in contents.lines().filter(|l| !l.starts_with('#')) {
            credits.parse_line(line).ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, format!("invalid credits: {line}"))
            })?;
        }

        Ok(credits)
    }
}

fn write_changed(path_buf: &PathBuf, regs: &mut [Register]) -> Result<()> {
    if !regs.iter().any(Register::is_changed) {
        return Ok(());
    }

    // Opening the file works for root even if the kernel does not support writing.
    if std::fs::metadata(path_buf)?.permissions().readonly() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "registers are not writable, is CONFIG_USB4_DEBUGFS_WRITE=y set?",
        ));
    }

    let file = OpenOptions::new().write(true).open(path_buf)?;
    let mut writer = BufWriter::new(file);

    for reg in regs.iter().filter(|r| r.is_changed()) {
        writeln!(&mut writer, "0x{:04x} 0x{:08x}", reg.offset, reg.value)?;
    }

    writer.flush()?;

    for reg in regs {
        reg.changed = false;
    }

    Ok(())
}

/// Result of a router operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouterCompletion {
    status: u8,
    metadata: u32,
    data: Vec<u32>,
}

impl RouterCompletion {
    #[cfg(test)]
    pub(crate) fn new(status: u8, metadata: u32, data: Vec<u32>) -> Self {
        Self {
            status,
            metadata,
            data,
        }
    }

    /// Returns the `Status` field. Success is `0`, meaning of the others depends on the operation.
    pub fn status(&self) -> u8 {
        self.status
    }

    /// Returns completion metadata.
    pub fn metadata(&self) -> u32 {
        self.metadata
    }

    /// Returns all the completion data registers. How many are valid depends on the operation.
    pub fn data(&self) -> &[u32] {
        &self.data
    }
}

/// Parsed enabled path configuration space entry.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct PathEntry {
    /// Input adapter number.
    in_adapter: u8,
    /// Input HopID.
    in_hop: u16,
    /// Output adapter number.
    out_adapter: u8,
    /// Output HopID.
    out_hop: u16,
}

impl PathEntry {
    /// Creates a new path entry from `PATH_CS_0` register.
    fn new(in_adapter: u8, in_hop: u16, path_cs_0: &Register) -> Option<Self> {
        if path_cs_0.flag("Valid") {
            let out_hop = path_cs_0.field("Output HopID");
            let out_adapter = path_cs_0.field("Output Adapter");
            return Some(Self {
                in_adapter,
                in_hop,
                out_adapter: out_adapter as u8,
                out_hop: out_hop as u16,
            });
        }
        None
    }

    /// Returns in adapter number.
    pub fn in_adapter(&self) -> u8 {
        self.in_adapter
    }

    /// Returns in `HopID`.
    pub fn in_hop(&self) -> u16 {
        self.in_hop
    }

    /// Returns out adapter number.
    pub fn out_adapter(&self) -> u8 {
        self.out_adapter
    }

    /// Returns out `HopID`.
    pub fn out_hop(&self) -> u16 {
        self.out_hop
    }
}

/// Adapter state
///
/// These are all possible states the adapter can be. Not all states apply to all adapter types.
/// For instance CL states only apply to lane adapters.
#[derive(Copy, Clone, Debug, PartialEq, PartialOrd, Eq, Hash, Ord)]
pub enum State {
    /// Adapter state is not known.
    Unknown,
    /// Protocol adapter is disabled.
    Disabled,
    /// Protocol adapter is enabled.
    Enabled,
    /// Lane adapter is training.
    Training,
    /// Lane adapter is in CL0 (active).
    Cl0,
    /// Lane adapter is in CL0s (standby).
    Cl0sTx,
    /// Lane adapter is in CL0s (standby).
    Cl0sRx,
    /// Lane adapter is in CL1 power state.
    Cl1,
    /// Lane adapter is in CL2 power state.
    Cl2,
    /// Lane is disabled.
    Cld,
}

impl Display for State {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad(match self {
            Self::Unknown => "Unknown",
            Self::Disabled => "Disabled",
            Self::Enabled => "Enabled",
            Self::Training => "Training/Bonding",
            Self::Cl0 => "CL0",
            Self::Cl0sTx => "CL0s Tx",
            Self::Cl0sRx => "CL0s Rx",
            Self::Cl1 => "CL1",
            Self::Cl2 => "CL2",
            Self::Cld => "CLd",
        })
    }
}

/// USB4 link speed.
///
/// Represents possible USB4 link speeds when the link is active.
#[derive(Copy, Clone, Debug, PartialEq, PartialOrd, Eq, Hash, Ord)]
pub enum Speed {
    /// Link speed is unknown (e.g not active).
    Unknown,
    /// Link speed is Gen 2 (10 Gb/s).
    Gen2,
    /// Link speed is Gen 3 (20 Gb/s).
    Gen3,
    /// Link speed is Gen 4 (40 Gb/s).
    Gen4,
}

/// Adapter of a router.
///
/// This represents a single adapter of a router. When an adapter is created it contains its
/// adapter config space registers. All other config spaces (path or counters) need to be read
/// separately. The way to do this (and also if there is need to refresh adapter config space) is
/// shown below.
///
/// # Examples
/// Access adapter and path registers of device adapter number `1`.
/// ```no_run
/// # use std::io;
/// # use tbtools::{debugfs::{BitFields, Adapter}, Address};
/// # fn main() -> io::Result<()> {
/// # if let Some(mut device) = tbtools::find_device(&Address::Router { domain: 0, route: 0 })? {
/// // Must be called before accessing adapter registers.
/// device.read_adapters()?;
///
/// if let Some(mut adapter) = device.adapter_mut(1) {
///     // Adapter config space is already read. Let's read path config space.
///     if let Ok(_) = adapter.read_paths() {
///         // Read path config space with HopID 8.
///         if let Some(path) = adapter.path(8) {
///             assert_eq!(path.in_hop(), 8);
///         }
///     }
///
///     // Read ADP_CS_3, must be present so we can call unrap() directly.
///     let cs_3 = adapter.register_by_name("ADP_CS_3").unwrap();
///     assert_eq!(cs_3.field("Adapter Number"), 1);
/// }
/// # }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Adapter {
    domain: u32,
    route: u64,
    depth: u32,
    adapter: u8,
    kind: Type,
    state: State,
    debugfs_path: Option<PathBuf>,
    regs: Option<Vec<Register>>,
    path_regs: Option<Vec<Register>>,
    paths: Option<Vec<PathEntry>>,
    counter_regs: Option<Vec<Register>>,
    credits: Option<Credits>,
    // Only used if the adapter is saved. The port itself does not have the retimer index.
    sideband: Vec<(Option<u8>, Sideband)>,
    margining: Option<bool>,
    // Of the port and its retimers.
    margining_caps: Option<Vec<(Option<u8>, [u32; 3])>>,
    usb4: bool,
    upstream: bool,
}

impl Adapter {
    // Ideally we would have just a reference to the owning device but that would require adding
    // explicit lifetimes to most of the structures. For now we just silence clippy. In future that
    // change should be done.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        domain: u32,
        route: u64,
        depth: u32,
        adapter: u8,
        kind: Type,
        debugfs_path: Option<PathBuf>,
        usb4: bool,
        upstream: bool,
    ) -> Self {
        Self {
            domain,
            route,
            depth,
            adapter,
            kind,
            state: State::Unknown,
            debugfs_path,
            regs: None,
            path_regs: None,
            paths: None,
            counter_regs: None,
            credits: None,
            sideband: Vec::new(),
            margining: None,
            margining_caps: None,
            usb4,
            upstream,
        }
    }

    fn parse_kind(regs: &[Register]) -> Result<Type> {
        regs.iter()
            .find(|r| r.offset as usize == usb4::ADP_CS_2)
            .map(|r| Self::kind_from_cs_2(r.value))
            .ok_or_else(not_accessible)
    }

    pub(crate) fn kind_from_cs_2(cs_2: u32) -> Type {
        let val = cs_2 & usb4::ADP_CS_2_TYPE_MASK;
        match val {
            usb4::ADP_CS_2_TYPE_INACTIVE => Type::Inactive,
            usb4::ADP_CS_2_TYPE_LANE => Type::Lane,
            usb4::ADP_CS_2_TYPE_NHI => Type::HostInterface,
            usb4::ADP_CS_2_TYPE_DP_IN => Type::DisplayPortIn,
            usb4::ADP_CS_2_TYPE_DP_OUT => Type::DisplayPortOut,
            usb4::ADP_CS_2_TYPE_PCIE_DOWN => Type::PcieDown,
            usb4::ADP_CS_2_TYPE_PCIE_UP => Type::PcieUp,
            usb4::ADP_CS_2_TYPE_USB3_GX_DOWN => Type::Usb3GxDown,
            usb4::ADP_CS_2_TYPE_USB3_GX_UP => Type::Usb3GxUp,
            usb4::ADP_CS_2_TYPE_USB3_GT_DOWN => Type::Usb3GtDown,
            usb4::ADP_CS_2_TYPE_USB3_GT_UP => Type::Usb3GtUp,
            _ => Type::Unknown,
        }
    }

    // Returns `None` if the adapter is saved.
    fn port_path(&self) -> Option<PathBuf> {
        Some(
            self.debugfs_path
                .as_ref()?
                .join(format!("port{}", self.adapter)),
        )
    }

    pub(crate) fn set_saved(&mut self) {
        self.margining = self.has_margining();
        self.margining_caps = self.read_margining_caps();
        self.debugfs_path = None;
    }

    pub(crate) fn saved_margining_caps(&self) -> Option<&[(Option<u8>, [u32; 3])]> {
        self.margining_caps.as_deref()
    }

    pub(crate) fn set_saved_margining_caps(&mut self, caps: Option<Vec<(Option<u8>, [u32; 3])>>) {
        self.margining_caps = caps;
    }

    // Returns directory of the port or one of its retimers, `None` if the adapter is saved.
    fn margining_path(&self, index: Option<u8>) -> Option<PathBuf> {
        let port_path = self.port_path()?;
        let path = match index {
            // The retimers are next to the routers.
            Some(index) => self.debugfs_path.as_ref()?.with_file_name(format!(
                "{}-{:x}:{}.{index}",
                self.domain, self.route, self.adapter
            )),
            None => port_path,
        };
        Some(path.join(MARGINING_DIR))
    }

    // Reads the capabilities of the port and its retimers, `None` if this fails.
    fn read_margining_caps(&self) -> Option<Vec<(Option<u8>, [u32; 3])>> {
        if !self.is_lane0() {
            return None;
        }
        let mut found = Vec::new();
        // The kernel does not look for more of them.
        const MAX_RETIMERS: u8 = 6;

        for index in iter::once(None).chain((1..=MAX_RETIMERS).map(Some)) {
            match margining::Caps::read_values(&self.margining_path(index)?) {
                Ok(values) => found.push((index, values)),
                Err(err) if err.kind() == ErrorKind::NotFound => (),
                Err(_) => return None,
            }
        }
        Some(found)
    }

    pub(crate) fn set_saved_margining(&mut self, margining: Option<bool>) {
        self.margining = margining;
    }

    pub(crate) fn add_saved_sideband(&mut self, retimer: Option<u8>, mut sideband: Sideband) {
        sideband.set_saved();
        self.sideband.push((retimer, sideband));
    }

    pub(crate) fn saved_sideband(&self) -> &[(Option<u8>, Sideband)] {
        &self.sideband
    }

    fn find_saved_sideband(&self, retimer: Option<u8>) -> Result<Sideband> {
        self.sideband
            .iter()
            .find(|(index, _)| *index == retimer)
            .map(|(_, sideband)| sideband.clone())
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    "registers are not part of the saved state",
                )
            })
    }

    fn check_saved(&self, has_regs: bool) -> Result<()> {
        // The lane 1 adapters may not have these, see below.
        if has_regs || self.is_lane1() {
            Ok(())
        } else {
            Err(not_accessible())
        }
    }

    fn parse_state(&self) -> State {
        match self.kind {
            Type::Lane => {
                if let Some(reg) = self.register_by_name("LANE_ADP_CS_1") {
                    let state = reg.field("Adapter State");

                    match state {
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_DISABLED => State::Disabled,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_TRAINING => State::Training,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_CL0 => State::Cl0,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_CL0S_TX => State::Cl0sTx,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_CL0S_RX => State::Cl0sRx,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_CL1 => State::Cl1,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_CL2 => State::Cl2,
                        usb4::LANE_ADP_CS_1_ADAPTER_STATE_CLD => State::Cld,
                        _ => State::Unknown,
                    }
                } else {
                    State::Unknown
                }
            }

            Type::DisplayPortIn | Type::DisplayPortOut => {
                if let Some(reg) = self.register_by_name("ADP_DP_CS_0") {
                    if reg.flag("VE") && reg.flag("AE") {
                        State::Enabled
                    } else {
                        State::Disabled
                    }
                } else {
                    State::Unknown
                }
            }

            Type::PcieDown | Type::PcieUp => {
                if let Some(reg) = self.register_by_name("ADP_PCIE_CS_0") {
                    if reg.flag("PE") {
                        State::Enabled
                    } else {
                        State::Disabled
                    }
                } else {
                    State::Unknown
                }
            }

            Type::Usb3GxDown | Type::Usb3GxUp => {
                if let Some(reg) = self.register_by_name("ADP_USB3_GX_CS_0") {
                    if reg.flag("PE") && reg.flag("V") {
                        State::Enabled
                    } else {
                        State::Disabled
                    }
                } else {
                    State::Unknown
                }
            }

            Type::Usb3GtDown | Type::Usb3GtUp => {
                if let Some(nports) = self.usb3_gt_port_count() {
                    // If any of the Gen T Ports have their path enabled we treat this adapter as
                    // enabled.
                    if (0..nports).any(|port| self.usb3_gt_port_is_enabled(port)) {
                        State::Enabled
                    } else {
                        State::Disabled
                    }
                } else {
                    State::Unknown
                }
            }

            Type::HostInterface => State::Enabled,

            _ => State::Unknown,
        }
    }

    /// Returns slice of `self.regs` if capability is found
    fn find_cap(&self, cap_id: u16) -> Option<&[Register]> {
        if let Some(ref regs) = self.regs {
            let mut start: usize = 0;
            let mut end: usize = 0;

            for (i, reg) in regs.iter().enumerate() {
                if reg.cap_id == cap_id {
                    // Capabilities cannot start from 0
                    if start == 0 {
                        start = i;
                    }
                    if end < i {
                        end = i;
                    }
                }
            }

            if start == 0 || end <= start {
                return None;
            }

            Some(&regs[start..end])
        } else {
            None
        }
    }

    /// Returns number of this adapter.
    pub fn adapter(&self) -> u8 {
        self.adapter
    }

    /// Returns type of this adapter.
    pub fn kind(&self) -> Type {
        self.kind
    }

    /// Returns `true` if this is valid adapter (e.g implemented).
    pub fn is_valid(&self) -> bool {
        self.kind != Type::Inactive && self.kind != Type::Unknown
    }

    /// Returns current state of the adapter.
    pub fn state(&self) -> State {
        self.state
    }

    /// Is this lane (0 or 1) adapter.
    pub fn is_lane(&self) -> bool {
        self.kind == Type::Lane
    }

    /// Is this USB3 Gen T (upstream or downstream) adapter.
    pub fn is_usb3_gt(&self) -> bool {
        matches!(self.kind, Type::Usb3GtDown | Type::Usb3GtUp)
    }

    /// Returns number of Gen T Ports this USB3 Gen T adapter interfaces.
    ///
    /// Returns `None` if this is not an USB3 Gen T adapter or the capability is not available.
    pub fn usb3_gt_port_count(&self) -> Option<u16> {
        if !self.is_usb3_gt() {
            return None;
        }
        self.register_by_name("ADP_USB3_GT_CS_0")?
            .field("Gen T Port Count")
            .try_into()
            .ok()
    }

    /// Returns `ADP_USB3_GT_PORT_CS_0` register of Gen T Port `index` of this adapter.
    ///
    /// Returns `None` if this is not an USB3 Gen T adapter or the register is not available.
    pub fn usb3_gt_port_cs_0(&self, index: u16) -> Option<&Register> {
        self.usb3_gt_port_register(index, 0)
    }

    /// Returns `ADP_USB3_GT_PORT_CS_1` register of Gen T Port `index` of this adapter.
    ///
    /// Returns `None` if this is not an USB3 Gen T adapter or the register is not available.
    pub fn usb3_gt_port_cs_1(&self, index: u16) -> Option<&Register> {
        self.usb3_gt_port_register(index, 1)
    }

    fn usb3_gt_port_register(&self, index: u16, cs: u16) -> Option<&Register> {
        if !self.is_usb3_gt() {
            return None;
        }
        // The Gen T Port capability structures follow the two adapter wide ones and each of them
        // consists of a pair of registers.
        let offset = self.register_by_name("ADP_USB3_GT_CS_0")?.offset() + 2 + index * 2;
        self.register_by_offset(offset + cs)
    }

    /// Returns `true` if the path of Gen T Port `index` of this adapter is enabled.
    ///
    /// Each Gen T Port has a tunnel of its own so this needs to be checked for each of them
    /// separately. See also [`usb3_gt_port_count()`](Self::usb3_gt_port_count).
    pub fn usb3_gt_port_is_enabled(&self, index: u16) -> bool {
        self.usb3_gt_port_cs_1(index)
            .is_some_and(|cs1| cs1.flag("PE") && cs1.flag("V"))
    }

    /// Is this lane 0 adapter.
    pub fn is_lane0(&self) -> bool {
        if self.is_lane() {
            if self.usb4 && self.find_cap(usb4::ADP_CAP_ID_USB4).is_some() {
                return true;
            } else {
                // Thunderbolt 1-3 router so hard-coded adapter ordering.
                return self.adapter() == 1 || self.adapter() == 3;
            }
        }
        false
    }

    /// Is this lane 1 adapter.
    pub fn is_lane1(&self) -> bool {
        self.is_lane() && !self.is_lane0()
    }

    /// Returns current link speed of a lane adapter. If the link is not up or this is not a lane
    /// adapter returns [`Speed::Unknown`].
    pub fn link_speed(&self) -> Speed {
        if self.is_lane() {
            match self.state() {
                State::Cl0 | State::Cl0sRx | State::Cl0sTx | State::Cl1 | State::Cl2 => {
                    if let Some(reg) = self.register_by_name("LANE_ADP_CS_1") {
                        match reg.field("Current Link Speed") {
                            8 => return Speed::Gen2,
                            4 => return Speed::Gen3,
                            2 => return Speed::Gen4,
                            _ => (),
                        }
                    }
                }
                _ => (),
            }
        }
        Speed::Unknown
    }

    /// If the protocol adapter is enabled.
    ///
    /// For Host Interface this returns always `true`.
    pub fn is_enabled(&self) -> bool {
        if self.kind == Type::HostInterface {
            true
        } else {
            self.is_protocol() && self.state == State::Enabled
        }
    }

    /// Returns `true` if this is protocol adapter.
    pub fn is_protocol(&self) -> bool {
        matches!(
            self.kind,
            Type::HostInterface
                | Type::DisplayPortIn
                | Type::DisplayPortOut
                | Type::PcieDown
                | Type::PcieUp
                | Type::Usb3GxDown
                | Type::Usb3GxUp
                | Type::Usb3GtDown
                | Type::Usb3GtUp
        )
    }

    /// Returns `true` if this is upstream adapter of the router.
    pub fn is_upstream(&self) -> bool {
        self.upstream
    }

    /// Returns minimum input `HopID` of this adapter.
    pub fn min_hop(&self) -> Option<u16> {
        match self.kind {
            Type::HostInterface => Some(1),

            Type::Lane
            | Type::DisplayPortIn
            | Type::DisplayPortOut
            | Type::PcieDown
            | Type::PcieUp
            | Type::Usb3GxDown
            | Type::Usb3GxUp
            | Type::Usb3GtDown
            | Type::Usb3GtUp => Some(8),

            _ => None,
        }
    }

    /// Returns maximum input `HopID` of this adapter.
    pub fn max_hop(&self) -> Option<u16> {
        self.register_by_name("ADP_CS_5")?
            .field("Max Input HopID")
            .try_into()
            .ok()
    }

    /// Returns upstream route from this lane adapter.
    ///
    /// Only works for upstream adapters. For example if `route` is `0x30301` this returns `0x301`.
    pub fn upstream_route(&self) -> Option<u64> {
        if self.is_lane() && self.is_upstream() {
            Some(self.route & ((1 << ((self.depth - 1) * usb4::ROUTE_SHIFT)) - 1))
        } else {
            None
        }
    }

    /// Finds upstream device from `devices`.
    pub fn upstream_device<'a>(&self, devices: &'a [Device]) -> Option<&'a Device> {
        let upstream_route = self.upstream_route()?;
        devices.iter().find(|d| {
            d.is_router() && d.domain_index() == self.domain && d.route() == upstream_route
        })
    }

    /// Returns downstream route from this lane adapter.
    ///
    /// Only works for downstream adapters. Devices are always behind the lane 0 adapter.
    pub fn downstream_route(&self) -> Option<u64> {
        if self.is_lane() && !self.is_upstream() {
            Some(self.route | (self.adapter as u64) << (self.depth * usb4::ROUTE_SHIFT))
        } else {
            None
        }
    }

    /// Finds downstream device from `devices`.
    pub fn downstream_device<'a>(&self, devices: &'a [Device]) -> Option<&'a Device> {
        let downstream_route = self.downstream_route()?;
        devices.iter().find(|d| {
            d.is_router() && d.domain_index() == self.domain && d.route() == downstream_route
        })
    }

    /// Finds the XDomain connected to this lane adapter from `devices`.
    ///
    /// Returns `None` if there is another router or nothing at all behind this adapter.
    pub fn downstream_xdomain<'a>(&self, devices: &'a [Device]) -> Option<&'a Device> {
        let downstream_route = self.downstream_route()?;
        devices.iter().find(|d| {
            d.is_xdomain() && d.domain_index() == self.domain && d.route() == downstream_route
        })
    }

    /// Reads the adapter register space.
    ///
    /// Must be called before accessing any other register space.
    pub fn read_registers(&mut self) -> Result<()> {
        let Some(mut path_buf) = self.port_path() else {
            // Not all of them have registers, the same as below.
            return Ok(());
        };
        path_buf.push(DEBUGFS_REGS);

        let regs = match read(&path_buf, None, None) {
            Ok(regs) => regs,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };

        self.set_registers(regs)
    }

    pub(crate) fn set_registers(&mut self, mut regs: Vec<Register>) -> Result<()> {
        // Figure out the type of the adapter from the registers now.
        self.kind = Self::parse_kind(&regs)?;

        // Pull in metadata.
        for reg in &mut regs {
            let metadata =
                Metadata::with_adapter_type_and_offset("adapter", self.kind(), reg.relative_offset);
            if let Some(metadata) = metadata {
                reg.set_metadata(metadata);
            }
        }

        // Assign new registers.
        self.regs = Some(regs);

        // At this point we have full metadata available for the registers so we can update the
        // initial state.
        self.state = self.parse_state();

        Ok(())
    }

    /// Reads registers if they are not read already.
    ///
    /// If they are already read this does nothing. You can force re-read by calling
    /// [`read_registers()`](Self::read_registers).
    pub fn read_registers_cached(&mut self) -> Result<()> {
        if self.regs.is_none() {
            return self.read_registers();
        }
        Ok(())
    }

    /// Returns adapter config space registers.
    pub fn registers(&self) -> Option<&Vec<Register>> {
        self.regs.as_ref()
    }

    /// Returns adapter config space register by name.
    ///
    /// The match is case insensitive.
    pub fn register_by_name(&self, name: &str) -> Option<&Register> {
        self.regs.as_ref()?.iter().find(|r| {
            r.name()
                .is_some_and(|n| n.to_lowercase() == name.to_lowercase())
        })
    }

    /// Returns mutable reference to an adapter config space register by name.
    ///
    /// The match is case insensitive.
    pub fn register_by_name_mut(&mut self, name: &str) -> Option<&mut Register> {
        self.regs.as_mut()?.iter_mut().find(|r| {
            r.name()
                .is_some_and(|n| n.to_lowercase() == name.to_lowercase())
        })
    }

    /// Returns adapter config space register by absolute offset.
    pub fn register_by_offset(&self, offset: u16) -> Option<&Register> {
        self.regs.as_ref()?.iter().find(|r| r.offset == offset)
    }

    /// Returns mutable reference to an adapter config space register by absolute offset.
    pub fn register_by_offset_mut(&mut self, offset: u16) -> Option<&mut Register> {
        self.regs.as_mut()?.iter_mut().find(|r| r.offset == offset)
    }

    /// Reads adapter path config space.
    ///
    /// This must be called before accessing path config space registers.
    pub fn read_paths(&mut self) -> Result<()> {
        let Some(mut path_buf) = self.port_path() else {
            return self.check_saved(self.path_regs.is_some());
        };
        path_buf.push(DEBUGFS_PATH);

        let path_regs = match read(&path_buf, None, None) {
            Ok(path_regs) => path_regs,
            // Lane 1 adapter path config space is not accessible in USB4 v2 devices so this is
            // fine, just return empty paths.
            Err(_) if self.is_lane1() => Vec::new(),
            Err(err) => return Err(err),
        };

        self.set_path_registers(path_regs);

        Ok(())
    }

    pub(crate) fn set_path_registers(&mut self, mut path_regs: Vec<Register>) {
        // Pull in metadata.
        for reg in &mut path_regs {
            let metadata =
                Metadata::with_adapter_type_and_offset("path", self.kind(), reg.relative_offset);
            if let Some(metadata) = metadata {
                reg.set_metadata(metadata);
            }
        }

        if let Some(in_min_hop) = self.min_hop() {
            let mut paths = Vec::new();

            for p in path_regs
                .iter()
                .filter(|p| p.offset >= (in_min_hop * 2) && p.offset % 2 == 0)
            {
                let in_hop = p.offset / 2;

                if let Some(path) = PathEntry::new(self.adapter, in_hop, p) {
                    paths.push(path);
                }
            }

            if !paths.is_empty() {
                self.paths = Some(paths);
            } else {
                self.paths = None;
            }
        }

        self.path_regs = Some(path_regs);
    }

    /// Reads path config spaces if not read already.
    ///
    /// If they are already read this does nothing. You can force re-read by calling
    /// [`read_paths()`](Self::read_paths). Inactive adapters do not have any so they are skipped.
    pub fn read_paths_cached(&mut self) -> Result<()> {
        if self.is_valid() && self.path_regs.is_none() {
            return self.read_paths();
        }
        Ok(())
    }

    /// Returns path config space registers.
    pub fn path_registers(&self) -> Option<&Vec<Register>> {
        self.path_regs.as_ref()
    }

    /// Returns path config space register by absolute offset.
    pub fn path_register_by_offset(&self, offset: u16) -> Option<&Register> {
        self.path_regs.as_ref()?.iter().find(|r| r.offset == offset)
    }

    /// Returns mutable reference to a path config space register by absolute offset.
    pub fn path_register_by_offset_mut(&mut self, offset: u16) -> Option<&mut Register> {
        self.path_regs
            .as_mut()?
            .iter_mut()
            .find(|r| r.offset == offset)
    }

    /// Returns enabled path in `in_hop`.
    pub fn path(&self, in_hop: u16) -> Option<&PathEntry> {
        self.paths
            .as_ref()
            .and_then(|paths| paths.iter().find(|p| p.in_hop == in_hop))
    }

    /// Returns all enabled paths of this adapter.
    pub fn paths(&self) -> Option<&Vec<PathEntry>> {
        self.paths.as_ref()
    }

    /// Reads adapter counters config space.
    ///
    /// Must be called before accessing adapter counter registers.
    pub fn read_counters(&mut self) -> Result<()> {
        let Some(mut path_buf) = self.port_path() else {
            return self.check_saved(self.counter_regs.is_some());
        };
        path_buf.push(DEBUGFS_COUNTERS);

        self.counter_regs = match read(&path_buf, None, None) {
            Ok(counter_regs) => Some(counter_regs),
            // Lane 1 adapter counters config space is not accessible in USB4 v2 devices so this is
            // fine, just return empty paths.
            Err(_) if self.is_lane1() => Some(Vec::new()),
            Err(err) => return Err(err),
        };

        Ok(())
    }

    pub(crate) fn set_counter_registers(&mut self, counter_regs: Vec<Register>) {
        self.counter_regs = Some(counter_regs);
    }

    /// Reads counters if they are not read already.
    ///
    /// If they are already read this does nothing. You can force re-read by calling
    /// [`read_counters()`](Self::read_counters). Inactive adapters do not have any so they are skipped.
    pub fn read_counters_cached(&mut self) -> Result<()> {
        if self.is_valid() && self.counter_regs.is_none() {
            return self.read_counters();
        }
        Ok(())
    }

    /// Returns adapter counter registers.
    pub fn counter_registers(&self) -> Option<&Vec<Register>> {
        self.counter_regs.as_ref()
    }

    /// Returns adapter counter register by absolute offset.
    pub fn counter_register_by_offset(&self, offset: u16) -> Option<&Register> {
        self.counter_regs
            .as_ref()?
            .iter()
            .find(|r| r.offset == offset)
    }

    /// Returns mutable reference to a counter register by absolute offset.
    pub fn counter_register_by_offset_mut(&mut self, offset: u16) -> Option<&mut Register> {
        self.counter_regs
            .as_mut()?
            .iter_mut()
            .find(|r| r.offset == offset)
    }

    /// Clears all counters. This takes effect immediately.
    pub fn clear_counters(&mut self) -> Result<()> {
        let mut path_buf = self.port_path().ok_or_else(saved_error)?;
        path_buf.push(DEBUGFS_COUNTERS);

        let file = OpenOptions::new().write(true).open(path_buf)?;
        let mut writer = BufWriter::new(file);

        // Empty line clear all counters.
        writeln!(&mut writer)?;

        writer.flush()
    }

    /// Reads how credits of the adapter are used.
    ///
    /// Must be called before [`credits()`](Self::credits). Only lane adapters have these and it is
    /// not an error if the kernel does not support this.
    pub fn read_credits(&mut self) -> Result<()> {
        let Some(path_buf) = self.port_path() else {
            return Ok(());
        };

        self.credits = match fs::read_to_string(path_buf.join(DEBUGFS_CREDITS)) {
            Ok(contents) => Some(Credits::parse(&contents)?),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        Ok(())
    }

    pub(crate) fn set_credits(&mut self, credits: Credits) {
        self.credits = Some(credits);
    }

    /// Returns how credits of the adapter are used.
    ///
    /// Returns `None` if they are not read, this is not a lane adapter, or the kernel does not
    /// support this.
    pub fn credits(&self) -> Option<&Credits> {
        self.credits.as_ref()
    }

    /// Returns `true` if the kernel manages the USB4 port.
    ///
    /// Returns `None` if this is not lane 0 adapter of a USB4 port or the kernel does not support
    /// this.
    pub fn is_managed(&self) -> Option<bool> {
        sideband::read_managed(&self.port_path()?)
    }

    /// Returns `true` if this is an adapter whose [`sideband()`](Self::sideband) can be accessed.
    ///
    /// Only the lane 0 adapters of USB4 ports have sideband registers.
    pub fn has_sideband(&self) -> bool {
        match self.port_path() {
            Some(path) => path.join("sb_regs").exists(),
            None => self.sideband.iter().any(|(retimer, _)| retimer.is_none()),
        }
    }

    /// Reads the sideband registers of the USB4 port.
    ///
    /// This must be lane 0 adapter of a USB4 port. The registers are not cached and
    /// [`write_changed()`](Self::write_changed) does not write them, use the returned [`Sideband`]
    /// instead.
    pub fn sideband(&self) -> Result<Sideband> {
        if self.port_path().is_none() {
            return self.find_saved_sideband(None);
        }
        Sideband::new(&Address::Adapter {
            domain: self.domain as u8,
            route: self.route,
            adapter: self.adapter,
        })
    }

    /// Reads the sideband registers of retimer `index` of the USB4 port.
    ///
    /// This must be lane 0 adapter of a USB4 port. See also [`sideband()`](Self::sideband).
    pub fn retimer_sideband(&self, index: u8) -> Result<Sideband> {
        if self.port_path().is_none() {
            return self.find_saved_sideband(Some(index));
        }
        Sideband::new(&Address::Retimer {
            domain: self.domain as u8,
            route: self.route,
            adapter: self.adapter,
            index,
        })
    }

    /// Returns `true` if the kernel has receiver lane margining for this adapter.
    ///
    /// Only the lane 0 adapters of USB4 ports that are connected can have it, and only if the driver
    /// manages the links and not the firmware. The hardware may still not support it, that is known
    /// after [`margining()`](Self::margining) is called.
    ///
    /// Returns `None` if this comes from a saved state that does not tell it.
    pub fn has_margining(&self) -> Option<bool> {
        if !self.is_lane0() {
            return Some(false);
        }
        match self.port_path() {
            Some(path) => Some(path.join(MARGINING_DIR).exists()),
            None => self.margining,
        }
    }

    /// Returns what the receiver of the USB4 port, or retimer `index` of it, can measure.
    ///
    /// Returns `None` if it does not have margining. This is faster than
    /// [`margining()`](Self::margining) because it does not access the hardware, and works also if
    /// this comes from a saved state. Returns an error if the saved state does not tell it.
    pub fn margining_caps(&self, index: Option<u8>) -> Result<Option<margining::Caps>> {
        if !self.is_lane0() {
            return Ok(None);
        }
        let values = if let Some(path) = self.margining_path(index) {
            match margining::Caps::read_values(&path) {
                Ok(values) => Some(values),
                Err(err) if err.kind() == ErrorKind::NotFound => None,
                Err(err) => return Err(err),
            }
        } else {
            let saved = self.margining_caps.as_ref().ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    "margining capabilities are not in the saved state",
                )
            })?;
            saved.iter().find(|(i, _)| *i == index).map(|(_, v)| *v)
        };
        match values {
            Some(values) => margining::Caps::parse(values, self.link_speed()),
            None => Ok(None),
        }
    }

    /// Returns receiver lane margining of the USB4 port, or retimer `index` of it.
    ///
    /// This must be lane 0 adapter of a USB4 port.
    pub fn margining(&self, index: Option<u8>) -> Result<Margining> {
        self.port_path().ok_or_else(saved_error)?;

        let (domain, route, adapter) = (self.domain as u8, self.route, self.adapter);
        Margining::new(&match index {
            Some(index) => Address::Retimer {
                domain,
                route,
                adapter,
                index,
            },
            None => Address::Adapter {
                domain,
                route,
                adapter,
            },
        })
    }

    /// Writes all changed registers in all configuration spaces back to the hardware. After this
    /// you should call [`read_registers()`](Self::read_registers()),
    /// [`read_paths()`](Self::read_paths()) and [`read_counters()`](Self::read_counters()) to
    /// re-read registers from the hardware.
    pub fn write_changed(&mut self) -> Result<()> {
        let mut path_buf = self.port_path().ok_or_else(saved_error)?;

        if let Some(regs) = &mut self.regs {
            path_buf.push(DEBUGFS_REGS);
            write_changed(&path_buf, regs)?;
            path_buf.pop();
        }

        if let Some(path_regs) = &mut self.path_regs {
            path_buf.push(DEBUGFS_PATH);
            write_changed(&path_buf, path_regs)?;
            path_buf.pop();
        }

        if let Some(counter_regs) = &mut self.counter_regs {
            path_buf.push(DEBUGFS_COUNTERS);
            write_changed(&path_buf, counter_regs)?;
            path_buf.pop();
        }

        Ok(())
    }
}

impl Device {
    /// Return debugfs path.
    pub fn debugfs_path(&self) -> PathBuf {
        let mut path_buf = PathBuf::from(DEBUGFS_ROOT);
        path_buf.push(self.kernel_name());
        path_buf
    }

    /// Return `true` if device registers are writable.
    pub fn registers_writable(&self) -> bool {
        if !self.is_saved()
            && let Ok(path_buf) = router_path_buf(self)
            && let Ok(file) = File::open(path_buf)
            && let Ok(metadata) = file.metadata()
        {
            return !metadata.permissions().readonly();
        }
        false
    }

    /// Returns parent device of this, or `None` if no such device is found.
    pub fn parent(&self) -> Option<Self> {
        let parent = self.udev().ok()?.parent()?;
        Self::parse(parent)
    }

    /// Returns parent device from `devices`.
    pub fn parent_from<'a>(&self, devices: &'a [Device]) -> Option<&'a Device> {
        if self.is_router() {
            self.adapter(self.upstream_adapter()?)?
                .upstream_device(devices)
        } else if self.is_xdomain() {
            let parent_route = self.parent_route()?;
            devices.iter().find(|d| {
                d.is_router()
                    && d.domain_index() == self.domain_index()
                    && d.route() == parent_route
            })
        } else {
            None
        }
    }

    fn set_vendor_metadata(&mut self, vendor_id: u16, regs: &mut Vec<Register>) {
        for reg in regs {
            let cap_id = reg.cap_id();
            let vs_cap_id = reg.vs_cap_id();
            let offset = reg.relative_offset();

            if cap_id != 5 {
                continue;
            }

            if let Some(metadata) =
                Metadata::with_router_vendor_offset(vendor_id, cap_id, vs_cap_id, offset)
            {
                reg.set_metadata(metadata);
            }
        }
    }

    /// Read registers from hardware.
    pub fn read_registers(&mut self) -> Result<()> {
        if self.is_saved() {
            return self.regs.as_ref().map(|_| ()).ok_or_else(not_accessible);
        }

        self.set_registers(read(&router_path_buf(self)?, None, None)?)
    }

    pub(crate) fn set_registers(&mut self, mut regs: Vec<Register>) -> Result<()> {
        // Pull in metadata.
        for reg in &mut regs {
            if let Some(metadata) = Metadata::with_router_offset(reg.relative_offset) {
                reg.set_metadata(metadata);
            }
        }

        let reg = regs.first().ok_or_else(not_accessible)?;

        if reg.has_field("Vendor ID") {
            let vendor_id = reg.field("Vendor ID") as u16;
            self.set_vendor_metadata(vendor_id, &mut regs);
        }

        self.regs = Some(regs);

        Ok(())
    }

    /// Reads the router register space if not already read.
    ///
    /// If [`read_registers()`](Self::read_registers()) is already called does nothing. Otherwise
    /// calls it first.
    pub fn read_registers_cached(&mut self) -> Result<()> {
        if self.regs.is_none() {
            return self.read_registers();
        }
        Ok(())
    }

    /// Returns all device registers.
    pub fn registers(&self) -> Option<&Vec<Register>> {
        self.regs.as_ref()
    }

    /// Get a single register by name.
    ///
    /// The match is case insensitive.
    pub fn register_by_name(&self, name: &str) -> Option<&Register> {
        self.regs.as_ref()?.iter().find(|r| {
            r.name()
                .is_some_and(|n| n.to_lowercase() == name.to_lowercase())
        })
    }

    /// Get a single mutable register by name.
    ///
    /// The match is case insensitive.
    pub fn register_by_name_mut(&mut self, name: &str) -> Option<&mut Register> {
        self.regs.as_mut()?.iter_mut().find(|r| {
            r.name()
                .is_some_and(|n| n.to_lowercase() == name.to_lowercase())
        })
    }

    /// Get a single register by offset.
    pub fn register_by_offset(&self, offset: u16) -> Option<&Register> {
        self.regs.as_ref()?.iter().find(|r| r.offset == offset)
    }

    /// Get a single mutable register by offset.
    pub fn register_by_offset_mut(&mut self, offset: u16) -> Option<&mut Register> {
        self.regs.as_mut()?.iter_mut().find(|r| r.offset == offset)
    }

    fn read_adapter(&self, adapter: u8, upstream: bool) -> Result<Adapter> {
        let mut path_buf = path_buf()?;
        path_buf.push(self.kernel_name());

        Ok(Adapter::new(
            self.domain_index(),
            self.route(),
            self.depth(),
            adapter,
            Type::Inactive,
            Some(path_buf),
            self.usb4_version().is_some(),
            upstream,
        ))
    }

    /// Return max adapter number.
    ///
    /// Only for routers. [`read_registers()`](Self::read_registers()) must be called before this.
    pub fn max_adapter(&self) -> Option<u8> {
        if !self.is_router() {
            return None;
        }

        let reg = self.register_by_name("ROUTER_CS_1")?;
        Some(reg.field("Max Adapter") as u8)
    }

    /// Returns upstream adapter number of this device.
    ///
    /// Only for routers. [`read_registers()`](Self::read_registers()) must be called before this.
    pub fn upstream_adapter(&self) -> Option<u8> {
        if !self.is_router() {
            return None;
        }

        let reg = self.register_by_name("ROUTER_CS_1")?;
        Some(reg.field("Upstream Adapter") as u8)
    }

    /// Returns downstream adapter connected to `device`.
    pub fn downstream_adapter(&self, device: &Device) -> Option<u8> {
        if device.domain_index() == self.domain_index() && device.depth() == self.depth() + 1 {
            let route_mask = (1 << (self.depth() * usb4::ROUTE_SHIFT)) - 1;
            if self.route() == device.route() & route_mask {
                return Some(((device.route() >> (self.depth() * usb4::ROUTE_SHIFT)) & 0xff) as u8);
            }
        }
        None
    }

    /// Reads device adapters from `debugfs`.
    ///
    /// Calls [`read_registers()`](Self::read_registers()) if it has not been called for the
    /// device. For each adapter also calls [`read_registers()`](Adapter::read_registers()). Must
    /// be called before accessing device adapters.
    pub fn read_adapters(&mut self) -> Result<()> {
        if !self.is_router() {
            return Err(Error::new(ErrorKind::InvalidData, "router expected"));
        }

        if self.is_saved() {
            return self
                .adapters
                .as_ref()
                .map(|_| ())
                .ok_or_else(not_accessible);
        }

        // Need to call this in order to figure out max adapter and upstream adapter.
        self.read_registers_cached()?;

        let max_adapter = self.max_adapter().ok_or_else(not_accessible)?;
        let upstream_adapter = self.upstream_adapter().ok_or_else(not_accessible)?;
        let mut adapters = Vec::new();

        for i in 1..=max_adapter {
            let mut adapter = self.read_adapter(i, i == upstream_adapter)?;
            adapter.read_registers()?;
            adapters.push(adapter);
        }

        self.adapters = Some(adapters);

        Ok(())
    }

    /// Reads device adapters if they are not read already.
    ///
    /// If they are read does nothing. You can force re-read by calling
    /// [`read_adapters()`](Self::read_adapters).
    pub fn read_adapters_cached(&mut self) -> Result<()> {
        if self.adapters.is_none() {
            return self.read_adapters();
        }
        Ok(())
    }

    /// Returns device adapter with given number.
    pub fn adapter(&self, adapter_num: u8) -> Option<&Adapter> {
        self.adapters
            .as_ref()?
            .iter()
            .find(|a| a.adapter == adapter_num)
    }

    /// Returns mutable reference to an adapter with given number.
    pub fn adapter_mut(&mut self, adapter_num: u8) -> Option<&mut Adapter> {
        self.adapters
            .as_mut()?
            .iter_mut()
            .find(|a| a.adapter == adapter_num)
    }

    /// Returns all device adapters.
    ///
    /// Only valid to call this if [`read_adapters()`](Self::read_adapters()) has been called
    /// first.
    pub fn adapters(&self) -> Option<&Vec<Adapter>> {
        self.adapters.as_ref()
    }

    /// Returns mutable reference to all device adapters.
    ///
    /// Only valid to call this if [`read_adapters()`](Self::read_adapters()) has been called
    /// first.
    pub fn adapters_mut(&mut self) -> Option<&mut Vec<Adapter>> {
        self.adapters.as_mut()
    }

    /// Writes all changed registers back to the hardware.
    ///
    /// After this is called it is recommended to call
    /// [`read_registers()`](Self::read_registers()) to refresh the registers from the hardware.
    pub fn write_changed(&mut self) -> Result<()> {
        if self.is_saved() {
            return Err(saved_error());
        }

        let path_buf = router_path_buf(self)?;

        if let Some(regs) = &mut self.regs {
            write_changed(&path_buf, regs)?;
        }

        Ok(())
    }

    /// Runs a router operation and waits for it to complete.
    ///
    /// The router can have only one operation running, and there is nothing that prevents the
    /// kernel from starting its own in the middle. Fails with [`ErrorKind::Unsupported`] if the
    /// router does not support the operation. Other failures are in
    /// [`status()`](RouterCompletion::status).
    ///
    /// See [`Operation`](crate::router::Operation) for the operations in the USB4 spec.
    ///
    /// # Examples
    /// Read the first 4 double words of the NVM.
    /// ```no_run
    /// # use std::{io, time::Duration};
    /// # use tbtools::Address;
    /// # fn main() -> io::Result<()> {
    /// # if let Some(mut device) = tbtools::find_device(&Address::Router { domain: 0, route: 0 })? {
    /// let result = device.run_operation(0x22, Some(4 << 24), &[], Duration::from_millis(500))?;
    /// if result.status() == 0 {
    ///     println!("{:x?}", &result.data()[..4]);
    /// }
    /// # }
    /// # Ok(())
    /// # }
    /// ```
    pub fn run_operation(
        &mut self,
        opcode: u16,
        metadata: Option<u32>,
        data: &[u32],
        timeout: Duration,
    ) -> Result<RouterCompletion> {
        let invalid_input = |message| Error::new(ErrorKind::InvalidInput, message);

        if !self.is_router() {
            return Err(invalid_input("router expected"));
        }
        if self.is_saved() {
            return Err(saved_error());
        }
        if self.usb4_version().is_none() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "only USB4 routers support router operations",
            ));
        }
        if data.len() > usize::from(ROUTER_CS_25 - ROUTER_CS_9) {
            return Err(invalid_input("too much data"));
        }

        self.read_registers()?;
        if self.router_value(ROUTER_CS_26)? & ROUTER_CS_26_OV != 0 {
            return Err(Error::new(
                ErrorKind::ResourceBusy,
                "another router operation is running",
            ));
        }

        // These are written in this order so the operation is started last.
        for (offset, value) in (ROUTER_CS_9..)
            .zip(data.iter().copied())
            .chain(metadata.map(|metadata| (ROUTER_CS_25, metadata)))
            .chain([(ROUTER_CS_26, u32::from(opcode) | ROUTER_CS_26_OV)])
        {
            self.register_by_offset_mut(offset)
                .ok_or_else(not_accessible)?
                .set_value(value);
        }
        self.write_changed()?;

        let start = Instant::now();
        loop {
            // Check this first so that there is always one read after the timeout.
            let expired = start.elapsed() >= timeout;

            self.read_registers()?;
            let value = self.router_value(ROUTER_CS_26)?;

            if value & ROUTER_CS_26_OV == 0 {
                if value & ROUTER_CS_26_ONS != 0 {
                    return Err(Error::new(
                        ErrorKind::Unsupported,
                        format!("router operation {opcode:#x} is not supported"),
                    ));
                }
                return Ok(RouterCompletion {
                    status: ((value & ROUTER_CS_26_STATUS_MASK) >> ROUTER_CS_26_STATUS_SHIFT) as u8,
                    metadata: self.router_value(ROUTER_CS_25)?,
                    data: (ROUTER_CS_9..ROUTER_CS_25)
                        .map(|offset| self.router_value(offset))
                        .collect::<Result<_>>()?,
                });
            }
            if expired {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    format!("router operation {opcode:#x} timed out"),
                ));
            }

            thread::sleep(Duration::from_millis(5));
        }
    }

    fn router_value(&self, offset: u16) -> Result<u32> {
        self.register_by_offset(offset)
            .map(Register::value)
            .ok_or_else(not_accessible)
    }

    /// Reads device DROM and makes it available through [`drom()`](Self::drom).
    ///
    /// This requires that the kernel supports exposing DROM contents via debugfs which was added
    /// only recently.
    pub fn read_drom(&mut self) -> Result<()> {
        if self.is_saved() {
            return self
                .drom
                .as_ref()
                .map(|_| ())
                .ok_or_else(|| Error::from(ErrorKind::NotFound));
        }

        self.read_adapters()?;

        let mut path_buf = path_buf()?;
        path_buf.push(self.kernel_name());
        path_buf.push(DEBUGFS_DROM);

        let mut bytes = Vec::new();
        let mut file = File::open(path_buf)?;
        file.read_to_end(&mut bytes)?;

        self.drom = Some(Drom::parse(&bytes, self.adapters().unwrap())?);

        Ok(())
    }

    /// Returns device DROM if available.
    ///
    /// You must call [`read_drom()`](Self::read_drom) prior calling this.
    pub fn drom(&self) -> Option<&Drom> {
        self.drom.as_ref()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn credits() {
        let credits = Credits::parse(
            "# pool used total\ncommon 56 118\nUSB3-GenX 0 2\n\
             # shared pool credits users paths\nshared common 14 3 2\n",
        )
        .unwrap();
        let pools: Vec<_> = credits
            .pools()
            .iter()
            .map(|p| (p.name(), p.used(), p.total()))
            .collect();
        assert_eq!(pools, [("common", 56, 118), ("USB3-GenX", 0, 2)]);
        let shared = credits.shared().unwrap();
        assert_eq!(shared.pool(), Some("common"));
        assert_eq!(
            (shared.credits(), shared.users(), shared.paths()),
            (14, 3, 2)
        );

        let summary = |c: &Credits| (c.used(), c.reserved(), c.total());
        assert_eq!(summary(&credits), (54, 2, 118));
        let credits = Credits::parse("common 103 158\nDP 1 2\nDMA 0 1\n").unwrap();
        assert_eq!(summary(&credits), (101, 2, 158));
        let credits = Credits::parse("common 12 58\nDP 0 3\nPCIe 0 9\n").unwrap();
        assert_eq!(summary(&credits), (0, 12, 58));

        let credits = Credits::parse("common 0 0\nshared - 0 0 0\n").unwrap();
        assert_eq!(summary(&credits), (0, 0, 0));
        assert_eq!(credits.shared().unwrap().pool(), None);
        assert!(Credits::parse("common 0 0\n").unwrap().shared().is_none());
        assert!(Credits::parse("common 0\n").is_err());
        assert!(Credits::parse("common x 0\n").is_err());
    }

    #[test]
    fn access() {
        for space in ["router", "adapter", "path"] {
            for desc in NAMES[space].as_array().unwrap() {
                let metadata = Metadata::parse(desc).unwrap();
                let name = &metadata.name;
                let unnamed = desc.get("unnamed").and_then(Value::as_array);
                let mut seen = 0;

                for bits in unnamed.into_iter().flatten() {
                    assert!(Access::parse(bits).is_some(), "{name}");
                    let range = BitField::parse_range(bits).unwrap();
                    let mask = genmask_t!(u32, *range.end() as u32, *range.start() as u32);
                    assert_eq!(seen & mask, 0, "{name}");
                    seen |= mask;
                }
                for field in metadata.fields.iter().flatten() {
                    let range = field.range();
                    let mask = genmask_t!(u32, *range.end() as u32, *range.start() as u32);
                    assert_eq!(seen & mask, 0, "{name} {}", field.name());
                    seen |= mask;
                }
                // Vendor specific capabilities are not in the spec.
                if metadata.vs_cap_id.is_none() && unnamed.is_some() {
                    assert_eq!(seen, u32::MAX, "{name}");
                }
            }
        }
    }

    #[test]
    fn set_field() {
        let mut metadata =
            Metadata::with_adapter_type_and_offset("adapter", Type::PcieDown, 0).unwrap();
        metadata.retain(|m| m.name == "ADP_PCIE_CS_0");
        let mut reg = Register {
            offset: 0,
            relative_offset: 0,
            cap_id: 0,
            vs_cap_id: 0,
            value: 0x2186_043a,
            changed: false,
            metadata: metadata.pop(),
        };

        assert!(reg.set_field("Capability ID", 0x100).is_err());
        assert!(reg.set_field("PE", 2).is_err());
        assert!(reg.set_field("Nope", 0).is_err());
        assert_eq!(reg.value(), 0x2186_043a);
        assert!(!reg.is_changed());

        reg.set_field("PE", 1).unwrap();
        reg.set_field("Capability ID", 0xff).unwrap();
        assert_eq!(reg.value(), 0xa186_ff3a);
        assert!(reg.is_changed());
    }

    #[test]
    fn write_only_once() {
        let path = std::env::temp_dir().join(format!("tbtools-write-{}", std::process::id()));
        let mut regs = vec![
            Register::from_saved(1, 1, 0, 0, 0x10, None),
            Register::from_saved(2, 2, 0, 0, 0x20, None),
        ];
        let write = |regs: &mut [Register]| {
            File::create(&path).unwrap();
            write_changed(&path, regs).unwrap();
            let contents = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            contents
        };

        regs[1].set_value(0x21);
        assert_eq!(write(&mut regs), "0x0002 0x00000021\n");
        assert_eq!(write(&mut regs), "");
        regs[0].set_value(0x10);
        assert_eq!(write(&mut regs), "0x0001 0x00000010\n");
    }

    #[test]
    fn access_problem_types() {
        let problems = |old, new| access_problems(0xf0, 0x0f, old, new);

        assert!(problems(0x000, 0x100).is_empty());
        assert_eq!(problems(0x30, 0x10), ["changes vendor defined bits 0x20"]);
        assert_eq!(problems(0x0, 0x3), ["sets reserved bits 0x3"]);
        assert_eq!(problems(0x1, 0x3), ["sets reserved bits 0x2"]);
        assert!(problems(0x3, 0x0).is_empty());
        assert_eq!(problems(0x0, 0x11).len(), 2);
    }

    #[test]
    fn write_problems() {
        let mut reg = Register::basic(ConfigSpace::Router, None, 0, 0x1234_8087).unwrap();

        reg.set_value(0x1234_8086);
        assert_eq!(
            reg.write_problems(0x1234_8087),
            ["writing read-only fields of ROUTER_CS_0 has no effect: Vendor ID"]
        );
        assert!(reg.write_problems(0x1234_8086).is_empty());
    }

    #[test]
    fn access_mask() {
        let mut metadata =
            Metadata::with_adapter_type_and_offset("adapter", Type::PcieDown, 0).unwrap();
        metadata.retain(|m| m.name == "ADP_PCIE_CS_0");
        let access = metadata[0].access;

        // Everything else than Path Enable.
        assert_eq!(access.read_only() | access.vendor_defined(), 0x7fff_ffff);
        assert_eq!(access.vendor_defined(), 0x61f0_0000);
        assert_eq!(access.reserved_zero(), 0);

        let with_name = |kind| AccessMask::with_name("adapter", "ADP_PCIE_CS_0", kind);
        assert_eq!(with_name(Some(Type::PcieDown)), access);
        assert_eq!(with_name(Some(Type::Lane)), AccessMask::default());
        assert_eq!(with_name(None), AccessMask::default());
    }
}
