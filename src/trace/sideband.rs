// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

//! Sideband register accesses in the trace.

use super::{Entry, Registers, registers::is_behind};
use crate::{
    ConfigSpace, Device, Pdf,
    debugfs::{Name, Type},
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
}

#[derive(Debug, Default)]
struct PortState {
    /// Address of `PORT_CS_1`.
    cs_1: Option<u16>,
    /// Address of the next capability when the driver goes through them.
    next_cap: Option<u16>,
    /// Data that was written, and the address of the first register.
    data: Option<(u16, Vec<u32>)>,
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
        let (Some(address), Some(data)) = (packet.data_address(), packet.data()) else {
            return Vec::new();
        };
        if registers
            .adapter_type(entry, adapter_num)
            .is_some_and(|kind| kind != Type::Lane)
        {
            return Vec::new();
        }

        let port = (entry.domain_index(), entry.route(), adapter_num);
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
            Pdf::WriteRequest => state.write(port, entry.timestamp(), address, data),
            Pdf::ReadResponse => {
                state.find_cap(address, data, registers.first_cap(entry, adapter_num));
                state.read(port, entry.timestamp(), address, data)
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
        timestamp: &TimeVal,
        address: u16,
        data: &[u32],
    ) -> Option<SidebandAccess> {
        let cs_1 = match data {
            [value] if self.cs_1.is_none_or(|cs_1| cs_1 == address) => *value,
            _ => {
                self.data = Some((address, data.to_vec()));
                return None;
            }
        };
        let length = (cs_1 & LENGTH_MASK) >> LENGTH_SHIFT;
        let target = SidebandTarget::parse(cs_1)
            .filter(|_| cs_1 & PND != 0 && cs_1 & !VALID_MASK == 0)
            .filter(|_| (1..=MAX_LENGTH).contains(&length));
        let Some(target) = target else {
            self.data = Some((address, data.to_vec()));
            return None;
        };

        let incomplete = self.incomplete(port);
        let written = self.data.take();
        let pending = Pending {
            cs_1,
            target,
            timestamp: *timestamp,
            last_pending: None,
            data: written
                .filter(|(start, _)| cs_1 & WNR != 0 && *start == address + 1)
                .map(|(_, data)| data),
            completed: false,
        };
        self.pending = Some((address, pending));
        incomplete
    }

    fn read(
        &mut self,
        port: Port,
        timestamp: &TimeVal,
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
            if cs_1 & PND != 0 {
                pending.last_pending = Some(*timestamp);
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
        pending.data = Some(data[start..].to_vec());
        self.end(port, SidebandStatus::Success)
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
