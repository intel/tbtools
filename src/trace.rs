// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2024, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

//! Trace the transport layer configuration packet traffic and the DMA rings.
//!
//! This module allows enabling and disabling [tracepoints] in the kernel driver. The kernel must be
//! compiled with `CONFIG_TRACING=y` set. The driver exposes all the transport layer configuration
//! packet traffic through [tracepoints]. This module allows easy programmatic access to them.
//!
//! # Examples
//! The following program enables tracing programmatically.
//!
//! ```no_run
//! # use std::{io, process};
//! use tbtools::trace;
//!
//! # fn main() -> io::Result<()> {
//! // Make sure tracefs is available.
//! if let Err(err) = trace::mount() {
//!     eprintln!("failed to mount tracefs: {err}");
//!     process::exit(1);
//! }
//!
//! if !trace::supported() {
//!     eprintln!("tracing is not supported");
//!     process::exit(1);
//! }
//!
//! trace::enable()?;
//! # Ok(())
//! # }
//! ```
//! The next example dumps the contents of the live trace buffer to `stdout`.
//!
//! ```no_run
//! # use std::io;
//! use tbtools::trace;
//!
//! # fn main() -> io::Result<()> {
//! for entry in trace::live_buffer()? {
//!     println!("task: {} pid: {}", entry.task(), entry.pid());
//!
//!     let packet = entry.packet();
//!     assert!(packet.is_some());
//!     // Process the control packet.
//! }
//! # Ok(())
//! # }
//! ```
//! Iterating the [`Buffer`] only returns the control packets. Use [`Buffer::records()`] to get
//! everything that is in the buffer. This works with traces taken from another system too.
//!
//! ```no_run
//! # use std::{io, path::Path};
//! use tbtools::trace::{self, Record};
//!
//! # fn main() -> io::Result<()> {
//! for record in trace::buffer(Path::new("trace.out"))?.records() {
//!     match record {
//!         Record::Control(entry) => println!("{} route {:x}", entry.pdf(), entry.route()),
//!         Record::Log(message) => println!("{}", message.text()),
//!         other => println!("{other:?}"),
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//! The DMA rings can be traced as well if the driver supports it. Busy rings fill the trace buffer
//! quickly so these are not enabled by default.
//!
//! ```no_run
//! # use std::io;
//! use tbtools::trace::{self, Record, RingEvent};
//!
//! # fn main() -> io::Result<()> {
//! if trace::ring_supported() {
//!     // Only interested in the rings with HopID 8.
//!     trace::add_ring_filter(None, 8)?;
//!     trace::enable_ring(true)?;
//! }
//! trace::enable()?;
//!
//! // Run some traffic.
//!
//! trace::disable()?;
//! trace::clear_filters()?;
//!
//! for record in trace::live_buffer()?.records() {
//!     if let Record::Ring(entry) = record
//!         && let RingEvent::Complete(frame) = entry.event()
//!     {
//!         println!("{} ring {}: {} bytes", entry.direction(), entry.hop(), frame.size);
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! [`TextWriter`] writes the records back as text, for example after leaving out some of them.
//!
//! [tracepoints]: https://docs.kernel.org/trace/events.html

use crate::{
    Address, ConfigSpace, Pdf,
    debugfs::{BitField, BitFields, DATA_DIR, Name},
    genmask_t,
    kmsg::Message,
    util,
};
use nix::sys::time::{self, TimeVal};
use regex::Regex;
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::{
    borrow::Borrow,
    collections::{HashMap, VecDeque},
    fmt::{self, Display},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Error, ErrorKind, Read, Result, Write},
    iter,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use uuid::Uuid;

mod analysis;
mod device;
mod html;
mod operations;
mod registers;
mod router;
mod sideband;
mod text;
mod writer;

pub use analysis::Analysis;
pub use device::{
    RegisterInfo, access_problem, adapter_type, find_device, is_usb4, register_access,
    register_info,
};
pub use html::{HtmlInfo, HtmlPage};
pub use operations::{SidebandOperation, SidebandOperationStatus, find_operations};
pub use registers::{PreviousValue, Registers};
pub use router::{
    RouterOperation, RouterOperationDecoder, RouterOperationDescription, RouterOperationField,
    RouterOperationStatus,
};
pub use sideband::{
    PortOperation, SidebandAccess, SidebandDecoder, SidebandDescription, SidebandField,
    SidebandStatus, SidebandTarget,
};
pub use text::RecordedRegister;
pub use writer::TextWriter;

const TRACEFS_ROOT: &str = "/sys/kernel/tracing";
const TRACEFS_TRACE: &str = "trace";
const TRACEFS_CURRENT_TRACER: &str = "current_tracer";
const TRACEFS_TRACE_CLOCK: &str = "trace_clock";
const TRACEFS_EVENTS: &str = "events";
const TRACEFS_EVENTS_THUNDERBOLT: &str = "thunderbolt";
const TRACEFS_EVENTS_ENABLE: &str = "enable";
const TRACEFS_EVENTS_FILTER: &str = "filter";

const CONTROL_EVENTS: &[&str] = &["tb_tx", "tb_rx", "tb_event"];
const RING_EVENTS: &[&str] = &[
    "tb_ring_start",
    "tb_ring_stop",
    "tb_ring_post",
    "tb_ring_notify",
    "tb_ring_complete",
    "tb_ring_interrupt",
];

/// Notification Events.
///
/// These match directly the codes in USB4 v2.0 table 6-12.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// Event Code is not known.
    Unknown(u8),
    /// ERR_CONN.
    ErrConn,
    /// ERR_LINK.
    ErrLink,
    /// ERR_ADDR.
    ErrAddr,
    /// ERR_ADP.
    ErrAdp,
    /// ERR_ENUM.
    ErrEnum,
    /// ERR_NUA.
    ErrNua,
    /// ERR_LEN.
    ErrLen,
    /// ERR_HEC.
    ErrHec,
    /// ERR_FC.
    ErrFc,
    /// ERR_PLUG (Plug/Unplug Event).
    ErrPlug,
    /// ERR_LOCK.
    ErrLock,
    /// HP_ACK.
    HpAck,
    /// ROP_CMPLT.
    RopCmplt,
    /// POP_CMPLT.
    PopCmplt,
    /// PCIE_WAKE.
    PcieWake,
    /// DP_CON_CHANGE.
    DpConChange,
    /// LINK_RECOVERY.
    LinkRecovery,
    /// ASYM_LINK.
    AsymLink,
    /// DP_BW.
    DpBw,
    /// DPTX_DISCOVERY.
    DptxDiscovery,
}

impl Event {
    /// Is this an error instead of acknowledgment or information about a change?
    pub fn is_error(&self) -> bool {
        matches!(
            self,
            Self::ErrConn
                | Self::ErrLink
                | Self::ErrAddr
                | Self::ErrAdp
                | Self::ErrEnum
                | Self::ErrNua
                | Self::ErrLen
                | Self::ErrHec
                | Self::ErrFc
                | Self::ErrPlug
                | Self::ErrLock
        )
    }
}

impl Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = match *self {
            Self::ErrConn => "ERR_CONN",
            Self::ErrLink => "ERR_LINK",
            Self::ErrAddr => "ERR_ADDR",
            Self::ErrAdp => "ERR_ADP",
            Self::ErrEnum => "ERR_ENUM",
            Self::ErrNua => "ERR_NUA",
            Self::ErrLen => "ERR_LEN",
            Self::ErrHec => "ERR_HEC",
            Self::ErrFc => "ERR_FC",
            Self::ErrPlug => "ERR_PLUG",
            Self::ErrLock => "ERR_LOCK",
            Self::HpAck => "HP_ACK",
            Self::RopCmplt => "ROP_CMPLT",
            Self::PopCmplt => "POP_CMPLT",
            Self::PcieWake => "PCIE_WAKE",
            Self::DpConChange => "DP_CON_CHANGE",
            Self::LinkRecovery => "LINK_RECOVERY",
            Self::AsymLink => "ASYM_LINK",
            Self::DpBw => "DP_BW",
            Self::DptxDiscovery => "DPTX_DISCOVERY",
            Self::Unknown(code) => {
                return write!(f, "{code}");
            }
        };
        write!(f, "{s}")
    }
}

impl From<u8> for Event {
    fn from(ec: u8) -> Self {
        match ec {
            0 => Self::ErrConn,
            1 => Self::ErrLink,
            2 => Self::ErrAddr,
            4 => Self::ErrAdp,
            7 => Self::HpAck,
            8 => Self::ErrEnum,
            9 => Self::ErrNua,
            11 => Self::ErrLen,
            12 => Self::ErrHec,
            13 => Self::ErrFc,
            14 => Self::ErrPlug,
            15 => Self::ErrLock,
            32 => Self::DpBw,
            33 => Self::RopCmplt,
            34 => Self::PopCmplt,
            35 => Self::PcieWake,
            36 => Self::DpConChange,
            37 => Self::DptxDiscovery,
            38 => Self::LinkRecovery,
            39 => Self::AsymLink,
            _ => Self::Unknown(ec),
        }
    }
}

impl Serialize for Event {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

#[derive(Debug)]
struct Metadata {
    offset: u16,
    name: Option<String>,
    bitfields: Option<Vec<BitField>>,
    packet_type: Option<String>,
}

impl Metadata {
    /// Double word offset inside the packet.
    pub fn offset(&self) -> u16 {
        self.offset
    }

    /// Returns "Packet Type" if this is such field.
    pub fn packet_type(&self) -> Option<&str> {
        self.packet_type.as_deref()
    }
}

fn parse_field_metadata(value: &Value) -> Option<Metadata> {
    let offset = value.get("offset")?.as_u64()? as u16;
    let name = value.get("name").and_then(|n| n.as_str()).map(String::from);
    let bitfields = BitField::parse(value);
    let packet_type = value
        .get("packet_type")
        .and_then(|n| n.as_str())
        .map(String::from);

    Some(Metadata {
        offset,
        name,
        bitfields,
        packet_type,
    })
}

fn parse_fields_metadata(value: &Value) -> Option<Vec<Metadata>> {
    let mut metadata = Vec::new();

    for v in value.as_array()? {
        metadata.push(parse_field_metadata(v)?);
    }

    Some(metadata)
}

fn parse_xdomain_metadata(value: &Value) -> Option<HashMap<Uuid, Vec<Metadata>>> {
    let json = value.as_object()?;

    let mut metadata = HashMap::new();

    for key in json.keys() {
        let uuid = if key == "header" {
            Uuid::nil()
        } else {
            Uuid::parse_str(key).ok()?
        };

        let field_metadata = parse_fields_metadata(json.get(key)?)?;
        metadata.insert(uuid, field_metadata);
    }

    Some(metadata)
}

fn parse_control_metadata(value: &Value) -> Option<HashMap<u32, Vec<Metadata>>> {
    let mut metadata = HashMap::new();

    let values = value.as_array()?;
    for v in values {
        let pdf = v.get("pdf")?.as_u64()? as u32;
        let field_metadata = parse_fields_metadata(v.get("fields")?)?;

        metadata.insert(pdf, field_metadata);
    }

    Some(metadata)
}

// Pull in the field descriptions.
static CONTROL_FIELDS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(
        DATA_DIR
            .get_file("control.json")
            .unwrap()
            .contents_utf8()
            .unwrap(),
    )
    .unwrap()
});

static CONTROL_METADATA: LazyLock<HashMap<u32, Vec<Metadata>>> =
    LazyLock::new(|| parse_control_metadata(&CONTROL_FIELDS).unwrap());

static XDOMAIN_FIELDS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(
        DATA_DIR
            .get_file("xdomain.json")
            .unwrap()
            .contents_utf8()
            .unwrap(),
    )
    .unwrap()
});

static XDOMAIN_METADATA: LazyLock<HashMap<Uuid, Vec<Metadata>>> =
    LazyLock::new(|| parse_xdomain_metadata(&XDOMAIN_FIELDS).unwrap());

/// Single double word field inside a [`ControlPacket`].
///
/// If packet type is known the field may be split into several [`BitField`]s that can be acccessed
/// separately.
#[derive(Debug)]
pub struct Field<'a> {
    offset: u16,
    value: u32,
    metadata: Option<&'a Metadata>,
}

impl Field<'_> {
    /// Returns double word offset inside the packet.
    pub fn offset(&self) -> u16 {
        self.offset
    }

    /// Returns value of the field.
    pub fn value(&self) -> u32 {
        self.value
    }
}

impl Name for Field<'_> {
    /// Returns name of the field if known.
    fn name(&self) -> Option<&str> {
        self.metadata?.name.as_deref()
    }
}

impl BitFields<u32> for Field<'_> {
    /// Returns fields if this [`Field`] contains [`BitField`]s.
    fn fields(&self) -> Option<&Vec<BitField>> {
        self.metadata?.bitfields.as_ref()
    }

    /// Returns value of the given field.
    fn field_value(&self, field: &BitField) -> u32 {
        let mask = genmask_t!(
            u32,
            *field.range().end() as u32,
            *field.range().start() as u32
        );
        let shift = *field.range().start();

        (self.value & mask) >> shift
    }
}

/// Transport layer control packet parsed from the trace [`Entry`].
///
/// The contained information except of what is returned by [`ControlPacket::pdf()`] is completely
/// parsed from the double word data that is coming from the [`Entry::data()`].
pub struct ControlPacket<'a> {
    pdf: Pdf,
    fields: Vec<Field<'a>>,
    data_start: Option<u16>,
    data: Option<&'a [u32]>,
    uuid: Option<Uuid>,
}

impl<'a> ControlPacket<'a> {
    /// Returns [`Pdf`] of this packet.
    pub fn pdf(&self) -> Pdf {
        self.pdf
    }

    /// Returns parsed route string.
    ///
    /// This is unmodified route string that includes also the `CM` bit if it is set.
    pub fn route(&self) -> u64 {
        let values: Vec<u64> = self.fields[0..=1].iter().map(|f| f.value as u64).collect();
        (values[0] << 32) | values[1]
    }

    /// Is the CM bit set in the route string?
    pub fn cm(&self) -> bool {
        self.route() & (1 << 63) != 0
    }

    /// Returns `Adapter Num` from the packet.
    pub fn adapter_num(&self) -> Option<u8> {
        Some(
            self.field_by_bitfield_name("Adapter Num")?
                .field("Adapter Num") as u8,
        )
    }

    /// Returns `Address` field of Read/Write packet and `Offset` field of Inter-Domain packet.
    /// This is the start register address or the directory block offset.
    pub fn data_address(&self) -> Option<u16> {
        if self.is_xdomain() {
            Some(self.field_by_bitfield_name("Offset")?.field("Offset") as u16)
        } else {
            Some(self.field_by_bitfield_name("Address")?.field("Address") as u16)
        }
    }

    /// Returns the double word offset inside this packet where the first data double word is.
    pub fn data_start(&self) -> Option<u16> {
        self.data_start
    }

    /// Returns `Read Size` or `Write Size` of Read/Write packet and `Properties Block Size`
    /// Inter-Domain packet.
    pub fn data_size(&self) -> Option<u16> {
        if self.is_read() {
            Some(self.field_by_bitfield_name("Read Size")?.field("Read Size") as u16)
        } else if self.is_write() {
            Some(
                self.field_by_bitfield_name("Write Size")?
                    .field("Write Size") as u16,
            )
        } else if self.is_xdomain() {
            Some(
                self.field_by_bitfield_name("Properties Block Size")?
                    .field("Properties Block Size") as u16,
            )
        } else {
            None
        }
    }

    /// Returns the raw data inside the packet.
    ///
    /// For Intra-domain packets this is the actual Read/Write configuration space data, and for
    /// Inter-domain packets this is the properties block data.
    pub fn data(&self) -> Option<&[u32]> {
        self.data
    }

    /// Returns [`true`] if this is Read packet.
    pub fn is_read(&self) -> bool {
        self.pdf() == Pdf::ReadRequest || self.pdf() == Pdf::ReadResponse
    }

    /// Returns [`true`] if this is Write packet.
    pub fn is_write(&self) -> bool {
        self.pdf() == Pdf::WriteRequest || self.pdf() == Pdf::WriteResponse
    }

    /// Returns [`true`] if this is Inter-Domain packet.
    pub fn is_xdomain(&self) -> bool {
        self.pdf() == Pdf::XdomainRequest || self.pdf() == Pdf::XdomainResponse
    }

    /// Returns Inter-Domain protocol UUID.
    pub fn uuid(&self) -> Option<&Uuid> {
        self.uuid.as_ref()
    }

    /// Returns UUID from Inter-Domain packet by given name.
    pub fn uuid_by_name(&self, name: &str) -> Option<Uuid> {
        let uuid: Vec<_> = self
            .fields
            .iter()
            .filter(|f| {
                if let Some(n) = f.name() {
                    n == name
                } else {
                    false
                }
            })
            .map(|f| f.value)
            .collect();

        util::u32_to_uuid(&uuid)
    }

    /// Returns the `Packet Type` field from Inter-Domain packet.
    pub fn packet_type(&self) -> Option<(u32, &str)> {
        if let Some(field) = self.fields.iter().find(|f| f.has_field("Packet Type")) {
            let bitfield = field.field_by_name("Packet Type").unwrap();
            let value = field.field_value(bitfield);

            Some((value, bitfield.value_name(value).unwrap()))
        } else {
            None
        }
    }

    /// Returns all fields in this packet.
    pub fn fields(&self) -> &Vec<Field<'_>> {
        &self.fields
    }

    /// Returns packet field by name.
    pub fn field_by_name(&self, name: &str) -> Option<&Field<'_>> {
        self.fields.iter().find(|f| f.name() == Some(name))
    }

    /// Returns packet field by double word offset.
    pub fn field_by_offset(&self, offset: u16) -> Option<&Field<'_>> {
        self.fields.get(offset as usize)
    }

    /// Returns field that has bitfield with given name.
    pub fn field_by_bitfield_name(&self, name: &str) -> Option<&Field<'_>> {
        self.fields.iter().find(|f| f.has_field(name))
    }

    fn find_xdomain_metadata(
        metadata: &'a [Metadata],
        offset: u16,
        kind: Option<&str>,
    ) -> Option<&'a Metadata> {
        let md = metadata
            .iter()
            .filter(|m| m.offset() == offset)
            .find(|m| m.packet_type() == kind);
        if md.is_some() {
            return md;
        }
        metadata
            .iter()
            .find(|m| m.packet_type().is_none() && m.offset() == offset)
    }

    fn parse_xdomain_header(data: &'a [u32], fields: &mut [Field<'a>]) {
        let metadata = &XDOMAIN_METADATA.get(&Uuid::nil()).unwrap();

        for (i, _) in data.iter().enumerate() {
            if let Some(m) = Self::find_xdomain_metadata(metadata, i as u16, None)
                && let Some(field) = fields.get_mut(i)
            {
                // Only set if None.
                if field.metadata.is_none() {
                    field.metadata = Some(m);
                }
            }
        }
    }

    fn parse_xdomain_data(uuid: &Uuid, dwords: &'a [u32], fields: &mut [Field<'a>]) {
        let metadata = &XDOMAIN_METADATA.get(uuid);
        if metadata.is_none() {
            return;
        }
        let metadata = metadata.unwrap();
        let mut kind: Option<String> = None;

        for (i, _) in dwords.iter().enumerate() {
            if let Some(m) = Self::find_xdomain_metadata(metadata, i as u16, kind.as_deref())
                && let Some(field) = fields.get_mut(i)
            {
                // Only set if None.
                if field.metadata.is_none() {
                    field.metadata = Some(m);
                }

                // Is this the "Packet Type" bitfield.
                if kind.is_none()
                    && let Some(bitfield) = field.field_by_name("Packet Type")
                {
                    kind = bitfield
                        .value_name(field.field_value(bitfield))
                        .map(|v| v.to_string());
                }
            }
        }
    }

    fn parse_xdomain(dwords: &'a [u32], fields: &mut [Field<'a>]) -> Option<Uuid> {
        Self::parse_xdomain_header(dwords, fields);

        let uuid: Vec<_> = fields
            .iter()
            .filter(|f| {
                if let Some(name) = f.name() {
                    name == "UUID"
                } else {
                    false
                }
            })
            .map(|f| f.value)
            .collect();

        let uuid = util::u32_to_uuid(&uuid)?;
        Self::parse_xdomain_data(&uuid, dwords, fields);

        Some(uuid)
    }

    fn parse(pdf: Pdf, dwords: &'a [u32]) -> Option<Self> {
        let metadata = &CONTROL_METADATA.get(&pdf.to_num()?).unwrap();
        let mut fields = Vec::new();

        for (i, d) in dwords.iter().enumerate() {
            let m = metadata.iter().find(|m| m.offset() == i as u16);

            fields.push(Field {
                offset: i as u16,
                value: *d,
                metadata: m,
            });
        }

        let mut data_start = None;
        let mut data = None;
        let mut uuid = None;

        match pdf {
            Pdf::ReadResponse | Pdf::WriteRequest => {
                let offset = metadata.len();
                // Do not trust the packet to be complete.
                data = dwords.get(offset..);
                data_start = data.map(|_| offset as u16);
            }

            Pdf::XdomainRequest | Pdf::XdomainResponse => {
                uuid = Self::parse_xdomain(dwords, &mut fields);
                if let Some(field) = fields
                    .iter()
                    .find(|f| f.has_field("Properties Block Generation"))
                {
                    let offset = field.offset() + 1;
                    data = dwords.get(offset as usize..);
                    data_start = data.map(|_| offset);
                }
            }

            _ => (),
        }

        Some(Self {
            pdf,
            fields,
            data_start,
            data,
            uuid,
        })
    }
}

fn serialize_timeval<S>(tv: &TimeVal, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(&format_args!("{}.{:06}", tv.tv_sec(), tv.tv_usec()))
}

/// The part that is common to all trace lines.
struct Header<'a> {
    task: &'a str,
    pid: u32,
    cpu: u16,
    timestamp: TimeVal,
    function: &'a str,
    payload: &'a str,
}

impl<'a> Header<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        static RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"^\s*(.+)-(\d+)\s+(?:\([^)]*\)\s+)?\[(\d+)\]\s+(?:\S+\s+)?(\d+)\.(\d+):\s+(\w+):\s*(.*?)\s*$"
            )
            .unwrap()
        });

        if line.starts_with('#') {
            return None;
        }

        let caps = RE.captures(line)?;
        Some(Self {
            task: caps.get(1)?.as_str(),
            pid: caps[2].parse().ok()?,
            cpu: caps[3].parse().ok()?,
            timestamp: TimeVal::new(
                caps[4].parse::<time::time_t>().ok()?,
                caps[5].parse::<time::suseconds_t>().ok()?,
            ),
            function: caps.get(6)?.as_str(),
            payload: caps.get(7)?.as_str(),
        })
    }
}

fn parse_kv(s: &str) -> Option<HashMap<String, String>> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+=(\w+|\[[^\]]+\])").unwrap());
    let fields: Vec<_> = RE.find_iter(s).collect();
    let mut kv = HashMap::new();

    for field in fields {
        let (key, value) = field.as_str().split_once('=')?;
        kv.insert(String::from(key), String::from(value));
    }

    Some(kv)
}

/// Single parsed trace line.
///
/// Each parsed trace line returned by [`Buffer::iter()`] contains one [`Entry`] that holds the
/// trace information.
#[derive(Debug, Serialize)]
pub struct Entry {
    task: String,
    pid: u32,
    cpu: u16,
    #[serde(serialize_with = "serialize_timeval")]
    timestamp: TimeVal,
    function: String,
    pdf: Pdf,
    size: u16,
    dropped: bool,
    domain_index: u32,
    route: u64,
    offset: Option<u16>,
    event: Option<Event>,
    dwords: Option<u16>,
    adapter_num: Option<u8>,
    cs: Option<ConfigSpace>,
    sn: Option<u8>,
    unplug: Option<u8>,
    data: Vec<u32>,
    #[serde(skip)]
    recorded: Option<Box<text::Recorded>>,
}

impl Entry {
    /// Name of the task that handled the packet.
    ///
    /// Empty if the entry is from `tbtrace` text output which does not have this, nor the PID and
    /// the CPU.
    pub fn task(&self) -> &str {
        &self.task
    }

    /// PID of the process.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Which CPU number this packet was handled.
    pub fn cpu(&self) -> u16 {
        self.cpu
    }

    /// Timestamp of the trace entry.
    pub fn timestamp(&self) -> &TimeVal {
        &self.timestamp
    }

    /// Returns the kernel function this packet originated from.
    pub fn function(&self) -> &str {
        &self.function
    }

    /// Returns Protocol Defined Field of the packet.
    pub fn pdf(&self) -> Pdf {
        self.pdf
    }

    /// Size of the packet in double words, not including CRC.
    pub fn size(&self) -> u16 {
        self.size
    }

    /// Was the packet dropped by the kernel?
    pub fn dropped(&self) -> bool {
        self.dropped
    }

    /// Returns domain number from the packet.
    pub fn domain_index(&self) -> u32 {
        self.domain_index
    }

    /// Returns route string from the packet.
    pub fn route(&self) -> u64 {
        self.route
    }

    /// Returns [`Event`] if this is notification packet.
    pub fn event(&self) -> Option<Event> {
        self.event
    }

    /// Returns double word offset in the packet.
    pub fn offset(&self) -> Option<u16> {
        self.offset
    }

    /// Returns number of double words to read or write.
    pub fn dwords(&self) -> Option<u16> {
        self.dwords
    }

    /// Adapter number if the packet was targeted to an adapter.
    pub fn adapter_num(&self) -> Option<u8> {
        match self.event() {
            // These two carry other than adapter number in "Event Info" field.
            Some(Event::RopCmplt) | Some(Event::DpConChange) => None,
            _ => self.adapter_num,
        }
    }

    /// Configuration space.
    pub fn cs(&self) -> Option<ConfigSpace> {
        self.cs
    }

    /// Sequence number from the trace entry.
    pub fn sn(&self) -> Option<u8> {
        self.sn
    }

    /// Is this unplug packet?
    pub fn unplug(&self) -> Option<bool> {
        Some(self.unplug? == 1)
    }

    /// Returns the data portion of the packet.
    pub fn data(&self) -> &[u32] {
        &self.data
    }

    /// Returns type of the adapter if it was stored in `tbtrace` text output.
    pub fn adapter_type(&self) -> Option<&str> {
        self.recorded.as_ref()?.adapter_type.as_deref()
    }

    /// Returns details of a double word in the packet if they were stored in `tbtrace` text output.
    pub fn register(&self, offset: u16) -> Option<&RecordedRegister> {
        self.recorded.as_ref()?.registers.get(offset as usize)
    }

    /// Returns parsed control packet from the trace data.
    pub fn packet(&self) -> Option<ControlPacket<'_>> {
        ControlPacket::parse(self.pdf, self.data())
    }

    fn parse_data(s: &str) -> Option<Vec<u32>> {
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]+)\]").unwrap());
        let caps = RE.captures(s)?;
        let data: Vec<u32> = caps[1]
            .split(", ")
            .filter_map(util::parse_hex::<u32>)
            .collect();

        Some(data)
    }

    #[cfg(test)]
    fn parse(line: &str) -> Option<Self> {
        Self::from_header(&Header::parse(line)?)
    }

    fn from_header(header: &Header) -> Option<Self> {
        let function = header.function;
        let kv = parse_kv(header.payload)?;

        let pdf = match kv.get("type")?.as_str() {
            "TB_CFG_PKG_READ" if function == "tb_tx" => Pdf::ReadRequest,
            "TB_CFG_PKG_READ" if function == "tb_rx" => Pdf::ReadResponse,
            "TB_CFG_PKG_WRITE" if function == "tb_tx" => Pdf::WriteRequest,
            "TB_CFG_PKG_WRITE" if function == "tb_rx" => Pdf::WriteResponse,
            "TB_CFG_PKG_ERROR" => Pdf::Notification,
            "TB_CFG_PKG_EVENT" => Pdf::HotPlugEvent,
            "TB_CFG_PKG_NOTIFY_ACK" => Pdf::NotificationAck,
            "TB_CFG_PKG_XDOMAIN_REQ" => Pdf::XdomainRequest,
            "TB_CFG_PKG_XDOMAIN_RESP" => Pdf::XdomainResponse,
            "TB_CFG_PKG_ICM_EVENT" => Pdf::IcmEvent,
            "TB_CFG_PKG_ICM_CMD" => Pdf::IcmRequest,
            "TB_CFG_PKG_ICM_RESP" => Pdf::IcmResponse,
            _ => Pdf::Unknown,
        };

        let size = kv.get("size")?.parse::<u16>().ok()?;
        let dropped = kv
            .get("dropped")
            .map_or(0, |d| d.parse::<u8>().unwrap_or(0))
            == 1;
        let domain_index = kv.get("domain")?.parse::<u32>().ok()?;
        let route = util::parse_route(kv.get("route")?).ok()?;
        let offset = kv.get("offset").and_then(|o| util::parse_hex::<u16>(o));
        let event: Option<Event> = kv
            .get("error")
            .and_then(|o| util::parse_hex::<u8>(o))
            .map(|e| e.into());
        let dwords = kv.get("len").and_then(|l| l.parse::<u16>().ok());
        let adapter_num = kv.get("port").and_then(|p| p.parse::<u8>().ok());
        let cs: Option<ConfigSpace> = kv
            .get("config")
            .and_then(|cs| util::parse_hex::<u8>(cs))
            .map(|cs| cs.into());
        let sn = kv.get("seq").and_then(|s| s.parse::<u8>().ok());
        let unplug = kv.get("unplug").and_then(|s| util::parse_hex::<u8>(s));
        let data = Self::parse_data(kv.get("data")?)?;

        let entry = Self {
            task: header.task.to_string(),
            pid: header.pid,
            cpu: header.cpu,
            timestamp: header.timestamp,
            function: function.to_string(),
            pdf,
            size,
            dropped,
            domain_index,
            route,
            offset,
            event,
            dwords,
            adapter_num,
            cs,
            sn,
            unplug,
            data,
            recorded: None,
        };

        Some(entry)
    }
}

/// Direction of the DMA ring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RingDirection {
    /// Transmit ring.
    Tx,
    /// Receive ring.
    Rx,
}

impl Display for RingDirection {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Tx => write!(f, "TX"),
            Self::Rx => write!(f, "RX"),
        }
    }
}

/// Frame in a DMA ring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RingFrame {
    /// Descriptor index in the ring.
    pub desc: u16,
    /// DMA address of the frame.
    pub addr: u64,
    /// Size of the frame in bytes. This is `0` for receive frames that are not completed yet.
    pub size: u32,
    /// Start of Frame PDF.
    pub sof: u8,
    /// End of Frame PDF.
    pub eof: u8,
    /// Raw descriptor flags. See [`RingEntry::flag_names()`].
    pub flags: u32,
}

/// What happened in the DMA ring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RingEvent {
    /// Ring was started.
    Start {
        /// Number of descriptors.
        size: u32,
        /// Raw ring flags. See [`RingEntry::flag_names()`].
        flags: u32,
        /// Transmit HopID used for end-to-end flow control credits.
        e2e_tx_hop: u16,
        /// Mask of PDFs starting a frame.
        sof_mask: u16,
        /// Mask of PDFs ending a frame.
        eof_mask: u16,
    },
    /// Ring was stopped.
    Stop {
        /// Next descriptor to be posted.
        head: u16,
        /// Next descriptor the driver expects to complete.
        tail: u16,
        /// Next descriptor the hardware is going to process.
        hw_index: u16,
    },
    /// Frame was posted to the ring.
    Post(RingFrame),
    /// Hardware was notified about the posted frames.
    Notify {
        /// Next descriptor to be posted. This is what is written to the hardware.
        head: u16,
        /// Next descriptor the driver expects to complete.
        tail: u16,
    },
    /// Driver processed frame completed by the hardware.
    Complete(RingFrame),
    /// Ring interrupt triggered.
    Interrupt {
        /// Next descriptor to be posted.
        head: u16,
        /// Next descriptor the driver expects to complete.
        tail: u16,
    },
}

/// Single parsed DMA ring trace line.
#[derive(Clone, Debug)]
pub struct RingEntry {
    task: String,
    pid: u32,
    cpu: u16,
    timestamp: TimeVal,
    function: String,
    direction: RingDirection,
    hop: u16,
    domain_index: u32,
    event: RingEvent,
}

impl RingEntry {
    const FLAG_COMPLETED: u32 = 1 << 1;
    const RING_FLAGS: &[&'static str; 4] = &["NO_SUSPEND", "FRAME", "E2E", "NO_INTERRUPT"];
    const TX_FLAGS: &[&'static str; 4] = &["ISOCH", "COMPLETED", "POSTED", "INTERRUPT"];
    // Same bits have different meaning in completed receive descriptors.
    const RX_FLAGS: &[&'static str; 4] = &["CRC_ERROR", "COMPLETED", "BUFFER_OVERRUN", "INTERRUPT"];

    /// Name of the task that was running.
    pub fn task(&self) -> &str {
        &self.task
    }

    /// PID of the process.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Which CPU number this was running.
    pub fn cpu(&self) -> u16 {
        self.cpu
    }

    /// Timestamp of the trace entry.
    pub fn timestamp(&self) -> &TimeVal {
        &self.timestamp
    }

    /// Returns name of the trace event.
    pub fn function(&self) -> &str {
        &self.function
    }

    /// Is this transmit or receive ring.
    pub fn direction(&self) -> RingDirection {
        self.direction
    }

    /// HopID of the ring.
    pub fn hop(&self) -> u16 {
        self.hop
    }

    /// Returns domain number of the ring.
    pub fn domain_index(&self) -> u32 {
        self.domain_index
    }

    /// Returns what happened in the ring.
    pub fn event(&self) -> &RingEvent {
        &self.event
    }

    /// Returns names of the ring or descriptor flags that are set.
    pub fn flag_names(&self) -> Vec<&'static str> {
        let (flags, names) = match self.event {
            RingEvent::Start { flags, .. } => (flags, Self::RING_FLAGS),
            RingEvent::Post(frame) | RingEvent::Complete(frame)
                if self.direction == RingDirection::Rx
                    && frame.flags & Self::FLAG_COMPLETED != 0 =>
            {
                (frame.flags, Self::RX_FLAGS)
            }
            RingEvent::Post(frame) | RingEvent::Complete(frame) => (frame.flags, Self::TX_FLAGS),
            _ => return Vec::new(),
        };

        names
            .iter()
            .enumerate()
            .filter(|(i, _)| flags & (1 << i) != 0)
            .map(|(_, name)| *name)
            .collect()
    }

    /// Returns names of the flags that tell the frame was not received correctly.
    pub fn error_names(&self) -> Vec<&'static str> {
        self.flag_names()
            .into_iter()
            .filter(|name| matches!(*name, "CRC_ERROR" | "BUFFER_OVERRUN"))
            .collect()
    }

    fn from_header(header: &Header) -> Option<Self> {
        let kv = parse_kv(header.payload)?;

        let dec = |key: &str| kv.get(key)?.parse::<u32>().ok();
        let index = |key: &str| kv.get(key)?.parse::<u16>().ok();
        let hex = |key: &str| util::parse_hex::<u64>(kv.get(key)?);

        let direction = match kv.get("ring")?.as_str() {
            "tx" => RingDirection::Tx,
            "rx" => RingDirection::Rx,
            _ => return None,
        };
        let frame = || {
            Some(RingFrame {
                desc: index("desc")?,
                addr: hex("addr")?,
                size: dec("size")?,
                sof: dec("sof")? as u8,
                eof: dec("eof")? as u8,
                flags: hex("flags")? as u32,
            })
        };
        let event = match header.function {
            "tb_ring_start" => RingEvent::Start {
                size: dec("size")?,
                flags: hex("flags")? as u32,
                e2e_tx_hop: index("e2e_tx_hop")?,
                sof_mask: hex("sof_mask")? as u16,
                eof_mask: hex("eof_mask")? as u16,
            },
            "tb_ring_stop" => RingEvent::Stop {
                head: index("head")?,
                tail: index("tail")?,
                hw_index: index("hw_index")?,
            },
            "tb_ring_post" => RingEvent::Post(frame()?),
            "tb_ring_notify" => RingEvent::Notify {
                head: index("head")?,
                tail: index("tail")?,
            },
            "tb_ring_complete" => RingEvent::Complete(frame()?),
            "tb_ring_interrupt" => RingEvent::Interrupt {
                head: index("head")?,
                tail: index("tail")?,
            },
            _ => return None,
        };

        Some(Self {
            task: header.task.to_string(),
            pid: header.pid,
            cpu: header.cpu,
            timestamp: header.timestamp,
            function: header.function.to_string(),
            direction,
            hop: index("hop")?,
            domain_index: dec("domain")?,
            event,
        })
    }
}

/// Trace line that is not from the Thunderbolt/USB4 driver.
#[derive(Clone, Debug)]
pub struct OtherEntry {
    task: String,
    pid: u32,
    cpu: u16,
    timestamp: TimeVal,
    function: String,
    message: String,
}

impl OtherEntry {
    /// Name of the task that was running.
    pub fn task(&self) -> &str {
        &self.task
    }

    /// PID of the process.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Which CPU number this was running.
    pub fn cpu(&self) -> u16 {
        self.cpu
    }

    /// Timestamp of the trace entry.
    pub fn timestamp(&self) -> &TimeVal {
        &self.timestamp
    }

    /// Returns name of the trace event.
    pub fn function(&self) -> &str {
        &self.function
    }

    /// Returns the unparsed contents.
    pub fn message(&self) -> &str {
        &self.message
    }

    fn from_header(header: &Header) -> Self {
        Self {
            task: header.task.to_string(),
            pid: header.pid,
            cpu: header.cpu,
            timestamp: header.timestamp,
            function: header.function.to_string(),
            message: header.payload.to_string(),
        }
    }
}

/// Any line in the trace [`Buffer`].
#[derive(Debug)]
pub enum Record {
    /// Control packet.
    Control(Entry),
    /// DMA ring event.
    Ring(RingEntry),
    /// Trace event from some other part of the kernel.
    Other(OtherEntry),
    /// Kernel log message. The input can have these if it is text output of `tbtrace`.
    Log(Message),
}

impl Record {
    /// Timestamp of the trace entry.
    pub fn timestamp(&self) -> &TimeVal {
        match self {
            Self::Control(entry) => entry.timestamp(),
            Self::Ring(entry) => entry.timestamp(),
            Self::Other(entry) => entry.timestamp(),
            Self::Log(message) => message.timestamp(),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let header = Header::parse(line)?;

        if CONTROL_EVENTS.contains(&header.function)
            && let Some(entry) = Entry::from_header(&header)
        {
            return Some(Self::Control(entry));
        }
        if RING_EVENTS.contains(&header.function)
            && let Some(entry) = RingEntry::from_header(&header)
        {
            return Some(Self::Ring(entry));
        }

        Some(Self::Other(OtherEntry::from_header(&header)))
    }
}

fn path_buf() -> Result<PathBuf> {
    let path_buf = PathBuf::from(TRACEFS_ROOT);

    if !path_buf.exists() {
        return Err(Error::from(ErrorKind::NotFound));
    }

    Ok(path_buf)
}

fn trace_events_thunderbolt_path(attr: &str) -> Result<PathBuf> {
    let mut path_buf = path_buf()?;

    path_buf.push(TRACEFS_EVENTS);
    path_buf.push(TRACEFS_EVENTS_THUNDERBOLT);
    path_buf.push(attr);

    Ok(path_buf)
}

/// Mounts tracefs if not already mounted. User must be `root`.
///
/// Call this before any other function in this module to make sure tracefs is properly mounted.
pub fn mount() -> Result<()> {
    util::mount_fs("tracefs", TRACEFS_ROOT)
}

/// Returns [`true`] if tracing of Thunderbolt/USB4 driver is supported.
///
/// If this returns [`false`] either the driver is not recent enough or you don't have
/// `CONFIG_TRACING=y` in your kernel configuration.
pub fn supported() -> bool {
    if let Ok(path_buf) = trace_events_thunderbolt_path(TRACEFS_EVENTS_ENABLE) {
        let file = File::open(path_buf);
        if file.is_ok() {
            return true;
        }
    }

    false
}

/// Adds tracing filter.
///
/// Allows filtering traffic that enters the trace buffer. Currently only supports
/// [`Address::Domain`].
pub fn add_filter(address: &Address) -> Result<()> {
    if let Address::Domain { domain } = address {
        let path_buf = trace_events_thunderbolt_path(TRACEFS_EVENTS_FILTER)?;
        let file = OpenOptions::new().append(true).open(path_buf)?;
        let mut writer = BufWriter::new(file);

        writeln!(&mut writer, "index == {domain}")?;

        return writer.flush();
    }

    Err(Error::from(ErrorKind::InvalidInput))
}

/// Limits the ring events that enter the trace buffer to given ring.
pub fn add_ring_filter(domain: Option<u8>, hop: u16) -> Result<()> {
    let filter = if let Some(domain) = domain {
        format!("index == {domain} && hop == {hop}")
    } else {
        format!("hop == {hop}")
    };

    for event in RING_EVENTS {
        write_event_attribute(&format!("{event}/{TRACEFS_EVENTS_FILTER}"), &filter)?;
    }

    Ok(())
}

/// Removes all tracing filters.
pub fn clear_filters() -> Result<()> {
    write_event_attribute(TRACEFS_EVENTS_FILTER, "0")
}

/// Returns [`true`] if tracing is enabled.
pub fn enabled() -> bool {
    if let Ok(path_buf) = trace_events_thunderbolt_path(TRACEFS_EVENTS_ENABLE)
        && let Ok(enable) = fs::read_to_string(path_buf)
        // This is X if only some of the events are enabled.
        && enable.trim() != "0"
    {
        return true;
    }

    false
}

fn set_trace_attribute(attribute: &str, value: &str) -> Result<()> {
    let mut path_buf = path_buf()?;
    path_buf.push(attribute);

    let file = OpenOptions::new().write(true).open(path_buf)?;
    let mut writer = BufWriter::new(file);

    writeln!(&mut writer, "{value}")?;

    writer.flush()
}

fn set_current_tracer(tracer: &str) -> Result<()> {
    set_trace_attribute(TRACEFS_CURRENT_TRACER, tracer)
}

fn set_trace_clock(clock: &str) -> Result<()> {
    set_trace_attribute(TRACEFS_TRACE_CLOCK, clock)
}

fn write_event_attribute(attr: &str, value: &str) -> Result<()> {
    let path_buf = trace_events_thunderbolt_path(attr)?;
    let mut file = OpenOptions::new().write(true).open(path_buf)?;

    // The kernel handles each write separately so this must be done in one go.
    file.write_all(format!("{value}\n").as_bytes())
}

fn enable_events(events: &[&str], enable: bool) -> Result<()> {
    for event in events {
        write_event_attribute(
            &format!("{event}/{TRACEFS_EVENTS_ENABLE}"),
            if enable { "1" } else { "0" },
        )?;
    }

    Ok(())
}

/// Enables tracing of the control packets.
pub fn enable() -> Result<()> {
    set_current_tracer("nop")?;
    // Use global clock to make sure timestamps between CPUs are synchronized. This makes it easier
    // to correlate the kernel message buffer with the trace buffer.
    set_trace_clock("global")?;
    enable_events(CONTROL_EVENTS, true)
}

/// Returns [`true`] if the driver supports tracing of the DMA rings.
pub fn ring_supported() -> bool {
    trace_events_thunderbolt_path(RING_EVENTS[0]).is_ok_and(|path_buf| path_buf.exists())
}

/// Enables or disables tracing of the DMA rings.
///
/// This is separate from [`enable()`] because busy rings easily fill the whole trace buffer.
pub fn enable_ring(enable: bool) -> Result<()> {
    enable_events(RING_EVENTS, enable)
}

/// Disables all tracing, including the DMA rings.
pub fn disable() -> Result<()> {
    write_event_attribute(TRACEFS_EVENTS_ENABLE, "0")
}

fn parse_written(line: &str) -> Option<(u64, u64)> {
    let (_, counts) = line.split_once("entries-in-buffer/entries-written:")?;
    let (entries, written) = counts.split_whitespace().next()?.split_once('/')?;
    Some((entries.parse().ok()?, written.parse().ok()?))
}

/// Buffer that is parsed from the trace input/buffer.
///
/// The input can also be text output of `tbtrace dump`, optionally merged with the kernel log.
///
/// You can create new one and then walk over each entry by calling [`iter()`](Self::iter).
pub struct Buffer<R = File> {
    reader: BufReader<R>,
    written: Option<(u64, u64)>,
    // Line that was read already but belongs to the next record.
    pending: Option<String>,
}

impl Buffer {
    /// Returns new [`Buffer`] parsed from given input path.
    fn new(path: &Path) -> Result<Self> {
        Ok(Self::from_reader(File::open(path)?))
    }
}

impl<R: Read> Buffer<R> {
    /// Returns new [`Buffer`] parsed from given reader.
    ///
    /// Use this if the trace is not in a file, for example if it comes from standard input or needs
    /// to be decompressed first.
    pub fn from_reader(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            written: None,
            pending: None,
        }
    }

    /// Returns iterator over parsed entries.
    pub fn iter(&mut self) -> &mut Self {
        self
    }

    /// Returns iterator over everything in the buffer, not just the control packets.
    pub fn records(&mut self) -> impl Iterator<Item = Record> + '_ {
        iter::from_fn(|| self.next_record())
    }

    fn next_record(&mut self) -> Option<Record> {
        loop {
            let line = self.next_line()?;
            let record = if text::is_start(&line) {
                let rest = self.lines_until_start();
                text::parse(&line, &rest)
            } else {
                Record::parse(&line)
            };
            // Skip anything that is not parsable.
            if record.is_some() {
                return record;
            }
        }
    }

    fn lines_until_start(&mut self) -> Vec<String> {
        let mut lines = Vec::new();

        while let Some(line) = self.next_line() {
            if text::is_start(&line) {
                self.pending = Some(line);
                break;
            }
            lines.push(line);
        }

        lines
    }

    /// Returns number of entries in the buffer and total number of entries written to it.
    ///
    /// If the latter is bigger the oldest entries have been overwritten. This is only available
    /// after the first entry is read and if the input has the header.
    pub fn written(&self) -> Option<(u64, u64)> {
        self.written
    }

    fn next_line(&mut self) -> Option<String> {
        if self.pending.is_some() {
            return self.pending.take();
        }

        loop {
            let mut line = Vec::new();
            if self.reader.read_until(b'\n', &mut line).ok()? == 0 {
                return None;
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.starts_with('#') {
                self.written = self.written.or_else(|| parse_written(line));
                continue;
            }
            return Some(line.to_string());
        }
    }
}

impl<R: Read> Iterator for Buffer<R> {
    type Item = Entry;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Record::Control(entry) = self.next_record()? {
                return Some(entry);
            }
        }
    }
}

fn is_received_too<R: Borrow<Record>>(
    event: &Entry,
    ahead: &mut VecDeque<R>,
    records: &mut impl Iterator<Item = R>,
) -> bool {
    // Both are recorded by the same worker but other CPUs can record something in between.
    const MAX_AHEAD: usize = 64;

    for i in 0..MAX_AHEAD {
        if i == ahead.len() {
            let Some(record) = records.next() else {
                return false;
            };
            ahead.push_back(record);
        }
        if let Record::Control(entry) = Borrow::<Record>::borrow(&ahead[i])
            && entry.pid() == event.pid()
        {
            return entry.function() == "tb_rx" && entry.data() == event.data();
        }
    }

    false
}

/// Skips events that are in the trace twice.
///
/// If the event handler does not consume the packet the kernel records it as received too.
pub fn skip_duplicates<R: Borrow<Record>>(
    mut records: impl Iterator<Item = R>,
) -> impl Iterator<Item = R> {
    let mut ahead = VecDeque::new();

    iter::from_fn(move || {
        loop {
            let record = ahead.pop_front().or_else(|| records.next())?;

            if let Record::Control(entry) = Borrow::<Record>::borrow(&record)
                && matches!(entry.pdf(), Pdf::XdomainRequest | Pdf::XdomainResponse)
                && entry.function() == "tb_event"
                && is_received_too(entry, &mut ahead, &mut records)
            {
                continue;
            }
            return Some(record);
        }
    })
}

/// Opens the current buffer in `tracefs`. The contents is text in the format of the kernel.
pub fn live_reader() -> Result<File> {
    let mut path_buf = path_buf()?;
    path_buf.push(TRACEFS_TRACE);
    File::open(path_buf)
}

/// Takes the current buffer from `tracefs` and returns parsed [`Buffer`].
pub fn live_buffer() -> Result<Buffer> {
    Ok(Buffer::from_reader(live_reader()?))
}

/// Converts the input buffer into parsed [`Buffer`].
///
/// Use [`Buffer::from_reader()`] if the input is not a file.
pub fn buffer(input: &Path) -> Result<Buffer> {
    Buffer::new(input)
}

/// Clears the current trace buffer.
pub fn clear() -> Result<()> {
    let mut path_buf = path_buf()?;
    path_buf.push(TRACEFS_TRACE);

    let file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path_buf)?;
    let mut writer = BufWriter::new(file);

    write!(&mut writer, "")?;
    writer.flush()
}

#[cfg(test)]
mod test {
    use super::*;

    pub(super) const TRACE: &str = "
# tracer: nop
#
# entries-in-buffer/entries-written: 48757/66044   #P:14
     kworker/0:1-10      [000] .....    59.259648: tb_tx: type=TB_CFG_PKG_WRITE, size=7, domain=1, route=0, offset=0x1, len=4, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000000, 0x04008001, 0x1003471b, 0x00000000, 0x80000000, 0x2000100a]
     kworker/0:1-10      [000] .....    59.259896: tb_tx: type=TB_CFG_PKG_READ, size=3, domain=1, route=0, offset=0xae, len=1, port=1, config=0x1, seq=0, data=[0x00000000, 0x00000000, 0x020820ae]
     kworker/0:1-10      [000] .....    59.260176: tb_tx: type=TB_CFG_PKG_READ, size=3, domain=1, route=0, offset=0xae, len=1, port=3, config=0x1, seq=0, data=[0x00000000, 0x00000000, 0x021820ae]
     kworker/7:1-164     [007] .....    59.266223: tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=0, route=0, offset=0x1b, len=1, port=7, config=0x2, seq=0, data=[0x80000000, 0x00000000, 0x0438201b, 0x4320033e]
     kworker/7:1-164     [007] .....    59.265381: tb_event: type=TB_CFG_PKG_EVENT, size=3, domain=0, route=0, port=5, unplug=0x0, data=[0x80000000, 0x00000000, 0x00000005]
     kworker/7:1-164     [007] .....    59.265405: tb_tx: type=TB_CFG_PKG_ERROR, size=3, domain=0, route=0, error=0x7, port=5, plug=0x2, data=[0x00000000, 0x00000000, 0x80000507]
   kworker/u28:0-11      [004] .....    60.944818: tb_tx: type=TB_CFG_PKG_READ, size=3, domain=1, route=1, offset=0x0, len=1, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000001, 0x04002000]
   kworker/u28:0-11      [004] .....    60.944992: tb_tx: type=TB_CFG_PKG_READ, size=3, domain=1, route=1, offset=0x0, len=5, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000001, 0x0400a000]
    kworker/12:1-134     [012] .....  5425.790705: tb_tx: type=TB_CFG_PKG_XDOMAIN_RESP, size=14, domain=1, route=1, data=[0x00000000, 0x00000001, 0x0000000b, 0x0ed738b6, 0xbb40ff42, 0xe290c297, 0x07ffb2c0, 0x00000002, 0x80877f49, 0x256a86f1, 0xffffffff, 0xffffffff, 0x00000000, 0x00000001]
   kworker/u28:0-11      [002] .....  5425.995295: tb_tx: type=TB_CFG_PKG_XDOMAIN_REQ, size=8, domain=1, route=1, data=[0x00000000, 0x00000001, 0x10000005, 0x0ed738b6, 0xbb40ff42, 0xe290c297, 0x07ffb2c0, 0x0000000c]
    kworker/12:1-134     [012] .....  5433.028883: tb_rx: type=TB_CFG_PKG_XDOMAIN_RESP, dropped=1, size=23, domain=1, route=1, data=[0x80000000, 0x00000001, 0x08000014, 0x9e588f79, 0x478a1636, 0x6456c697, 0xddc820a9, 0x000003d7, 0x186f7000, 0x4a0d7aa3, 0x1d925063, 0x80877f49, 0x256a86f1, 0xffffffff, 0xffffffff, 0x00000000, 0x00000002, 0x00000001, 0x00000008, 0x00000000, 0x00000000, 0x00000000, 0x00000000]
 pool-/usr/libex-3015    [011] .....   762.147904: tb_tx: type=TB_CFG_PKG_WRITE, size=4, domain=0, route=0, offset=0x39, len=1, port=9, config=0x1, seq=0, data=[0x00000000, 0x00000000, 0x02482039, 0x80000000]
";

    #[test]
    fn skip_empty_and_comments() {
        let mut lines = TRACE.lines();
        let mut entry = Entry::parse(lines.next().unwrap());
        assert!(entry.is_none());
        entry = Entry::parse(lines.next().unwrap());
        assert!(entry.is_none());
        entry = Entry::parse(lines.next().unwrap());
        assert!(entry.is_none());
        entry = Entry::parse(lines.next().unwrap());
        assert!(entry.is_none());
        entry = Entry::parse(lines.next().unwrap());
        assert!(entry.is_some());
    }

    fn lines() -> impl Iterator<Item = &'static str> {
        TRACE
            .lines()
            .filter(|l| !l.starts_with("#") && !l.is_empty())
    }

    pub(super) const RING_TRACE: &str = "
     ksoftirqd/3-34      [003] b.s2.   101.000100: tb_ring_start: ring=rx, hop=8, domain=1, size=256, flags=0xe, e2e_tx_hop=8, sof_mask=0x2, eof_mask=0x4
          <idle>-0       [000] d.h2.   101.000200: tb_ring_post: ring=tx, hop=8, domain=1, desc=5, addr=0x100000000, size=4096, sof=1, eof=2, flags=0xc
          <idle>-0       [000] d.h2.   101.000201: tb_ring_notify: ring=tx, hop=8, domain=1, head=6, tail=5
          <idle>-0       [000] d.h2.   101.000202: tb_ring_interrupt: ring=rx, hop=8, domain=1, head=4, tail=0
 Isolated Web Co-4242    [011] ..s1.   101.000300: tb_ring_complete: ring=rx, hop=8, domain=1, desc=2, addr=0x10000a000, size=4096, sof=1, eof=2, flags=0x7
          <idle>-0       [000] d.h2.   101.000400: tb_ring_stop: ring=tx, hop=8, domain=1, head=5, tail=3, hw_index=4
          <idle>-0       [000] d.h2.   101.000500: tbnet_tx_skb: skb=0000: a len=10
";

    #[test]
    fn parse_ring_records() {
        let records: Vec<_> = RING_TRACE.lines().filter_map(Record::parse).collect();
        assert_eq!(records.len(), 7);
        let rings: Vec<_> = records
            .iter()
            .filter_map(|r| match r {
                Record::Ring(entry) => Some(entry),
                _ => None,
            })
            .collect();
        assert_eq!(rings.len(), 6);

        assert_eq!(rings[0].direction(), RingDirection::Rx);
        assert_eq!(rings[0].hop(), 8);
        assert_eq!(rings[0].domain_index(), 1);
        assert_eq!(rings[0].flag_names(), ["FRAME", "E2E", "NO_INTERRUPT"]);
        assert_eq!(
            *rings[0].event(),
            RingEvent::Start {
                size: 256,
                flags: 0xe,
                e2e_tx_hop: 8,
                sof_mask: 2,
                eof_mask: 4
            }
        );
        assert_eq!(rings[1].flag_names(), ["POSTED", "INTERRUPT"]);
        assert_eq!(
            *rings[1].event(),
            RingEvent::Post(RingFrame {
                desc: 5,
                addr: 0x100000000,
                size: 4096,
                sof: 1,
                eof: 2,
                flags: 0xc
            })
        );
        assert_eq!(*rings[2].event(), RingEvent::Notify { head: 6, tail: 5 });
        assert_eq!(*rings[3].event(), RingEvent::Interrupt { head: 4, tail: 0 });
        assert_eq!(rings[4].task(), "Isolated Web Co");
        assert_eq!(rings[4].pid(), 4242);
        assert_eq!(
            rings[4].flag_names(),
            ["CRC_ERROR", "COMPLETED", "BUFFER_OVERRUN"]
        );
        assert_eq!(
            *rings[5].event(),
            RingEvent::Stop {
                head: 5,
                tail: 3,
                hw_index: 4
            }
        );

        let Record::Other(other) = &records[6] else {
            panic!("expected other trace event");
        };
        assert_eq!(other.function(), "tbnet_tx_skb");
        assert_eq!(other.message(), "skb=0000: a len=10");
    }

    #[test]
    fn ring_events_are_not_control_packets() {
        assert!(RING_TRACE.lines().all(|l| Entry::parse(l).is_none()));
    }

    #[test]
    fn buffer_from_reader() {
        let mut buffer = Buffer::from_reader(TRACE.as_bytes());
        assert_eq!(buffer.records().count(), lines().count());
        assert_eq!(buffer.written(), Some((48757, 66044)));

        let buffer = Buffer::from_reader(TRACE.as_bytes());
        assert_eq!(buffer.count(), lines().count());
    }

    #[test]
    fn iterate_text_output() {
        const TEXT: &str = "
[    1.000000] thunderbolt 0000:00:0d.2: control channel starting...
[   59.260176] tb_tx Read Request Domain 1 Route 0 Adapter 3 / USB3 Down
               0x00/---- 0x00000000 0b00000000 00000000 00000000 00000000 .... Route String High
               0x01/---- 0x00000000 0b00000000 00000000 00000000 00000000 .... Route String Low
               0x02/---- 0x021820ae 0b00000010 00011000 00100000 10101110 ....
";
        assert_eq!(Buffer::from_reader(TEXT.as_bytes()).records().count(), 2);

        let entries: Vec<_> = Buffer::from_reader(TEXT.as_bytes()).collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].adapter_num(), Some(3));
        assert_eq!(entries[0].offset(), Some(0xae));
    }

    #[test]
    fn parse_all_valid() {
        for line in lines() {
            let entry = Entry::parse(line);
            assert!(entry.is_some());
        }
    }

    #[test]
    fn parse_write_request() {
        let entry = Entry::parse(lines().next().unwrap());
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/0:1");
        assert_eq!(entry.pid(), 10);
        assert_eq!(entry.cpu(), 0);
        assert_eq!(*entry.timestamp(), TimeVal::new(59, 259648));
        assert_eq!(entry.function(), "tb_tx");
        assert_eq!(entry.pdf(), Pdf::WriteRequest);
        assert_eq!(entry.size(), 7);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 1);
        assert_eq!(entry.offset(), Some(1));
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), Some(4));
        assert_eq!(entry.adapter_num(), Some(0));
        assert_eq!(entry.cs(), Some(ConfigSpace::Router));
        assert_eq!(entry.sn(), Some(0));
        let data = entry.data();
        assert_eq!(data.len(), 7);
        assert_eq!(data[0], 0x00000000);
        assert_eq!(data[1], 0x00000000);
        assert_eq!(data[2], 0x04008001);
        assert_eq!(data[3], 0x1003471b);
        assert_eq!(data[4], 0x00000000);
        assert_eq!(data[5], 0x80000000);
        assert_eq!(data[6], 0x2000100a);
        let packet = entry.packet();
        assert!(packet.is_some());
        let packet = packet.unwrap();
        assert_eq!(packet.route(), 0);
        assert!(!packet.cm());
        assert!(packet.field_by_name("Route String High").is_some());
        assert_eq!(
            packet.field_by_name("Route String High").unwrap().value(),
            0
        );
        assert!(packet.field_by_name("Route String Low").is_some());
        assert_eq!(packet.field_by_name("Route String Low").unwrap().value(), 0);
        let bitfields = packet.field_by_offset(2);
        assert!(bitfields.is_some());
        let bitfields = bitfields.unwrap();
        assert!(bitfields.has_field("Address"));
        assert_eq!(bitfields.field("Address"), 1);
        assert!(bitfields.has_field("Write Size"));
        assert_eq!(bitfields.field("Write Size"), 4);
        assert!(bitfields.has_field("Adapter Num"));
        assert_eq!(bitfields.field("Adapter Num"), 0);
        assert!(bitfields.has_field("Configuration Space"));
        let bitfield = bitfields.field_by_name("Configuration Space").unwrap();
        assert_eq!(bitfields.field_value(bitfield), 2);
        assert_eq!(bitfield.value_name(2), Some("Router Configuration Space"));
    }

    #[test]
    fn parse_read_request() {
        let line = lines().nth(2).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/0:1");
        assert_eq!(entry.pid(), 10);
        assert_eq!(entry.cpu(), 0);
        assert_eq!(*entry.timestamp(), TimeVal::new(59, 260176));
        assert_eq!(entry.function(), "tb_tx");
        assert_eq!(entry.pdf(), Pdf::ReadRequest);
        assert_eq!(entry.size(), 3);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 1);
        assert_eq!(entry.route(), 0);
        assert_eq!(entry.offset(), Some(0xae));
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), Some(1));
        assert_eq!(entry.adapter_num(), Some(3));
        assert_eq!(entry.cs(), Some(ConfigSpace::Adapter));
        assert_eq!(entry.sn(), Some(0));
        let data = entry.data();
        assert_eq!(data.len(), 3);
        assert_eq!(data[0], 0x00000000);
        assert_eq!(data[1], 0x00000000);
        assert_eq!(data[2], 0x021820ae);
    }

    #[test]
    fn parse_read_response() {
        let line = lines().nth(3).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/7:1");
        assert_eq!(entry.pid(), 164);
        assert_eq!(entry.cpu(), 7);
        assert_eq!(*entry.timestamp(), TimeVal::new(59, 266223));
        assert_eq!(entry.function(), "tb_rx");
        assert_eq!(entry.pdf(), Pdf::ReadResponse);
        assert_eq!(entry.size(), 4);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 0);
        assert_eq!(entry.route(), 0);
        assert_eq!(entry.offset(), Some(0x1b));
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), Some(1));
        assert_eq!(entry.adapter_num(), Some(7));
        assert_eq!(entry.cs(), Some(ConfigSpace::Router));
        assert_eq!(entry.sn(), Some(0));
        let data = entry.data();
        assert_eq!(data.len(), 4);
        assert_eq!(data[0], 0x80000000);
        assert_eq!(data[1], 0x00000000);
        assert_eq!(data[2], 0x0438201b);
        assert_eq!(data[3], 0x4320033e);
    }

    #[test]
    fn parse_hoptplug_ack() {
        let line = lines().nth(5).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/7:1");
        assert_eq!(entry.pid(), 164);
        assert_eq!(entry.cpu(), 7);
        assert_eq!(*entry.timestamp(), TimeVal::new(59, 265405));
        assert_eq!(entry.function(), "tb_tx");
        assert_eq!(entry.pdf(), Pdf::Notification);
        assert_eq!(entry.size(), 3);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 0);
        assert_eq!(entry.route(), 0);
        assert_eq!(entry.offset(), None);
        assert_eq!(entry.event(), Some(Event::HpAck));
        assert_eq!(entry.dwords(), None);
        assert_eq!(entry.adapter_num(), Some(5));
        assert_eq!(entry.cs(), None);
        assert_eq!(entry.sn(), None);
        let data = entry.data();
        assert_eq!(data.len(), 3);
        assert_eq!(data[0], 0x00000000);
        assert_eq!(data[1], 0x00000000);
        assert_eq!(data[2], 0x80000507);
    }

    #[test]
    fn parse_task_with_hyphens_write_request() {
        let line = lines().nth(11).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "pool-/usr/libex");
        assert_eq!(entry.pid(), 3015);
        assert_eq!(entry.cpu(), 11);
        assert_eq!(*entry.timestamp(), TimeVal::new(762, 147904));
        assert_eq!(entry.function(), "tb_tx");
        assert_eq!(entry.pdf(), Pdf::WriteRequest);
        assert_eq!(entry.size(), 4);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 0);
        assert_eq!(entry.route(), 0);
        assert_eq!(entry.offset(), Some(0x39));
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), Some(1));
        assert_eq!(entry.adapter_num(), Some(9));
        assert_eq!(entry.cs(), Some(ConfigSpace::Adapter));
        assert_eq!(entry.sn(), Some(0));
        let data = entry.data();
        assert_eq!(data.len(), 4);
        assert_eq!(data[0], 0x00000000);
        assert_eq!(data[1], 0x00000000);
        assert_eq!(data[2], 0x02482039);
        assert_eq!(data[3], 0x80000000);
    }

    #[test]
    fn parse_xdomain_response() {
        let line = lines().nth(8).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/12:1");
        assert_eq!(entry.pid(), 134);
        assert_eq!(entry.cpu(), 12);
        assert_eq!(*entry.timestamp(), TimeVal::new(5425, 790705));
        assert_eq!(entry.function(), "tb_tx");
        assert_eq!(entry.pdf(), Pdf::XdomainResponse);
        assert_eq!(entry.size(), 14);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 1);
        assert_eq!(entry.route(), 1);
        assert_eq!(entry.offset(), None);
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), None);
        assert_eq!(entry.adapter_num(), None);
        assert_eq!(entry.cs(), None);
        assert_eq!(entry.sn(), None);
        let data = entry.data();
        assert_eq!(data.len(), 14);
        assert_eq!(data[0], 0x00000000);
        assert_eq!(data[1], 0x00000001);
        assert_eq!(data[2], 0x0000000b);
        assert_eq!(data[3], 0x0ed738b6);
        assert_eq!(data[4], 0xbb40ff42);
        assert_eq!(data[5], 0xe290c297);
        assert_eq!(data[6], 0x07ffb2c0);
        assert_eq!(data[7], 0x00000002);
        assert_eq!(data[8], 0x80877f49);
        assert_eq!(data[9], 0x256a86f1);
        assert_eq!(data[10], 0xffffffff);
        assert_eq!(data[11], 0xffffffff);
        assert_eq!(data[12], 0x00000000);
        assert_eq!(data[13], 0x00000001);
        let packet = entry.packet();
        assert!(packet.is_some());
        let packet = packet.unwrap();
        assert!(packet.is_xdomain());
        assert!(packet.uuid().is_some());
        assert_eq!(
            packet.uuid().unwrap().to_string(),
            "b638d70e-42ff-40bb-97c2-90e2c0b2ff07"
        );
        assert!(packet.field_by_bitfield_name("SN").is_some());
        assert_eq!(packet.field_by_bitfield_name("SN").unwrap().field("SN"), 0);
        assert_eq!(packet.data_size(), None);
        assert!(packet.packet_type().is_some());
        assert_eq!(packet.packet_type().unwrap(), (2, "UUID Response"));
        let fields = packet.fields();
        assert_eq!(fields.len(), 14);
        assert_eq!(fields[0].name().unwrap(), "Route String High");
        assert_eq!(fields[0].value(), 0);
        assert_eq!(fields[1].name().unwrap(), "Route String Low");
        assert_eq!(fields[1].value(), 1);
        assert_eq!(fields[3].name().unwrap(), "UUID");
        assert_eq!(fields[3].value(), 0x0ed738b6);
        assert_eq!(fields[4].name().unwrap(), "UUID");
        assert_eq!(fields[4].value(), 0xbb40ff42);
        assert_eq!(fields[5].name().unwrap(), "UUID");
        assert_eq!(fields[5].value(), 0xe290c297);
        assert_eq!(fields[6].name().unwrap(), "UUID");
        assert_eq!(fields[6].value(), 0x07ffb2c0);
        assert_eq!(fields[8].name().unwrap(), "Source UUID");
        assert_eq!(fields[8].value(), 0x80877f49);
        assert_eq!(fields[9].name().unwrap(), "Source UUID");
        assert_eq!(fields[9].value(), 0x256a86f1);
        assert_eq!(fields[10].name().unwrap(), "Source UUID");
        assert_eq!(fields[10].value(), 0xffffffff);
        assert_eq!(fields[11].name().unwrap(), "Source UUID");
        assert_eq!(fields[11].value(), 0xffffffff);
        let uuid: Vec<_> = fields[8..=11].iter().map(|f| f.value).collect();
        let uuid = util::u32_to_uuid(&uuid);
        assert!(uuid.is_some());
        assert_eq!(
            uuid.unwrap().to_string(),
            "497f8780-f186-6a25-ffff-ffffffffffff"
        );
    }

    #[test]
    fn parse_xdomain_request() {
        let line = lines().nth(9).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/u28:0");
        assert_eq!(entry.pid(), 11);
        assert_eq!(entry.cpu(), 2);
        assert_eq!(*entry.timestamp(), TimeVal::new(5425, 995295));
        assert_eq!(entry.function(), "tb_tx");
        assert_eq!(entry.pdf(), Pdf::XdomainRequest);
        assert_eq!(entry.size(), 8);
        assert_eq!(entry.dropped(), false);
        assert_eq!(entry.domain_index(), 1);
        assert_eq!(entry.route(), 1);
        assert_eq!(entry.offset(), None);
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), None);
        assert_eq!(entry.adapter_num(), None);
        assert_eq!(entry.cs(), None);
        assert_eq!(entry.sn(), None);
        let data = entry.data();
        assert_eq!(data.len(), 8);
        assert_eq!(data[0], 0x00000000);
        assert_eq!(data[1], 0x00000001);
        assert_eq!(data[2], 0x10000005);
        assert_eq!(data[3], 0x0ed738b6);
        assert_eq!(data[4], 0xbb40ff42);
        assert_eq!(data[5], 0xe290c297);
        assert_eq!(data[6], 0x07ffb2c0);
        assert_eq!(data[7], 0x0000000c);
        let packet = entry.packet();
        assert!(packet.is_some());
        let packet = packet.unwrap();
        assert!(packet.is_xdomain());
        assert!(packet.uuid().is_some());
        assert_eq!(
            packet.uuid().unwrap().to_string(),
            "b638d70e-42ff-40bb-97c2-90e2c0b2ff07"
        );
        assert!(packet.field_by_bitfield_name("SN").is_some());
        assert_eq!(packet.field_by_bitfield_name("SN").unwrap().field("SN"), 2);
        assert_eq!(packet.data_size(), None);
        assert!(packet.packet_type().is_some());
        assert_eq!(packet.packet_type().unwrap(), (12, "UUID Request"));
        let fields = packet.fields();
        assert_eq!(fields.len(), 8);
        assert_eq!(fields[3].name().unwrap(), "UUID");
        assert_eq!(fields[3].value(), 0x0ed738b6);
        assert_eq!(fields[4].name().unwrap(), "UUID");
        assert_eq!(fields[4].value(), 0xbb40ff42);
        assert_eq!(fields[5].name().unwrap(), "UUID");
        assert_eq!(fields[5].value(), 0xe290c297);
        assert_eq!(fields[6].name().unwrap(), "UUID");
        assert_eq!(fields[6].value(), 0x07ffb2c0);
    }

    #[test]
    fn parse_usb4net_login() {
        let line = lines().nth(10).unwrap();
        let entry = Entry::parse(line);
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.task(), "kworker/12:1");
        assert_eq!(entry.pid(), 134);
        assert_eq!(entry.cpu(), 12);
        assert_eq!(*entry.timestamp(), TimeVal::new(5433, 028883));
        assert_eq!(entry.function(), "tb_rx");
        assert_eq!(entry.pdf(), Pdf::XdomainResponse);
        assert_eq!(entry.size(), 23);
        assert_eq!(entry.dropped(), true);
        assert_eq!(entry.domain_index(), 1);
        assert_eq!(entry.route(), 1);
        assert_eq!(entry.offset(), None);
        assert_eq!(entry.event(), None);
        assert_eq!(entry.dwords(), None);
        assert_eq!(entry.adapter_num(), None);
        assert_eq!(entry.cs(), None);
        assert_eq!(entry.sn(), None);
        let data = entry.data();
        assert_eq!(data.len(), 23);
        assert_eq!(data[0], 0x80000000);
        assert_eq!(data[1], 0x00000001);
        assert_eq!(data[2], 0x08000014);
        assert_eq!(data[3], 0x9e588f79);
        assert_eq!(data[4], 0x478a1636);
        assert_eq!(data[5], 0x6456c697);
        assert_eq!(data[6], 0xddc820a9);
        assert_eq!(data[7], 0x000003d7);
        assert_eq!(data[8], 0x186f7000);
        assert_eq!(data[9], 0x4a0d7aa3);
        assert_eq!(data[10], 0x1d925063);
        assert_eq!(data[11], 0x80877f49);
        assert_eq!(data[12], 0x256a86f1);
        assert_eq!(data[13], 0xffffffff);
        assert_eq!(data[14], 0xffffffff);
        assert_eq!(data[15], 0x00000000);
        assert_eq!(data[16], 0x00000002);
        assert_eq!(data[17], 0x00000001);
        assert_eq!(data[18], 0x00000008);
        assert_eq!(data[19], 0x00000000);
        assert_eq!(data[20], 0x00000000);
        assert_eq!(data[21], 0x00000000);
        assert_eq!(data[22], 0x00000000);
        let packet = entry.packet();
        assert!(packet.is_some());
        let packet = packet.unwrap();
        assert!(packet.is_xdomain());
        assert!(packet.uuid().is_some());
        assert_eq!(
            packet.uuid().unwrap().to_string(),
            "798f589e-3616-8a47-97c6-5664a920c8dd"
        );
        assert_eq!(packet.route(), 0x80000000_00000001);
        assert!(packet.cm());
        assert!(packet.field_by_bitfield_name("SN").is_some());
        assert_eq!(packet.field_by_bitfield_name("SN").unwrap().field("SN"), 1);
        assert_eq!(packet.data_size(), None);
        assert!(packet.packet_type().is_some());
        assert_eq!(packet.packet_type().unwrap(), (0, "Login"));
        let fields = packet.fields();
        assert_eq!(fields.len(), 23);
        assert_eq!(fields[3].name().unwrap(), "UUID");
        assert_eq!(fields[3].value(), 0x9e588f79);
        assert_eq!(fields[4].name().unwrap(), "UUID");
        assert_eq!(fields[4].value(), 0x478a1636);
        assert_eq!(fields[5].name().unwrap(), "UUID");
        assert_eq!(fields[5].value(), 0x6456c697);
        assert_eq!(fields[6].name().unwrap(), "UUID");
        assert_eq!(fields[6].value(), 0xddc820a9);
        let uuid = packet.uuid_by_name("Requestor UUID");
        assert!(uuid.is_some());
        assert_eq!(
            uuid.unwrap().to_string(),
            "d7030000-0070-6f18-a37a-0d4a6350921d"
        );
        let uuid = packet.uuid_by_name("Responder UUID");
        assert!(uuid.is_some());
        assert_eq!(
            uuid.unwrap().to_string(),
            "497f8780-f186-6a25-ffff-ffffffffffff"
        );
        assert!(fields[16].has_field("Request ID"));
        assert_eq!(fields[16].field("Request ID"), 2);
        assert!(fields[17].has_field("USB4NET Service Revision"));
        assert_eq!(fields[17].field("USB4NET Service Revision"), 1);
        assert!(fields[18].has_field("Service Hop ID"));
        assert_eq!(fields[18].field("Service Hop ID"), 8);
        assert!(fields[19].name().is_none());
        assert!(fields[20].name().is_none());
        assert!(fields[21].name().is_none());
        assert!(fields[22].name().is_none());
    }

    #[test]
    fn duplicates() {
        let record = |cpu: u32, pid: u32, function: &str, data: &str| {
            let data = format!("[0x80000000, 0x00000001, {data}]");
            Record::Control(
                Entry::parse(&format!(
                    "     kworker/{cpu}:1-{pid}      [{cpu:03}] .....    59.259648: {function}: type=TB_CFG_PKG_XDOMAIN_REQ, dropped=0, size=3, domain=1, route=1, data={data}"
                ))
                .unwrap(),
            )
        };
        let functions = |records: &[Record]| {
            skip_duplicates(records.iter())
                .map(|r| match r {
                    Record::Control(entry) => (entry.pid(), entry.function().to_string()),
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>()
        };
        let event = |pid| (pid, "tb_event".to_string());
        let rx = |pid| (pid, "tb_rx".to_string());

        // Other CPU can record something in between and that needs to be kept.
        let records = [
            record(0, 10, "tb_event", "0x1"),
            record(1, 20, "tb_rx", "0x2"),
            record(0, 10, "tb_rx", "0x1"),
        ];
        assert_eq!(functions(&records), [rx(20), rx(10)]);

        // The event handler consumed the first one.
        let records = [
            record(0, 10, "tb_event", "0x1"),
            record(0, 10, "tb_event", "0x3"),
            record(0, 10, "tb_rx", "0x3"),
        ];
        assert_eq!(functions(&records), [event(10), rx(10)]);
        assert_eq!(functions(&records[..1]), [event(10)]);
    }
}
