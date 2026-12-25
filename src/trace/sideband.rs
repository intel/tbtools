// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

//! Sideband register accesses in the trace.

use super::{Entry, Registers, registers::is_behind};
use crate::{
    ConfigSpace, Device, Pdf,
    debugfs::{BitFields, Name, Type},
    operation::{Field, Operation, Operations, Target},
    sideband::{Completion, DATA, METADATA, OPCODE, Opcode, SidebandRegister},
    usb4,
};
use nix::sys::time::{TimeVal, TimeValLike};
use std::{
    collections::HashMap,
    fmt::{self, Display},
};

const USB4_PORT_CAP_ID: u32 = 0x06;

// Fields of PORT_CS_1. The data registers start right after it.
const ADDRESS_MASK: u32 = 0xff;
const LENGTH_SHIFT: u32 = 8;
const LENGTH_MASK: u32 = 0xff << LENGTH_SHIFT;
const TARGET_SHIFT: u32 = 16;
const TARGET_MASK: u32 = 0x7 << TARGET_SHIFT;
const INDEX_SHIFT: u32 = 20;
const INDEX_MASK: u32 = 0xf << INDEX_SHIFT;
const WNR: u32 = 1 << 24;
const NR: u32 = 1 << 25;
const RC: u32 = 1 << 26;
const PND: u32 = 1 << 31;
const VALID_MASK: u32 = ADDRESS_MASK | LENGTH_MASK | TARGET_MASK | INDEX_MASK | WNR | PND;
/// These stay the same when the access completes. The length does not.
const SAME_MASK: u32 = ADDRESS_MASK | TARGET_MASK | INDEX_MASK | WNR;

const MAX_LENGTH: u32 = 64;

// This is how long the driver waits.
const ACCESS_TIMEOUT_US: i64 = 500_000;
/// It must be seen pending at least this long. The last poll is a bit before the timeout.
const PENDING_TIMEOUT_US: i64 = 400_000;

/// Domain, route and adapter number.
type Port = (u32, u64, u8);

/// Whose sideband registers are accessed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SidebandTarget {
    /// The USB4 port itself.
    Port,
    /// USB4 port at the other end of the link.
    LinkPartner,
    /// Retimer with this index.
    Retimer(u8),
}

impl SidebandTarget {
    fn parse(cs_1: u32) -> Option<Self> {
        let index = ((cs_1 & INDEX_MASK) >> INDEX_SHIFT) as u8;

        match (cs_1 & TARGET_MASK) >> TARGET_SHIFT {
            0 => Some(Self::Port),
            1 => Some(Self::LinkPartner),
            2 => Some(Self::Retimer(index)),
            _ => None,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Retimer(_) => "retimer",
            _ => "port",
        }
    }
}

impl Display for SidebandTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Port => write!(f, "Port"),
            Self::LinkPartner => write!(f, "Link Partner"),
            Self::Retimer(index) => write!(f, "Retimer {index}"),
        }
    }
}

/// How a sideband register access ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidebandStatus {
    /// Completed successfully.
    Success,
    /// There was no response from the target.
    NoResponse,
    /// The target responded with an error.
    Error,
    /// The hardware did not complete it in time.
    TimedOut,
    /// The trace does not tell. The buffer is per CPU so when it gets full the requests and the
    /// responses are not lost at the same time.
    Unknown,
}

/// Port operation that is run through the sideband registers.
#[derive(Clone, Debug)]
pub struct PortOperation {
    opcode: Opcode,
    metadata: Option<u32>,
    vendor: Option<u16>,
    started: TimeVal,
    polls: u32,
    completion: Option<Completion>,
}

impl PortOperation {
    /// Returns opcode of the operation.
    pub fn opcode(&self) -> Opcode {
        self.opcode
    }

    /// Returns metadata that was written before the operation was started.
    pub fn metadata(&self) -> Option<u32> {
        self.metadata
    }

    /// Returns vendor of the target if it was read earlier in the trace.
    pub fn vendor(&self) -> Option<u16> {
        self.vendor
    }

    /// Returns when the operation was started.
    pub fn started(&self) -> &TimeVal {
        &self.started
    }

    /// Returns how many times the opcode was read when waiting for the completion.
    pub fn polls(&self) -> u32 {
        self.polls
    }

    /// Returns how the operation completed, or `None` if it is still running.
    pub fn completion(&self) -> Option<Completion> {
        self.completion
    }
}

/// Single read or write of a sideband register.
#[derive(Clone, Debug)]
pub struct SidebandAccess {
    domain_index: u32,
    route: u64,
    adapter_num: u8,
    target: SidebandTarget,
    is_write: bool,
    is_poll: bool,
    timestamp: TimeVal,
    status: SidebandStatus,
    register: SidebandRegister,
    operation: Option<PortOperation>,
    packets: Vec<usize>,
}

impl SidebandAccess {
    /// Returns domain number.
    pub fn domain_index(&self) -> u32 {
        self.domain_index
    }

    /// Returns route string of the router.
    pub fn route(&self) -> u64 {
        self.route
    }

    /// Returns lane adapter of the USB4 port that was used for the access.
    pub fn adapter_num(&self) -> u8 {
        self.adapter_num
    }

    /// Returns whose register this is.
    pub fn target(&self) -> SidebandTarget {
        self.target
    }

    /// Returns `true` for writes.
    pub fn is_write(&self) -> bool {
        self.is_write
    }

    /// Returns `true` if this is a read in the middle of a port operation with nothing new.
    pub fn is_poll(&self) -> bool {
        self.is_poll
    }

    /// Returns when the access was started.
    pub fn timestamp(&self) -> &TimeVal {
        &self.timestamp
    }

    /// Returns how the access ended.
    pub fn status(&self) -> SidebandStatus {
        self.status
    }

    /// Returns the register. It is empty if the contents are not known.
    pub fn register(&self) -> &SidebandRegister {
        &self.register
    }

    /// Returns the port operation this access belongs to.
    ///
    /// These are the ones that start it, poll for the completion, and read the completion
    /// metadata and data.
    pub fn operation(&self) -> Option<&PortOperation> {
        self.operation.as_ref()
    }

    /// Returns the control packets of this access in the order they are in the trace.
    ///
    /// These are numbered from `0` in the order they were passed to [`SidebandDecoder::update()`].
    pub fn packets(&self) -> &[usize] {
        &self.packets
    }

    /// Describes the access in a form that can be shown to the user.
    pub fn describe(&self, operations: &Operations) -> SidebandDescription {
        let bytes = self.register.bytes();
        let mut description = SidebandDescription {
            target: (self.target != SidebandTarget::Port).then(|| self.target.to_string()),
            is_write: self.is_write,
            register: self.register.to_string(),
            value: (!bytes.is_empty()).then(|| format_value(&self.register)),
            operation: None,
            result: None,
            is_problem: matches!(
                self.status,
                SidebandStatus::Error | SidebandStatus::TimedOut
            ),
            fields: Vec::new(),
        };

        let result = match self.status {
            SidebandStatus::Success => None,
            SidebandStatus::NoResponse => Some("no response"),
            SidebandStatus::Error => Some("failed"),
            SidebandStatus::TimedOut => Some("timed out"),
            SidebandStatus::Unknown => Some("result is not in the trace"),
        };
        if result.is_some() {
            description.result = result.map(String::from);
            return description;
        }

        if let Some(port_operation) = &self.operation {
            self.describe_operation(port_operation, operations, &mut description);
        } else if !bytes.is_empty() {
            description.fields = self
                .register
                .fields()
                .into_iter()
                .flatten()
                .map(|field| {
                    let value = self.register.field_value(field);
                    SidebandField {
                        bits: Some((*field.range().start(), *field.range().end())),
                        name: match field.short_name() {
                            Some(short_name) => format!("{} ({short_name})", field.name()),
                            None => field.name().to_string(),
                        },
                        value: value.into(),
                        value_name: field.value_name(value).map(String::from),
                    }
                })
                .collect();
        }

        description
    }

    fn describe_operation(
        &self,
        port_operation: &PortOperation,
        operations: &Operations,
        description: &mut SidebandDescription,
    ) {
        let target = match self.target {
            SidebandTarget::Retimer(_) => Target::Retimer,
            _ => Target::Port(self.adapter_num),
        };
        let opcode = port_operation.opcode.to_string();
        // It may not be known for this target. In that case only the opcode is shown.
        let operation = operations
            .find(&opcode, target, port_operation.vendor.unwrap_or(0))
            .ok()
            .flatten();
        let bytes = self.register.bytes();
        let fields = |decode: &dyn Fn(&Operation) -> Vec<SidebandField>| {
            operation.map(decode).unwrap_or_default()
        };

        match self.register.offset() {
            METADATA => {
                description.fields =
                    fields(&|o| to_fields(o.decode_completion_metadata(target, bytes)));
                return;
            }
            DATA => {
                description.fields =
                    fields(&|o| to_fields(o.decode_completion_data(target, bytes)));
                return;
            }
            _ => (),
        }

        description.operation = Some(operation.map_or(opcode, |o| o.name().to_string()));
        description.result = Some(match port_operation.completion {
            None if self.is_write => {
                if let Some(metadata) = port_operation.metadata {
                    description.fields =
                        fields(&|o| to_fields(o.decode_metadata(target, metadata)));
                }
                String::from("started")
            }
            None => String::from("running"),
            Some(completion) => {
                description.is_problem = completion == Completion::Failed;
                let us = (self.timestamp - port_operation.started).num_microseconds();
                format!(
                    "{} ({}.{:03} ms, polled {}x)",
                    match completion {
                        Completion::Success => "completed",
                        Completion::Failed => "failed",
                        Completion::NotSupported => "is not supported",
                    },
                    us / 1000,
                    us % 1000,
                    port_operation.polls,
                )
            }
        });
    }
}

/// Human readable description of a sideband register access.
///
/// This can be formatted as a single line. It does not have the USB4 port and the fields.
#[derive(Clone, Debug)]
pub struct SidebandDescription {
    /// The retimer or link partner if this is not about the USB4 port itself.
    pub target: Option<String>,
    /// `true` for writes.
    pub is_write: bool,
    /// Name of the register, or offset if it is not known.
    pub register: String,
    /// Contents of the register. The zeroes in the end of the long ones are left out.
    pub value: Option<String>,
    /// Name of the port operation if this starts one, or waits for it to complete.
    pub operation: Option<String>,
    /// What happened to the operation, or why the access failed.
    pub result: Option<String>,
    /// `true` if this should not happen normally.
    ///
    /// Not getting response from a retimer is fine because that is how these are found.
    pub is_problem: bool,
    /// Fields of the register, or parameters and results of the port operation.
    pub fields: Vec<SidebandField>,
}

impl Display for SidebandDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(target) = &self.target {
            write!(f, "{target} ")?;
        }
        write!(f, "{} ", if self.is_write { "Write" } else { "Read" })?;
        write!(f, "{}", self.register)?;
        if let Some(value) = &self.value {
            write!(f, " {value}")?;
        }
        if let Some(operation) = &self.operation {
            write!(f, " → {operation}")?;
        }
        if let Some(result) = &self.result {
            write!(f, " {result}")?;
        }
        Ok(())
    }
}

/// Single field in [`SidebandDescription`].
#[derive(Clone, Debug)]
pub struct SidebandField {
    /// First and last bit in the register. Port operations do not have this.
    pub bits: Option<(u8, u8)>,
    /// Name of the field.
    pub name: String,
    /// Value of the field.
    pub value: u64,
    /// Name of the value if it has one.
    pub value_name: Option<String>,
}

impl SidebandField {
    /// Formats the value. Register fields are hexadecimal like everywhere else.
    pub fn format_value(&self) -> String {
        if self.bits.is_some() {
            format!("{:#x}", self.value)
        } else {
            self.value.to_string()
        }
    }
}

fn to_fields(fields: Vec<(&Field, u64)>) -> Vec<SidebandField> {
    fields
        .into_iter()
        .map(|(field, value)| SidebandField {
            bits: None,
            name: field.name().to_string(),
            value,
            value_name: field.value_name(value).map(String::from),
        })
        .collect()
}

fn format_value(register: &SidebandRegister) -> String {
    let dwords = register.dwords();
    let len = dwords.iter().rposition(|d| *d != 0).map_or(1, |i| i + 1);
    let width = register.bytes().len().min(4) * 2;

    let mut value = dwords[..len.min(dwords.len())]
        .iter()
        .map(|d| format!("0x{d:0width$x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if register.offset() == OPCODE && dwords.first().is_some_and(|d| *d != 0) {
        value.push_str(&format!(" ({})", Opcode(dwords[0])));
    }
    value
}

#[derive(Debug)]
struct Pending {
    cs_1: u32,
    target: SidebandTarget,
    timestamp: TimeVal,
    /// When the hardware was still working on it.
    last_pending: Option<TimeVal>,
    /// What was in the data registers.
    data: Option<Vec<u32>>,
    /// The hardware has completed it, but the data is not read yet.
    completed: bool,
    packets: Vec<usize>,
}

/// Data that was written before `PORT_CS_1`.
#[derive(Debug)]
struct Written {
    address: u16,
    data: Vec<u32>,
    packets: Vec<usize>,
}

#[derive(Debug, Default)]
struct PortState {
    /// Address of `PORT_CS_1`.
    cs_1: Option<u16>,
    /// Address of the next capability when the driver goes through them.
    next_cap: Option<u16>,
    written: Option<Written>,
    /// Access that is going on, and address of its `PORT_CS_1`.
    pending: Option<(u16, Pending)>,
    targets: HashMap<SidebandTarget, TargetState>,
}

#[derive(Debug, Default)]
struct TargetState {
    values: HashMap<u8, Vec<u8>>,
    operation: Option<PortOperation>,
}

/// Finds sideband register accesses from the control packets.
///
/// Each access takes several packets. The driver writes `PORT_CS_1`, polls it until the hardware
/// is done, and the contents go through the data registers that follow it.
///
/// Location of these registers depends on the router. It is taken from the running system, or from
/// the trace if the driver went through the capabilities there. If neither of these is available
/// it is learned from the first access that successfully transfers data, and the ones before that
/// are not found.
///
/// # Examples
/// ```no_run
/// # use std::{io, path::Path};
/// use tbtools::trace::{self, Registers, SidebandDecoder};
///
/// # fn main() -> io::Result<()> {
/// let mut registers = Registers::default();
/// let mut decoder = SidebandDecoder::default();
///
/// for entry in trace::buffer(Path::new("trace.out"))? {
///     registers.update(&entry);
///     for access in decoder.update(&entry, None, &registers) {
///         println!("{} {}: {:x?}", access.target(), access.register(), access.register().bytes());
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default)]
pub struct SidebandDecoder {
    ports: HashMap<Port, PortState>,
    last: Option<TimeVal>,
    count: usize,
}

impl SidebandDecoder {
    /// Goes through the next entry and returns the accesses that ended there.
    ///
    /// The same entry must be passed to [`Registers::update()`] first.
    pub fn update(
        &mut self,
        entry: &Entry,
        device: Option<&Device>,
        registers: &Registers,
    ) -> Vec<SidebandAccess> {
        let index = self.count;
        self.count += 1;
        self.last = Some(*entry.timestamp());

        if entry.dropped() {
            return Vec::new();
        }
        if entry.pdf() == Pdf::HotPlugEvent && entry.unplug() == Some(true) {
            self.ports
                .retain(|(domain, route, _), _| !is_behind(entry, *domain, *route));
            return Vec::new();
        }
        if entry.cs() != Some(ConfigSpace::Adapter) {
            return Vec::new();
        }

        let (Some(adapter_num), Some(packet)) = (entry.adapter_num(), entry.packet()) else {
            return Vec::new();
        };
        let port = (entry.domain_index(), entry.route(), adapter_num);
        let (Some(address), Some(data)) = (packet.data_address(), packet.data()) else {
            // These have nothing to decode but they are part of the same access.
            if let (Some(state), Some(address)) = (self.ports.get_mut(&port), entry.offset()) {
                state.other(index, address, entry.pdf());
            }
            return Vec::new();
        };
        if registers
            .adapter_type(entry, adapter_num)
            .is_some_and(|kind| kind != Type::Lane)
        {
            return Vec::new();
        }

        let state = self.ports.entry(port).or_default();

        if state.cs_1.is_none() {
            let start = packet.data_start().unwrap_or(0);
            state.cs_1 = (0..data.len() as u16)
                .find(|i| {
                    entry
                        .register(start + i)
                        .is_some_and(|r| r.name() == Some("PORT_CS_1"))
                })
                .map(|i| address + i)
                .or_else(|| {
                    let adapter = device?.adapter(adapter_num)?;
                    Some(adapter.register_by_name("PORT_CS_1")?.offset())
                });
        }

        match entry.pdf() {
            Pdf::WriteRequest => state.write(port, index, entry, address, data),
            Pdf::ReadResponse => {
                state.find_cap(address, data, registers.first_cap(entry, adapter_num));
                state.read(port, index, entry, address, data)
            }
            _ => None,
        }
        .into_iter()
        .collect()
    }

    /// Returns the accesses that should have been completed before the trace ended.
    pub fn finish(self) -> Vec<SidebandAccess> {
        let Some(last) = self.last else {
            return Vec::new();
        };
        let mut accesses: Vec<_> = self
            .ports
            .into_iter()
            .filter_map(|(port, mut state)| {
                let (_, pending) = state.pending.as_ref()?;
                if (last - pending.timestamp).num_microseconds() < ACCESS_TIMEOUT_US {
                    return None;
                }
                state.incomplete(port)
            })
            .collect();
        accesses.sort_by_key(|access| *access.timestamp());
        accesses
    }
}

impl PortState {
    /// Follows the list of capabilities in the same way the driver does.
    fn find_cap(&mut self, address: u16, data: &[u32], first_cap: Option<u16>) {
        let get = |offset: u16| data.get(usize::from(offset.checked_sub(address)?)).copied();

        // The driver starts from here when it finds the router.
        if get(0).is_some() && get(usb4::ADP_CS_2 as u16).is_some() {
            self.next_cap = first_cap.filter(|cap| *cap != 0);
        }

        while let Some(cap) = self.next_cap
            && let Some(header) = get(cap)
        {
            if header >> 8 & 0xff == USB4_PORT_CAP_ID {
                self.cs_1 = Some(cap + 1);
                self.next_cap = None;
            } else {
                // Always forward so that this ends.
                self.next_cap = Some((header & 0xff) as u16).filter(|next| *next > cap);
            }
        }
    }

    fn write(
        &mut self,
        port: Port,
        index: usize,
        entry: &Entry,
        address: u16,
        data: &[u32],
    ) -> Option<SidebandAccess> {
        let written = Written {
            address,
            data: data.to_vec(),
            packets: vec![index],
        };
        let cs_1 = match data {
            [value] if self.cs_1.is_none_or(|cs_1| cs_1 == address) => *value,
            _ => {
                self.written = Some(written);
                return None;
            }
        };
        let length = (cs_1 & LENGTH_MASK) >> LENGTH_SHIFT;
        let target = SidebandTarget::parse(cs_1)
            .filter(|_| cs_1 & PND != 0 && cs_1 & !VALID_MASK == 0)
            .filter(|_| (1..=MAX_LENGTH).contains(&length));
        let Some(target) = target else {
            self.written = Some(written);
            return None;
        };

        let incomplete = self.incomplete(port);
        let (data, mut packets) = self
            .written
            .take()
            .filter(|written| cs_1 & WNR != 0 && written.address == address + 1)
            .map(|written| (written.data, written.packets))
            .unzip();
        packets.get_or_insert_default().push(index);
        let pending = Pending {
            cs_1,
            target,
            timestamp: *entry.timestamp(),
            last_pending: None,
            data,
            completed: false,
            packets: packets.unwrap_or_default(),
        };
        self.pending = Some((address, pending));
        incomplete
    }

    fn read(
        &mut self,
        port: Port,
        index: usize,
        entry: &Entry,
        address: u16,
        data: &[u32],
    ) -> Option<SidebandAccess> {
        let (cs_1_address, pending) = self.pending.as_mut()?;
        let get = |offset: u16| data.get(usize::from(offset.checked_sub(address)?));

        if let Some(cs_1) = get(*cs_1_address) {
            if (cs_1 ^ pending.cs_1) & SAME_MASK != 0 {
                // Something is missing from the trace.
                self.pending = None;
                return None;
            }
            pending.packets.push(index);
            if cs_1 & PND != 0 {
                pending.last_pending = Some(*entry.timestamp());
                return None;
            }

            let status = match cs_1 {
                _ if cs_1 & NR != 0 => SidebandStatus::NoResponse,
                _ if cs_1 & RC != 0 => SidebandStatus::Error,
                _ => SidebandStatus::Success,
            };
            if status != SidebandStatus::Success || pending.cs_1 & WNR != 0 {
                return self.end(port, status);
            }
            pending.completed = true;
        }

        let start = usize::from((*cs_1_address + 1).checked_sub(address)?);
        if !pending.completed || start >= data.len() {
            return None;
        }
        if pending.packets.last() != Some(&index) {
            pending.packets.push(index);
        }
        pending.data = Some(data[start..].to_vec());
        self.end(port, SidebandStatus::Success)
    }

    /// Handles read requests and write responses.
    fn other(&mut self, index: usize, address: u16, pdf: Pdf) {
        if let Some((cs_1, pending)) = &mut self.pending {
            if address == *cs_1 || (pdf == Pdf::ReadRequest && address == *cs_1 + 1) {
                pending.packets.push(index);
            }
        } else if let Some(written) = &mut self.written
            && pdf == Pdf::WriteResponse
            && address == written.address
        {
            written.packets.push(index);
        }
    }

    fn incomplete(&mut self, port: Port) -> Option<SidebandAccess> {
        let (_, pending) = self.pending.as_ref()?;
        // The driver does not always need the contents.
        let is_timeout = pending.last_pending.is_some_and(|last| {
            (last - pending.timestamp).num_microseconds() >= PENDING_TIMEOUT_US
        });
        let status = if pending.completed {
            SidebandStatus::Success
        } else if is_timeout {
            SidebandStatus::TimedOut
        } else {
            SidebandStatus::Unknown
        };
        self.end(port, status)
    }

    /// Ends the access that is going on.
    fn end(&mut self, port: Port, status: SidebandStatus) -> Option<SidebandAccess> {
        let (address, pending) = self.pending.take()?;
        let is_write = pending.cs_1 & WNR != 0;

        if self.cs_1.is_none() {
            // Could be some other register that just looks like it, so check the data as well.
            if status != SidebandStatus::Success || pending.data.is_none() {
                return None;
            }
            self.cs_1 = Some(address);
        }

        let offset = (pending.cs_1 & ADDRESS_MASK) as u8;
        let length = ((pending.cs_1 & LENGTH_MASK) >> LENGTH_SHIFT) as usize;
        let mut bytes: Vec<_> = pending
            .data
            .unwrap_or_default()
            .iter()
            .flat_map(|dword| dword.to_le_bytes())
            .collect();
        bytes.truncate(length);

        let target = self.targets.entry(pending.target).or_default();
        let (is_poll, operation) = match status {
            SidebandStatus::Success if is_write => {
                (false, target.written(offset, &bytes, &pending.timestamp))
            }
            SidebandStatus::Success => target.read(offset, &bytes),
            _ => (false, None),
        };

        Some(SidebandAccess {
            domain_index: port.0,
            route: port.1,
            adapter_num: port.2,
            target: pending.target,
            is_write,
            is_poll,
            timestamp: pending.timestamp,
            status,
            register: SidebandRegister::new(offset, bytes, pending.target.name()),
            operation,
            packets: pending.packets,
        })
    }
}

impl TargetState {
    fn dword(&self, offset: u8) -> Option<u32> {
        first_dword(self.values.get(&offset)?)
    }

    fn written(&mut self, offset: u8, bytes: &[u8], timestamp: &TimeVal) -> Option<PortOperation> {
        self.values.insert(offset, bytes.to_vec());

        match offset {
            OPCODE => {
                self.operation = first_dword(bytes).map(|opcode| PortOperation {
                    opcode: Opcode(opcode),
                    metadata: self.dword(METADATA),
                    vendor: self.dword(0).map(|vendor| vendor as u16),
                    started: *timestamp,
                    polls: 0,
                    completion: None,
                });
                self.operation.clone()
            }
            METADATA | DATA => {
                // These are for the next one.
                self.operation.take_if(|o| o.completion.is_some());
                None
            }
            _ => None,
        }
    }

    /// Returns also `true` if there is nothing new.
    fn read(&mut self, offset: u8, bytes: &[u8]) -> (bool, Option<PortOperation>) {
        let is_same = self
            .values
            .insert(offset, bytes.to_vec())
            .is_some_and(|previous| previous == bytes);
        let Some(operation) = &mut self.operation else {
            return (false, None);
        };
        let is_running = operation.completion.is_none();

        match offset {
            OPCODE if is_running => {
                let Some(opcode) = first_dword(bytes).map(Opcode) else {
                    return (false, None);
                };
                operation.polls += 1;
                if opcode == operation.opcode {
                    return (true, Some(operation.clone()));
                }
                operation.completion = opcode.completion();
                if operation.completion.is_none() {
                    // Somebody else started another one.
                    self.operation = None;
                }
                (false, self.operation.clone())
            }
            METADATA | DATA if !is_running => (false, Some(operation.clone())),
            _ => (is_running && is_same, None),
        }
    }
}

fn first_dword(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.first_chunk()?))
}

#[cfg(test)]
mod test {
    use super::*;

    const CS_1: u16 = 0x9d;

    /// Builds the trace. Everything is from lane adapter 1 of the host router.
    #[derive(Default)]
    struct Trace {
        lines: Vec<String>,
    }

    impl Trace {
        fn add(&mut self, function: &str, kind: &str, address: u16, len: usize, data: &[u32]) {
            let header = 0x0208_0000 | (len as u32) << 13 | u32::from(address);
            let data: String = data.iter().map(|d| format!(", {d:#010x}")).collect();
            let dropped = if function == "tb_rx" {
                " dropped=0,"
            } else {
                ""
            };
            let time = self.lines.len();

            self.lines.push(format!(
                "     kworker/0:1-10      [000] .....    {}.{:03}000: {function}: type=TB_CFG_PKG_{kind},{dropped} size=3, domain=0, route=0, offset={address:#x}, len={len}, port=1, config=0x1, seq=0, data=[0x00000000, 0x00000000, {header:#010x}{data}]",
                time / 1000,
                time % 1000,
            ));
        }

        fn write(&mut self, address: u16, data: &[u32]) -> &mut Self {
            self.add("tb_tx", "WRITE", address, data.len(), data);
            self.add("tb_rx", "WRITE", address, data.len(), &[]);
            self
        }

        fn read(&mut self, address: u16, data: &[u32]) -> &mut Self {
            self.add("tb_tx", "READ", address, data.len(), &[]);
            self.add("tb_rx", "READ", address, data.len(), data);
            self
        }

        fn sb_read(&mut self, cs_1: u32, data: &[u32]) -> &mut Self {
            self.write(CS_1, &[cs_1 | PND])
                .read(CS_1, &[cs_1 | PND])
                .read(CS_1, &[cs_1])
                .read(CS_1, &[cs_1])
                .read(CS_1 + 1, data)
        }

        fn sb_write(&mut self, cs_1: u32, data: &[u32]) -> &mut Self {
            self.write(CS_1 + 1, data)
                .write(CS_1, &[cs_1 | WNR | PND])
                .read(CS_1, &[cs_1 | WNR])
                .read(CS_1, &[cs_1 | WNR])
        }

        fn decode(&self) -> Vec<SidebandAccess> {
            let mut registers = Registers::default();
            let mut decoder = SidebandDecoder::default();
            let mut accesses = Vec::new();

            for line in &self.lines {
                let entry = Entry::parse(line).unwrap();
                registers.update(&entry);
                accesses.extend(decoder.update(&entry, None, &registers));
            }
            accesses.extend(decoder.finish());
            accesses
        }
    }

    fn opcode(name: &str) -> u32 {
        name.parse::<Opcode>().unwrap().0
    }

    #[test]
    fn registers() {
        let accesses = Trace::default()
            .sb_read(0x0400, &[0x8087])
            .sb_read(0x0012_0400, &[0x8087])
            .sb_read(0x030d, &[0xff11_2233])
            .decode();

        assert_eq!(accesses.len(), 3);
        assert_eq!(accesses[0].target(), SidebandTarget::Port);
        assert_eq!(accesses[0].adapter_num(), 1);
        assert_eq!(accesses[0].register().name(), Some("Vendor ID"));
        assert_eq!(accesses[0].register().dwords(), [0x8087]);
        assert!(!accesses[0].is_write());
        assert!(accesses[0].operation().is_none());
        assert_eq!(accesses[1].target(), SidebandTarget::Retimer(1));
        // Only the bytes that were asked for.
        assert_eq!(accesses[2].register().bytes(), [0x33, 0x22, 0x11]);
    }

    /// From real hardware. The length is what the register has, not what was asked.
    #[test]
    fn different_length() {
        let accesses = Trace::default()
            .write(CS_1, &[0x8000_0405])
            .read(CS_1, &[0x1005])
            .read(CS_1, &[0x1005])
            .read(CS_1 + 1, &[0])
            .decode();

        assert_eq!(accesses.len(), 1);
        assert_eq!(accesses[0].status(), SidebandStatus::Success);
        assert_eq!(accesses[0].register().bytes(), [0; 4]);
    }

    #[test]
    fn operation() {
        let last = opcode("LAST");
        let accesses = Trace::default()
            .sb_read(0x0012_0400, &[0x8087])
            .sb_write(0x0012_0409, &[0x10])
            .sb_write(0x0012_0408, &[last])
            .sb_read(0x0012_0400, &[0x8087])
            .sb_read(0x0012_0408, &[last])
            // Not about this operation.
            .sb_read(0x0408, &[0])
            .sb_read(0x0012_0408, &[0])
            .sb_read(0x0012_0409, &[1])
            .decode();

        let polls: Vec<_> = accesses.iter().map(SidebandAccess::is_poll).collect();
        assert_eq!(
            polls,
            [false, false, false, true, true, false, false, false]
        );

        let operation = accesses[2].operation().unwrap();
        assert_eq!(operation.opcode(), Opcode(last));
        assert_eq!(operation.metadata(), Some(0x10));
        assert_eq!(operation.vendor(), Some(0x8087));
        assert_eq!(operation.completion(), None);
        assert_eq!(operation.started(), accesses[2].timestamp());

        assert!(accesses[5].operation().is_none());

        let operation = accesses[6].operation().unwrap();
        assert_eq!(operation.completion(), Some(Completion::Success));
        assert_eq!(operation.polls(), 2);
        assert_eq!(accesses[7].operation().unwrap().opcode(), Opcode(last));
    }

    #[test]
    fn packets() {
        let accesses = Trace::default()
            .sb_write(0x0409, &[1])
            // Has nothing to do with these.
            .read(0x37, &[0])
            .sb_read(0x0409, &[1])
            .decode();

        // The last status read comes after it is already complete.
        assert_eq!(accesses[0].packets(), [0, 1, 2, 3, 4, 5]);
        assert_eq!(accesses[1].packets(), (10..20).collect::<Vec<_>>());
    }

    #[test]
    fn describe() {
        let operations = Operations::new().unwrap();
        let descriptions: Vec<_> = Trace::default()
            .sb_read(0x030c, &[0x0003_f303])
            .sb_write(0x0409, &[0x0201])
            .sb_write(0x0408, &[opcode("SBER")])
            .sb_read(0x0408, &[opcode("ERR ")])
            .sb_write(0x0408, &[opcode("EBER")])
            .sb_read(0x0408, &[0])
            .sb_read(0x4012, &[0x20, 0x0003_0000])
            .write(CS_1, &[0x8012_0400])
            .read(CS_1, &[0x0212_0400])
            .decode()
            .iter()
            .map(|access| access.describe(&operations))
            .collect();

        let text: Vec<_> = descriptions.iter().map(|d| d.to_string()).collect();
        assert_eq!(
            text,
            [
                "Read Link Configuration 0x03f303",
                "Write Metadata 0x00000201",
                "Write Opcode 0x52454253 (SBER) → START_BER_TEST started",
                "Read Opcode 0x20525245 (ERR ) → START_BER_TEST failed (6.000 ms, polled 1x)",
                "Write Opcode 0x52454245 (EBER) → END_BER_TEST started",
                "Read Opcode 0x00000000 → END_BER_TEST completed (6.000 ms, polled 1x)",
                "Read Data 0x00000020 0x00030000",
                "Retimer 1 Read Vendor ID no response",
            ]
        );
        let problems: Vec<_> = descriptions.iter().map(|d| d.is_problem).collect();
        assert_eq!(
            problems,
            [false, false, false, true, false, false, false, false]
        );

        assert_eq!(descriptions[0].fields[0].bits, Some((0, 0)));
        let pattern = &descriptions[2].fields[2];
        assert_eq!(pattern.name, "Pattern");
        assert_eq!(pattern.value_name.as_deref(), Some("PRBS15"));
        assert_eq!(descriptions[6].fields[0].format_value(), "32");
        assert_eq!(descriptions[6].fields[1].value, 3);
    }

    #[test]
    fn failed_operations() {
        for (value, completion) in [
            ("ERR ", Some(Completion::Failed)),
            ("!CMD", Some(Completion::NotSupported)),
            ("SBER", None),
        ] {
            let accesses = Trace::default()
                .sb_write(0x0408, &[opcode("LAST")])
                .sb_read(0x0408, &[opcode(value)])
                .decode();
            let operation = accesses[1].operation();
            assert_eq!(operation.and_then(PortOperation::completion), completion);
        }
    }

    #[test]
    fn failed_accesses() {
        let mut trace = Trace::default();
        trace
            .sb_read(0x0400, &[0x8087])
            .write(CS_1, &[0x8052_0400])
            .read(CS_1, &[0x0252_0400])
            .write(CS_1, &[0x8000_0401])
            .read(CS_1, &[0x0400_0401])
            // The rest of this is missing.
            .write(CS_1, &[0x8000_0402])
            .read(CS_1, &[0x8000_0402])
            // The hardware is stuck. Each read takes 2 ms.
            .write(CS_1, &[0x8000_0405]);
        for _ in 0..240 {
            trace.read(CS_1, &[0x8000_0405]);
        }
        let accesses = trace.sb_read(0x0400, &[0x8087]).decode();

        let status: Vec<_> = accesses
            .iter()
            .map(|a| (a.register().offset(), a.status()))
            .collect();
        assert_eq!(
            status,
            [
                (0, SidebandStatus::Success),
                (0, SidebandStatus::NoResponse),
                (1, SidebandStatus::Error),
                (2, SidebandStatus::Unknown),
                (5, SidebandStatus::TimedOut),
                (0, SidebandStatus::Success),
            ]
        );
        assert_eq!(accesses[1].target(), SidebandTarget::Retimer(5));
        assert!(accesses[1].register().bytes().is_empty());
    }

    #[test]
    fn end_of_trace() {
        let pending = |polls| {
            let mut trace = Trace::default();
            trace.sb_read(0x0400, &[0x8087]).write(CS_1, &[0x8000_0401]);
            for _ in 0..polls {
                trace.read(CS_1, &[0x8000_0401]);
            }
            trace.decode().len()
        };
        assert_eq!(pending(10), 1);
        assert_eq!(pending(300), 2);
    }

    #[test]
    fn capabilities() {
        // Nothing completes so the location must come from the capabilities.
        let failing = |trace: &mut Trace| {
            trace
                .write(CS_1, &[0x8000_0400])
                .read(CS_1, &[0x0200_0400])
                .decode()
                .len()
        };
        let adapter = [0, 0x36, 1, 0, 0, 0, 0, 0];

        assert_eq!(failing(&mut Trace::default()), 0);
        assert_eq!(
            failing(
                Trace::default()
                    .read(0, &adapter)
                    .read(0x36, &[0x019c])
                    .read(0x9c, &[0x0600])
            ),
            1
        );
        assert_eq!(
            failing(
                Trace::default()
                    .read(0, &adapter)
                    .read(0x36, &[0x019c])
                    .read(0x9c, &[0x0300])
            ),
            0
        );
    }

    #[test]
    fn other_registers() {
        // Has the same bits but the next register is not accessed.
        let accesses = Trace::default()
            .write(CS_1, &[0x8000_0408])
            .read(CS_1, &[0x0000_0408])
            .write(CS_1 + 8, &[0x8000_0408])
            .read(CS_1 + 8, &[0x0000_0408])
            .decode();
        assert!(accesses.is_empty());

        // Something else was read back.
        let accesses = Trace::default()
            .write(CS_1, &[0x8000_0408])
            .read(CS_1, &[0x0000_0409])
            .read(CS_1 + 1, &[0])
            .decode();
        assert!(accesses.is_empty());
    }
}
