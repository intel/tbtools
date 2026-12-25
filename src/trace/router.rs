// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

//! Router operations in the trace.

use super::{Entry, Registers, is_usb4, registers::is_behind};
use crate::{
    ConfigSpace, Device, Pdf,
    debugfs::{BitField, DATA_DIR},
    sideband::extract_bits,
};
use nix::sys::time::{TimeVal, TimeValLike};
use serde_json::Value;
use std::{
    collections::HashMap,
    fmt::{self, Display},
    sync::LazyLock,
};

// Router config space registers.
const DATA: u16 = 9;
const METADATA: u16 = 25;
const OPCODE: u16 = 26;

const DATA_DWORDS: usize = (METADATA - DATA) as usize;

// Fields of ROUTER_CS_26.
const OPCODE_MASK: u32 = 0xffff;
const STATUS_SHIFT: u32 = 24;
const STATUS_MASK: u32 = 0x3f << STATUS_SHIFT;
const ONS: u32 = 1 << 30;
const OV: u32 = 1 << 31;

/// The driver waits for 500 ms. The last poll is a bit before that.
const PENDING_TIMEOUT_US: i64 = 400_000;

const CAPS_PER_DWORD: usize = 16;

static OPERATIONS: LazyLock<Vec<Operation>> = LazyLock::new(|| {
    let contents = DATA_DIR
        .get_file("router_operations.json")
        .and_then(|f| f.contents_utf8())
        .unwrap();
    serde_json::from_str::<Value>(contents)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|value| Operation::parse(value).expect("invalid router operation"))
        .collect()
});

struct Field {
    bits: BitField,
    is_hex: bool,
}

impl Field {
    fn parse(value: &Value) -> Option<Self> {
        Some(Self {
            bits: BitField::parse_one(value)?,
            is_hex: value.get("hex").and_then(Value::as_bool) == Some(true),
        })
    }

    fn decode(&self, dwords: &[u32]) -> RouterOperationField {
        let bytes: Vec<_> = dwords.iter().flat_map(|d| d.to_le_bytes()).collect();
        let value = extract_bits(&bytes, self.bits.range());

        RouterOperationField {
            name: self.bits.name().to_string(),
            value: if self.is_hex {
                format!("{value:#x}")
            } else {
                value.to_string()
            },
            value_name: u32::try_from(value)
                .ok()
                .and_then(|value| self.bits.value_name(value))
                .map(String::from),
        }
    }
}

struct Status {
    name: String,
    /// Not an error even if it is not zero.
    is_expected: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DataType {
    Dwords,
    Capabilities,
    Buffers,
}

/// Description of an operation in the USB4 spec.
struct Operation {
    name: String,
    opcode: u16,
    metadata: Vec<Field>,
    completion_metadata: Option<Vec<Field>>,
    completion_data: Option<Vec<Field>>,
    data_type: Option<DataType>,
    statuses: HashMap<u8, Status>,
}

impl Operation {
    fn parse(value: &Value) -> Option<Self> {
        let fields = |key| match value.get(key) {
            None => Some(None),
            Some(fields) => fields
                .as_array()?
                .iter()
                .map(Field::parse)
                .collect::<Option<Vec<_>>>()
                .map(Some),
        };
        let statuses = value
            .get("status")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|status| {
                Some((
                    status.get("value")?.as_u64()?.try_into().ok()?,
                    Status {
                        name: status.get("name")?.as_str()?.to_string(),
                        is_expected: status.get("expected").and_then(Value::as_bool) == Some(true),
                    },
                ))
            })
            .collect::<Option<_>>()?;

        Some(Self {
            name: value.get("name")?.as_str()?.to_string(),
            opcode: value.get("opcode")?.as_u64()?.try_into().ok()?,
            metadata: fields("metadata")?.unwrap_or_default(),
            completion_metadata: fields("completion_metadata")?,
            completion_data: fields("completion_data")?,
            data_type: match value.get("completion_data_type") {
                None => None,
                Some(data_type) => Some(match data_type.as_str()? {
                    "dwords" => DataType::Dwords,
                    "capabilities" => DataType::Capabilities,
                    "buffers" => DataType::Buffers,
                    _ => return None,
                }),
            },
            statuses,
        })
    }

    fn find(opcode: u16) -> Option<&'static Self> {
        OPERATIONS.iter().find(|o| o.opcode == opcode)
    }

    fn has_completion_data(&self) -> bool {
        self.completion_data.is_some() || self.data_type.is_some()
    }

    /// The driver reads the metadata back if it passed it to the operation.
    fn has_completion_metadata(&self) -> bool {
        self.completion_metadata.is_some() || !self.metadata.is_empty()
    }
}

/// How a router operation ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouterOperationStatus {
    /// The router completed it. This is the `Status` field and `0` means success.
    Completed(u8),
    /// The router does not support the operation.
    NotSupported,
    /// The router did not complete it in time.
    TimedOut,
    /// The trace does not have the end of the operation.
    Unknown,
}

/// Single router operation.
#[derive(Clone, Debug)]
pub struct RouterOperation {
    domain_index: u32,
    route: u64,
    opcode: u16,
    metadata: Option<u32>,
    data: Vec<u32>,
    started: TimeVal,
    completed: Option<TimeVal>,
    polls: u32,
    status: RouterOperationStatus,
    completion_metadata: Option<u32>,
    completion_data: Vec<u32>,
    packets: Vec<usize>,
}

impl RouterOperation {
    /// Returns domain number.
    pub fn domain_index(&self) -> u32 {
        self.domain_index
    }

    /// Returns route string of the router.
    pub fn route(&self) -> u64 {
        self.route
    }

    /// Returns opcode of the operation.
    pub fn opcode(&self) -> u16 {
        self.opcode
    }

    /// Returns name of the operation if it is in the USB4 spec.
    pub fn name(&self) -> Option<&str> {
        Operation::find(self.opcode).map(|o| o.name.as_str())
    }

    /// Returns metadata that was written for the operation.
    pub fn metadata(&self) -> Option<u32> {
        self.metadata
    }

    /// Returns data that was written for the operation.
    pub fn data(&self) -> &[u32] {
        &self.data
    }

    /// Returns when the operation was started.
    pub fn started(&self) -> &TimeVal {
        &self.started
    }

    /// Returns when the operation was seen completed.
    pub fn completed(&self) -> Option<&TimeVal> {
        self.completed.as_ref()
    }

    /// Returns how many times the opcode was read when waiting for the completion.
    pub fn polls(&self) -> u32 {
        self.polls
    }

    /// Returns how the operation ended.
    pub fn status(&self) -> RouterOperationStatus {
        self.status
    }

    /// Returns completion metadata if it was read.
    pub fn completion_metadata(&self) -> Option<u32> {
        self.completion_metadata
    }

    /// Returns completion data that was read.
    pub fn completion_data(&self) -> &[u32] {
        &self.completion_data
    }

    /// Returns the control packets of this operation in the order they are in the trace.
    ///
    /// These are numbered from `0` in the order they were passed to
    /// [`RouterOperationDecoder::update()`].
    pub fn packets(&self) -> &[usize] {
        &self.packets
    }

    /// Describes the operation in a form that can be shown to the user.
    pub fn describe(&self) -> RouterOperationDescription {
        let operation = Operation::find(self.opcode);
        let parameters = match (operation, self.metadata) {
            // It is supposed to be zero if the operation does not use it.
            (Some(operation), Some(0)) if operation.metadata.is_empty() => Vec::new(),
            (Some(operation), Some(metadata)) if !operation.metadata.is_empty() => {
                decode(&operation.metadata, &[metadata])
            }
            (_, Some(metadata)) => vec![raw_field("Metadata", metadata)],
            (_, None) => Vec::new(),
        };
        let (result, is_problem) = self.describe_status(operation);

        let mut fields = parameters.clone();
        fields.extend(raw_data(&self.data));
        if self.status == RouterOperationStatus::Completed(0) {
            fields.extend(self.describe_completion(operation));
        }

        RouterOperationDescription {
            operation: operation.map_or_else(
                || format!("Router Operation {:#x}", self.opcode),
                |o| o.name.clone(),
            ),
            parameters,
            result,
            is_problem,
            fields,
        }
    }

    fn describe_status(&self, operation: Option<&Operation>) -> (String, bool) {
        let (result, is_problem) = match self.status {
            RouterOperationStatus::Completed(value) => {
                let status = operation.and_then(|o| o.statuses.get(&value));
                let result = match (status, value) {
                    (Some(status), _) => status.name.clone(),
                    (None, 0) => String::from("completed"),
                    (None, 1) => String::from("failed"),
                    (None, value) => format!("failed with status {value:#x}"),
                };
                (result, value != 0 && !status.is_some_and(|s| s.is_expected))
            }
            RouterOperationStatus::NotSupported => (String::from("is not supported"), false),
            RouterOperationStatus::TimedOut => {
                return (format!("timed out (polled {}x)", self.polls), true);
            }
            RouterOperationStatus::Unknown => {
                return (String::from("result is not in the trace"), false);
            }
        };

        let us = self
            .completed
            .map_or(0, |completed| (completed - self.started).num_microseconds());
        (
            format!(
                "{result} ({}.{:03} ms, polled {}x)",
                us / 1000,
                us % 1000,
                self.polls
            ),
            is_problem,
        )
    }

    fn describe_completion(&self, operation: Option<&Operation>) -> Vec<RouterOperationField> {
        let Some(operation) = operation else {
            let metadata = self.completion_metadata;
            return metadata
                .map(|metadata| raw_field("Completion Metadata", metadata))
                .into_iter()
                .chain(raw_data(&self.completion_data))
                .collect();
        };

        let mut fields = match (&operation.completion_metadata, self.completion_metadata) {
            (Some(fields), Some(metadata)) => decode(fields, &[metadata]),
            _ => Vec::new(),
        };
        let data = &self.completion_data[..];
        if data.is_empty() {
            return fields;
        }

        // The driver always reads all the data so leave out what the router did not return.
        let metadata = self.completion_metadata.unwrap_or(0);
        let length = (metadata & 0xff) as usize;
        match operation.data_type {
            Some(DataType::Buffers) => fields.extend(data.iter().take(length).map(describe_buffer)),
            Some(DataType::Capabilities) if self.metadata.is_some_and(|m| m & 0xff == 0) => {
                fields.extend((1..=length).filter_map(|cap| describe_capability(cap, data)));
            }
            Some(DataType::Capabilities) => {
                // Only this one returns something.
                const NOTIFICATION_RETRY_LIMIT: u32 = 4;
                if self.metadata.map(|m| m & 0xff) == Some(NOTIFICATION_RETRY_LIMIT) {
                    fields.push(RouterOperationField {
                        name: String::from("Notification Retry Limit"),
                        value: (data[0] & 0xff).to_string(),
                        value_name: None,
                    });
                }
            }
            Some(DataType::Dwords) => fields.extend(raw_data(data)),
            None => fields.extend(decode(operation.completion_data.iter().flatten(), data)),
        }

        fields
    }
}

fn decode<'a>(
    fields: impl IntoIterator<Item = &'a Field>,
    dwords: &[u32],
) -> Vec<RouterOperationField> {
    fields.into_iter().map(|f| f.decode(dwords)).collect()
}

fn raw_field(name: &str, value: u32) -> RouterOperationField {
    RouterOperationField {
        name: String::from(name),
        value: format!("{value:#010x}"),
        value_name: None,
    }
}

fn raw_data(data: &[u32]) -> impl Iterator<Item = RouterOperationField> {
    data.iter()
        .enumerate()
        .map(|(i, value)| raw_field(&format!("Data[{i}]"), *value))
}

fn describe_buffer(dword: &u32) -> RouterOperationField {
    let name = match dword & 0xffff {
        1 => "baMaxUSB3GenX",
        2 => "baMinDPaux",
        3 => "baMinDPmain",
        4 => "baMaxPCIe",
        5 => "baMaxHI",
        6 => "baMaxUSB3GenT",
        index => &format!("Parameter {index}"),
    };
    RouterOperationField {
        name: String::from(name),
        value: (dword >> 16).to_string(),
        value_name: None,
    }
}

fn describe_capability(cap: usize, data: &[u32]) -> Option<RouterOperationField> {
    const GET_CAPABILITIES: u16 = 0x31;

    let bits = data.get(cap / CAPS_PER_DWORD)? >> (2 * (cap % CAPS_PER_DWORD)) & 3;
    let name = Operation::find(GET_CAPABILITIES)?
        .metadata
        .first()?
        .bits
        .value_name(cap as u32)
        .map_or_else(|| format!("Capability {cap}"), String::from);

    Some(RouterOperationField {
        name,
        value: bits.to_string(),
        value_name: Some(String::from(match bits {
            0 | 2 => "Not supported",
            1 => "Supported",
            _ => "Enabled",
        })),
    })
}

/// Human readable description of a router operation.
///
/// This can be formatted as a single line. It does not have the router.
#[derive(Clone, Debug)]
pub struct RouterOperationDescription {
    /// Name of the operation, or the opcode if it is not known.
    pub operation: String,
    /// What the operation was started with.
    pub parameters: Vec<RouterOperationField>,
    /// How it ended.
    pub result: String,
    /// `true` if this should not happen normally.
    ///
    /// The driver runs some of the operations to find out if the router supports them, so that is
    /// not a problem.
    pub is_problem: bool,
    /// The parameters, and everything that was returned.
    pub fields: Vec<RouterOperationField>,
}

impl RouterOperationDescription {
    /// Formats the parameters as a single line. This is empty if there are none.
    pub fn format_parameters(&self) -> String {
        let parameters: Vec<_> = self
            .parameters
            .iter()
            .map(|p| format!("{}: {}", p.name, p.value_name.as_ref().unwrap_or(&p.value)))
            .collect();

        if parameters.is_empty() {
            String::new()
        } else {
            format!("({})", parameters.join(", "))
        }
    }
}

impl Display for RouterOperationDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.operation)?;
        if !self.parameters.is_empty() {
            write!(f, "{} ", self.format_parameters())?;
        }
        write!(f, "→ {}", self.result)
    }
}

/// Single field in [`RouterOperationDescription`].
#[derive(Clone, Debug)]
pub struct RouterOperationField {
    /// Name of the field.
    pub name: String,
    /// Value of the field.
    pub value: String,
    /// Name of the value if it has one.
    pub value_name: Option<String>,
}

/// What was written before the operation is started.
#[derive(Debug, Default)]
struct Written {
    metadata: Option<u32>,
    data: [Option<u32>; DATA_DWORDS],
    packets: Vec<usize>,
}

#[derive(Debug)]
struct Pending {
    operation: RouterOperation,
    /// When the router was still working on it.
    last_pending: Option<TimeVal>,
    /// How many times it was read after it was completed.
    completed_reads: u32,
}

impl Pending {
    fn is_completed(&self) -> bool {
        self.operation.completed.is_some()
    }

    /// Returns `true` if the driver has read everything it normally does.
    fn is_finished(&self) -> bool {
        if !self.is_completed() {
            return false;
        }
        // The driver reads the status once more after waiting for the completion.
        let is_read = self.completed_reads > 1;
        if self.operation.status == RouterOperationStatus::NotSupported {
            return is_read;
        }

        match Operation::find(self.operation.opcode) {
            Some(o) if o.has_completion_data() => !self.operation.completion_data.is_empty(),
            Some(o) if o.has_completion_metadata() => self.operation.completion_metadata.is_some(),
            Some(_) => is_read,
            None => false,
        }
    }

    /// Returns `false` if this is about some other operation.
    fn read(&mut self, timestamp: &TimeVal, address: u16, data: &[u32]) -> bool {
        let dwords = || (address..).zip(data.iter().copied());

        if let Some((_, value)) = dwords().find(|(offset, _)| *offset == OPCODE) {
            let operation = &mut self.operation;

            if value & OPCODE_MASK != u32::from(operation.opcode) {
                return false;
            }
            if operation.completed.is_some() {
                self.completed_reads += 1;
            } else {
                operation.polls += 1;
                if value & OV != 0 {
                    self.last_pending = Some(*timestamp);
                } else {
                    operation.completed = Some(*timestamp);
                    operation.status = if value & ONS != 0 {
                        RouterOperationStatus::NotSupported
                    } else {
                        let status = (value & STATUS_MASK) >> STATUS_SHIFT;
                        RouterOperationStatus::Completed(status as u8)
                    };
                    self.completed_reads = 1;
                }
            }
        }

        if self.is_completed() {
            for (offset, value) in dwords() {
                match offset {
                    DATA..METADATA => self.operation.completion_data.push(value),
                    METADATA => self.operation.completion_metadata = Some(value),
                    _ => (),
                }
            }
        }

        true
    }

    fn end(mut self) -> RouterOperation {
        let is_timeout = self.last_pending.is_some_and(|last| {
            (last - self.operation.started).num_microseconds() >= PENDING_TIMEOUT_US
        });
        if !self.is_completed() && is_timeout {
            self.operation.status = RouterOperationStatus::TimedOut;
        }
        self.operation
    }
}

#[derive(Debug, Default)]
struct RouterState {
    written: Written,
    pending: Option<Pending>,
}

/// Finds router operations from the control packets.
///
/// Each operation takes several packets. The driver writes the metadata and data, and then the
/// opcode to `ROUTER_CS_26`. It polls the same register until the router is done and then reads
/// the results. Operations that are run by the firmware connection manager are not found.
///
/// # Examples
/// ```no_run
/// # use std::{io, path::Path};
/// use tbtools::trace::{self, Registers, RouterOperationDecoder};
///
/// # fn main() -> io::Result<()> {
/// let mut registers = Registers::default();
/// let mut decoder = RouterOperationDecoder::default();
///
/// for entry in trace::buffer(Path::new("trace.out"))? {
///     registers.update(&entry);
///     for operation in decoder.update(&entry, None, &registers) {
///         println!("{:x} {}", operation.route(), operation.describe());
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default)]
pub struct RouterOperationDecoder {
    routers: HashMap<(u32, u64), RouterState>,
    count: usize,
}

impl RouterOperationDecoder {
    /// Goes through the next entry and returns the operations that are known to have ended.
    ///
    /// This may happen only after some other register is accessed, so check
    /// [`RouterOperation::packets()`] if it matters where the operation ended. The same entry must
    /// be passed to [`Registers::update()`] first.
    pub fn update(
        &mut self,
        entry: &Entry,
        device: Option<&Device>,
        registers: &Registers,
    ) -> Vec<RouterOperation> {
        let index = self.count;
        self.count += 1;

        if entry.dropped() {
            return Vec::new();
        }
        if entry.pdf() == Pdf::HotPlugEvent && entry.unplug() == Some(true) {
            return self
                .routers
                .extract_if(|(domain, route), _| is_behind(entry, *domain, *route))
                .filter_map(|(_, state)| Some(state.pending?.end()))
                .collect();
        }
        // These registers are something else in the older routers.
        if entry.cs().is_none() || is_usb4(entry, device, registers) == Some(false) {
            return Vec::new();
        }

        let router = (entry.domain_index(), entry.route());
        let state = self.routers.entry(router).or_default();
        let packet = entry.packet();
        let access = packet
            .as_ref()
            .and_then(|p| Some((p.data_address()?, p.data()?)));
        let start = access.map(|(address, _)| address).or(entry.offset());
        let is_operation = entry.cs() == Some(ConfigSpace::Router)
            && start.is_some_and(|start| (DATA..=OPCODE).contains(&start));

        if !is_operation {
            return state.pending_if(Pending::is_completed);
        }

        match (entry.pdf(), access) {
            (Pdf::WriteRequest, Some((address, data))) => {
                let ended = state.pending_if(|_| true);
                state.write(router, index, entry.timestamp(), address, data);
                ended
            }
            (Pdf::ReadResponse, Some((address, data))) => {
                let Some(pending) = &mut state.pending else {
                    return Vec::new();
                };
                if !pending.read(entry.timestamp(), address, data) {
                    return state.pending_if(|_| true);
                }
                pending.operation.packets.push(index);
                state.pending_if(Pending::is_finished)
            }
            _ => {
                match &mut state.pending {
                    Some(pending) => pending.operation.packets.push(index),
                    None if entry.pdf() == Pdf::WriteResponse => state.written.packets.push(index),
                    None => (),
                }
                Vec::new()
            }
        }
    }

    /// Returns the operations that were still going on when the trace ended.
    pub fn finish(self) -> Vec<RouterOperation> {
        let mut operations: Vec<_> = self
            .routers
            .into_values()
            .filter_map(|state| Some(state.pending?.end()))
            .collect();
        operations.sort_by_key(|operation| *operation.started());
        operations
    }
}

impl RouterState {
    /// Ends the current operation if `condition` is true for it.
    fn pending_if(&mut self, condition: impl Fn(&Pending) -> bool) -> Vec<RouterOperation> {
        self.pending
            .take_if(|pending| condition(pending))
            .map(Pending::end)
            .into_iter()
            .collect()
    }

    fn write(
        &mut self,
        (domain_index, route): (u32, u64),
        index: usize,
        timestamp: &TimeVal,
        address: u16,
        data: &[u32],
    ) {
        self.written.packets.push(index);

        for (offset, value) in (address..).zip(data) {
            match offset {
                DATA..METADATA => self.written.data[usize::from(offset - DATA)] = Some(*value),
                METADATA => self.written.metadata = Some(*value),
                OPCODE => {
                    let written = std::mem::take(&mut self.written);
                    if value & OV == 0 {
                        continue;
                    }
                    self.pending = Some(Pending {
                        operation: RouterOperation {
                            domain_index,
                            route,
                            opcode: (value & OPCODE_MASK) as u16,
                            metadata: written.metadata,
                            data: written.data.iter().map_while(|d| *d).collect(),
                            started: *timestamp,
                            completed: None,
                            polls: 0,
                            status: RouterOperationStatus::Unknown,
                            completion_metadata: None,
                            completion_data: Vec::new(),
                            packets: written.packets,
                        },
                        last_pending: None,
                        completed_reads: 0,
                    });
                }
                _ => (),
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// Builds the trace. Everything is from the host router.
    #[derive(Default)]
    struct Trace {
        lines: Vec<String>,
    }

    impl Trace {
        fn add(&mut self, function: &str, kind: &str, address: u16, len: usize, data: &[u32]) {
            let header = 0x0400_0000 | (len as u32) << 13 | u32::from(address);
            let data: String = data.iter().map(|d| format!(", {d:#010x}")).collect();
            let dropped = if function == "tb_rx" {
                " dropped=0,"
            } else {
                ""
            };
            let time = self.lines.len();

            self.lines.push(format!(
                "     kworker/0:1-10      [000] .....    {}.{:03}000: {function}: type=TB_CFG_PKG_{kind},{dropped} size=3, domain=0, route=0, offset={address:#x}, len={len}, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000000, {header:#010x}{data}]",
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

        /// Starts the operation, polls it once and completes with `status`.
        fn run(&mut self, opcode: u32, status: u32) -> &mut Self {
            self.write(OPCODE, &[opcode | OV])
                .read(OPCODE, &[opcode | OV])
                .read(OPCODE, &[opcode | status])
                .read(OPCODE, &[opcode | status])
        }

        fn decode(&self) -> Vec<RouterOperation> {
            let mut registers = Registers::default();
            let mut decoder = RouterOperationDecoder::default();
            let mut operations = Vec::new();

            for line in &self.lines {
                let entry = Entry::parse(line).unwrap();
                registers.update(&entry);
                operations.extend(decoder.update(&entry, None, &registers));
            }
            operations.extend(decoder.finish());
            operations
        }

        fn describe(&self) -> Vec<String> {
            self.decode()
                .iter()
                .map(|o| o.describe().to_string())
                .collect()
        }
    }

    fn fields(operation: &RouterOperation) -> Vec<String> {
        operation
            .describe()
            .fields
            .iter()
            .map(|f| match &f.value_name {
                Some(name) => format!("{} {} {name}", f.name, f.value),
                None => format!("{} {}", f.name, f.value),
            })
            .collect()
    }

    #[test]
    fn operations_match_registers() {
        let registers: Value = serde_json::from_str(
            DATA_DIR
                .get_file("registers.json")
                .unwrap()
                .contents_utf8()
                .unwrap(),
        )
        .unwrap();
        let register = registers["router"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "ROUTER_CS_26")
            .unwrap();
        let opcodes = BitField::parse(register).unwrap();
        let opcodes = opcodes[0].value_names().unwrap();

        assert_eq!(opcodes.len(), OPERATIONS.len());
        for operation in OPERATIONS.iter() {
            assert_eq!(opcodes[&operation.opcode.into()], operation.name);
        }
    }

    #[test]
    fn operation() {
        let operations = Trace::default()
            .write(METADATA, &[0x0000_800c])
            .run(0x24, 0)
            .read(METADATA, &[0x0000_800c])
            .read(DATA, &[0x1234_5678])
            // Does not belong to it anymore.
            .read(DATA, &[0])
            .decode();

        assert_eq!(operations.len(), 1);
        let operation = &operations[0];
        assert_eq!(operation.opcode(), 0x24);
        assert_eq!(operation.name(), Some("DROM Read"));
        assert_eq!(operation.metadata(), Some(0x800c));
        assert!(operation.data().is_empty());
        assert_eq!(operation.polls(), 2);
        assert_eq!(operation.status(), RouterOperationStatus::Completed(0));
        assert_eq!(operation.completion_metadata(), Some(0x800c));
        assert_eq!(operation.completion_data(), [0x1234_5678]);
        assert_eq!(operation.packets(), (0..14).collect::<Vec<_>>());
        assert_eq!(
            operation.describe().to_string(),
            "DROM Read (Address: 0x3, Read Size: 1) → completed (5.000 ms, polled 2x)"
        );
        assert_eq!(
            fields(operation),
            ["Address 0x3", "Read Size 1", "Data[0] 0x12345678"]
        );
    }

    #[test]
    fn data() {
        let data: Vec<_> = (0..16).collect();
        let operations = Trace::default()
            .write(DATA, &data)
            .run(0x20, 0)
            // Written one by one, and the old data is not used anymore.
            .write(DATA, &[1])
            .write(DATA + 1, &[2])
            .run(0x20, 0)
            .run(0x21, 1 << STATUS_SHIFT)
            .decode();

        assert_eq!(operations.len(), 3);
        assert_eq!(operations[0].data(), data);
        assert_eq!(operations[1].data(), [1, 2]);
        assert!(operations[2].data().is_empty());
        assert!(operations[2].describe().is_problem);
        assert_eq!(operations[2].packets().len(), 8);
    }

    #[test]
    fn status() {
        let failed = 1 << STATUS_SHIFT;
        let mut trace = Trace::default();
        for (opcode, status) in [
            (0x10, failed),
            (0x11, failed),
            (0x31, ONS),
            (0x32, 5 << STATUS_SHIFT),
        ] {
            trace.write(METADATA, &[1]).run(opcode, status);
        }
        // Same as the driver, results of the unsupported one are not read.
        assert_eq!(
            trace.describe(),
            [
                "Query DP Resource Availability (DisplayPort Number: 1) → resource is not available (5.000 ms, polled 2x)",
                "Allocate DP Resource (DisplayPort Number: 1) → resource was not allocated (5.000 ms, polled 2x)",
                "Get Capabilities (Capability Index: Hot Plug Failure Indication) → is not supported (5.000 ms, polled 2x)",
                "Set Capabilities (Capability Index: Hot Plug Failure Indication, Enable Capability: No) → failed with status 0x5 (5.000 ms, polled 2x)",
            ]
        );
        let problems: Vec<_> = trace
            .decode()
            .iter()
            .map(|o| o.describe().is_problem)
            .collect();
        assert_eq!(problems, [false, true, false, true]);
    }

    #[test]
    fn buffers() {
        let mut data = vec![0x001e_0001, 0x0001_0002, 0x0010_0007];
        // This is not part of the response.
        data.push(0x1234_0005);
        let operations = Trace::default()
            .write(METADATA, &[0])
            .run(0x33, 0)
            .read(METADATA, &[3])
            .read(DATA, &data)
            .decode();

        assert_eq!(
            fields(&operations[0]),
            [
                "Lane Adapter Number 0",
                "Length 3",
                "Lane Adapter Number 0",
                "baMaxUSB3GenX 30",
                "baMinDPaux 1",
                "Parameter 7 16",
            ]
        );
    }

    #[test]
    fn capabilities() {
        let operations = Trace::default()
            .write(METADATA, &[0])
            .run(0x31, 0)
            .read(METADATA, &[3])
            .read(DATA, &[0b0100_1100, 0])
            .write(METADATA, &[4])
            .run(0x31, 0)
            .read(METADATA, &[0x4000_0404])
            .read(DATA, &[0x0a, 0])
            .decode();

        let all = fields(&operations[0]);
        assert_eq!(all[0], "Capability Index 0 All");
        assert_eq!(
            all[4..],
            [
                "Hot Plug Failure Indication 3 Enabled",
                "Sequence Bit in Notification Packet 0 Not supported",
                "Buffer Allocation Per USB4 Port 1 Supported",
            ]
        );
        let single = fields(&operations[1]);
        assert_eq!(single[2], "Capability Supported 1 Yes");
        assert_eq!(single[4], "Notification Retry Limit 10");
    }

    #[test]
    fn unknown_operation() {
        let operations = Trace::default()
            .write(METADATA, &[1])
            .run(0x8001, 0)
            .read(METADATA, &[2])
            .read(DATA, &[3, 4])
            // This tells that it ended.
            .read(0, &[0])
            .decode();

        assert_eq!(operations[0].name(), None);
        assert_eq!(operations[0].packets().len(), 14);
        assert_eq!(
            operations[0].describe().to_string(),
            "Router Operation 0x8001 (Metadata: 0x00000001) → completed (5.000 ms, polled 2x)"
        );
        assert_eq!(fields(&operations[0]).len(), 4);
    }

    #[test]
    fn extra_metadata() {
        let describe = |metadata| {
            Trace::default()
                .write(METADATA, &[metadata])
                .run(0x25, 0)
                .read(METADATA, &[0x1000])
                .describe()
        };
        assert_eq!(
            describe(0),
            ["Get NVM Sector Size → completed (5.000 ms, polled 2x)"]
        );
        assert_eq!(
            describe(5),
            ["Get NVM Sector Size (Metadata: 0x00000005) → completed (5.000 ms, polled 2x)"]
        );
    }

    #[test]
    fn incomplete() {
        let mut trace = Trace::default();
        trace
            // The start is missing.
            .read(OPCODE, &[0x11])
            .write(METADATA, &[1])
            .write(OPCODE, &[0x11 | OV])
            // Something is missing in between.
            .read(OPCODE, &[0x12])
            .write(OPCODE, &[0x11 | OV]);
        // The router is stuck. Each read takes 2 ms.
        for _ in 0..240 {
            trace.read(OPCODE, &[0x11 | OV]);
        }
        trace.write(OPCODE, &[0x12 | OV]);

        let operations = trace.decode();
        let status: Vec<_> = operations
            .iter()
            .map(|o| (o.opcode(), o.status()))
            .collect();
        assert_eq!(
            status,
            [
                (0x11, RouterOperationStatus::Unknown),
                (0x11, RouterOperationStatus::TimedOut),
                (0x12, RouterOperationStatus::Unknown),
            ]
        );
        assert!(operations[1].describe().is_problem);
        assert!(!operations[2].describe().is_problem);
    }

    #[test]
    fn thunderbolt_3() {
        let run = |cs_4| {
            Trace::default()
                .read(0, &[0, 0, 0, 0, cs_4])
                .run(0x21, 0)
                .decode()
                .len()
        };
        assert_eq!(run(0), 0);
        assert_eq!(run(0x2000_0000), 1);
    }
}
