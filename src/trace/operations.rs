// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Port and router operations of the whole trace.

use super::{
    Entry, PortOperation, Record, Registers, RouterOperation, RouterOperationDecoder,
    SidebandAccess, SidebandDecoder, SidebandStatus, SidebandTarget, registers::is_behind,
};
use crate::{
    Device, Pdf,
    operation::{self, Operations},
    sideband::{Completion, OPCODE, Opcode},
};
use nix::sys::time::{TimeVal, TimeValLike};
use std::{collections::HashMap, sync::LazyLock};

/// Domain, route, adapter number and whose sideband registers these are.
type Target = (u32, u64, u8, SidebandTarget);

// Nobody waits this long between the polls.
const POLL_INTERVAL_MAX_US: i64 = 1_000_000;

/// How a port operation ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidebandOperationStatus {
    /// The target completed it.
    Completed(Completion),
    /// The target did not complete it in time.
    TimedOut,
    /// The trace does not have the end of the operation.
    ///
    /// The driver does not wait for all the operations so this is normal for some of them.
    Unknown,
}

/// Single port operation with all the sideband accesses it took.
#[derive(Clone, Debug)]
pub struct SidebandOperation {
    domain_index: u32,
    route: u64,
    adapter_num: u8,
    target: SidebandTarget,
    operation: PortOperation,
    status: SidebandOperationStatus,
    ended: TimeVal,
    records: Vec<usize>,
}

impl SidebandOperation {
    /// Returns domain number.
    pub fn domain_index(&self) -> u32 {
        self.domain_index
    }

    /// Returns route string of the router.
    pub fn route(&self) -> u64 {
        self.route
    }

    /// Returns lane adapter of the USB4 port that was used for the operation.
    pub fn adapter_num(&self) -> u8 {
        self.adapter_num
    }

    /// Returns who was supposed to run the operation.
    pub fn target(&self) -> SidebandTarget {
        self.target
    }

    /// Returns the operation itself.
    pub fn operation(&self) -> &PortOperation {
        &self.operation
    }

    /// Returns name of the operation, or the opcode if it is not known.
    pub fn name(&self) -> String {
        static OPERATIONS: LazyLock<Option<Operations>> = LazyLock::new(|| Operations::new().ok());

        let opcode = self.operation.opcode().to_string();
        let target = match self.target {
            SidebandTarget::Retimer(_) => operation::Target::Retimer,
            _ => operation::Target::Port(self.adapter_num),
        };
        OPERATIONS
            .as_ref()
            .and_then(|operations| {
                let vendor = self.operation.vendor().unwrap_or(0);
                operations.find(&opcode, target, vendor).ok().flatten()
            })
            .map_or(opcode, |operation| operation.name().to_string())
    }

    /// Returns how the operation ended.
    pub fn status(&self) -> SidebandOperationStatus {
        self.status
    }

    /// Returns when the operation was seen completed, or running if it never completed.
    pub fn ended(&self) -> &TimeVal {
        &self.ended
    }

    /// Returns indices of the records that belong to this operation, starting from the write of the
    /// opcode.
    pub fn records(&self) -> &[usize] {
        &self.records
    }

    fn new(access: &SidebandAccess, operation: &PortOperation) -> Self {
        Self {
            domain_index: access.domain_index(),
            route: access.route(),
            adapter_num: access.adapter_num(),
            target: access.target(),
            operation: operation.clone(),
            status: SidebandOperationStatus::Unknown,
            ended: *operation.started(),
            records: access.packets().to_vec(),
        }
    }

    /// Returns `true` if this is not from the one who waits for the operation.
    ///
    /// The driver reads the opcode also when it finds a retimer. If the previous operation never
    /// completed it is still there.
    fn is_late_poll(&self, access: &SidebandAccess, operation: &PortOperation) -> bool {
        operation.completion().is_none()
            && (*access.timestamp() - self.ended).num_microseconds() > POLL_INTERVAL_MAX_US
    }

    fn add(&mut self, access: &SidebandAccess, operation: &PortOperation) {
        self.operation = operation.clone();
        self.ended = *access.timestamp();
        self.records.extend(access.packets());
        if let Some(completion) = operation.completion() {
            self.status = SidebandOperationStatus::Completed(completion);
        }
    }

    fn end(mut self) -> Self {
        let polled = (self.ended - *self.operation.started()).num_microseconds();
        if self.status == SidebandOperationStatus::Unknown
            && polled >= timeout_us(self.operation.opcode())
        {
            self.status = SidebandOperationStatus::TimedOut;
        }
        self
    }
}

/// This is how long the driver waits, less the time between the last poll and the timeout.
fn timeout_us(opcode: Opcode) -> i64 {
    match &opcode.0.to_le_bytes() {
        b"RHMG" | b"RSMG" => 2_400_000,
        _ => 400_000,
    }
}

#[derive(Default)]
struct SidebandOperations {
    running: HashMap<Target, SidebandOperation>,
    ended: Vec<SidebandOperation>,
}

impl SidebandOperations {
    fn add(&mut self, access: &SidebandAccess) {
        let target = (
            access.domain_index(),
            access.route(),
            access.adapter_num(),
            access.target(),
        );
        let is_opcode = access.register().offset() == OPCODE;

        match (access.status(), access.operation()) {
            (SidebandStatus::Success, Some(operation)) if is_opcode => {
                if access.is_write() {
                    let operation = SidebandOperation::new(access, operation);
                    let previous = self.running.insert(target, operation);
                    self.ended.extend(previous.map(SidebandOperation::end));
                    return;
                }
                if let Some(running) = self.running.get_mut(&target)
                    && !running.is_late_poll(access, operation)
                {
                    running.add(access, operation);
                    if operation.completion().is_none() {
                        return;
                    }
                }
            }
            // Some other operation is running there now.
            (SidebandStatus::Success, None) if is_opcode => (),
            // The target is gone.
            (SidebandStatus::NoResponse, _) => (),
            _ => return,
        }

        let ended = self.running.remove(&target);
        self.ended.extend(ended.map(SidebandOperation::end));
    }

    fn unplug(&mut self, event: &Entry) {
        let ended = self
            .running
            .extract_if(|(domain, route, ..), _| is_behind(event, *domain, *route))
            .map(|(_, operation)| operation.end());
        self.ended.extend(ended);
    }

    fn finish(mut self) -> Vec<SidebandOperation> {
        self.ended
            .extend(self.running.into_values().map(SidebandOperation::end));
        self.ended.sort_by_key(|o| *o.operation.started());
        self.ended
    }
}

/// Finds all the port and router operations in the trace.
///
/// The `devices` are needed to find the sideband registers if the trace does not have the
/// enumeration of the router. The registers of the devices must have been read already, as they are
/// in a [saved state](crate::state::State). It can be empty if the trace is not from this system.
///
/// Both are in the order they were started. [`SidebandOperation::records()`] and
/// [`RouterOperation::packets()`] are indices to `records`.
///
/// # Examples
/// ```no_run
/// # use std::{io, path::Path};
/// use tbtools::trace::{self, Record};
///
/// # fn main() -> io::Result<()> {
/// let records: Vec<Record> = trace::buffer(Path::new("trace.out"))?.records().collect();
/// let (port_operations, _) = trace::find_operations(&records, []);
///
/// for operation in port_operations {
///     println!("{} {:?}", operation.operation().opcode(), operation.status());
/// }
/// # Ok(())
/// # }
/// ```
pub fn find_operations<'a>(
    records: &[Record],
    devices: impl IntoIterator<Item = &'a Device>,
) -> (Vec<SidebandOperation>, Vec<RouterOperation>) {
    let devices: Vec<_> = devices.into_iter().filter(|d| d.is_router()).collect();
    let mut registers = Registers::default();
    let mut sideband_decoder = SidebandDecoder::default();
    let mut router_decoder = RouterOperationDecoder::default();
    let mut sideband = SidebandOperations::default();
    let mut router = Vec::new();
    // The decoders only know about the control packets.
    let mut packets = Vec::new();

    for (index, record) in records.iter().enumerate() {
        let Record::Control(entry) = record else {
            continue;
        };
        let device = devices
            .iter()
            .find(|d| d.domain_index() == entry.domain_index() && d.route() == entry.route())
            .copied();

        packets.push(index);
        registers.update(entry);
        for access in sideband_decoder.update(entry, device, &registers) {
            sideband.add(&access);
        }
        if !entry.dropped() && entry.pdf() == Pdf::HotPlugEvent && entry.unplug() == Some(true) {
            sideband.unplug(entry);
        }
        router.extend(router_decoder.update(entry, device, &registers));
    }
    for access in sideband_decoder.finish() {
        sideband.add(&access);
    }
    router.extend(router_decoder.finish());
    router.sort_by_key(|operation| *operation.started());

    let mut sideband = sideband.finish();
    for operation in &mut sideband {
        operation.records.iter_mut().for_each(|i| *i = packets[*i]);
    }
    for operation in &mut router {
        operation.map_packets(|i| packets[i]);
    }

    (sideband, router)
}

#[cfg(test)]
mod test {
    use super::super::Analysis;
    use super::*;

    const CS_1: u16 = 0x9d;
    const PND: u32 = 1 << 31;
    const WNR: u32 = 1 << 24;
    const NR: u32 = 1 << 25;
    /// Opcode of the first retimer.
    const RETIMER: u32 = 0x0012_0408;

    /// Builds the trace. Everything is from lane adapter 1 of the host router.
    #[derive(Default)]
    struct Trace {
        lines: Vec<String>,
        ms: usize,
    }

    impl Trace {
        fn line(&mut self, line: &str) {
            self.lines.push(format!(
                "     kworker/0:1-10      [000] .....    {}.{:03}000: {line}",
                self.ms / 1000,
                self.ms % 1000,
            ));
        }

        fn packet(&mut self, kind: &str, address: u16, data: u32) {
            let function = if kind == "WRITE" {
                "tb_tx: type=TB_CFG_PKG_WRITE,"
            } else {
                "tb_rx: type=TB_CFG_PKG_READ, dropped=0,"
            };
            let header = 0x0208_2000 | u32::from(address);
            self.line(&format!(
                "{function} size=4, domain=0, route=0, offset={address:#x}, len=1, port=1, config=0x1, seq=0, data=[0x00000000, 0x00000000, {header:#010x}, {data:#010x}]"
            ));
        }

        fn write(&mut self, opcode: &str) -> &mut Self {
            self.packet("WRITE", CS_1 + 1, value(opcode));
            self.packet("WRITE", CS_1, RETIMER | WNR | PND);
            self.packet("READ", CS_1, RETIMER | WNR);
            self
        }

        fn read(&mut self, opcode: &str) -> &mut Self {
            self.packet("WRITE", CS_1, RETIMER | PND);
            self.packet("READ", CS_1, RETIMER);
            self.packet("READ", CS_1 + 1, value(opcode));
            self
        }

        fn poll(&mut self, opcode: &str, ms: usize) -> &mut Self {
            for _ in 0..ms / 5 {
                self.ms += 5;
                self.read(opcode);
            }
            self
        }

        fn records(&self) -> Vec<Record> {
            self.lines
                .iter()
                .map(|line| Record::parse(line).unwrap())
                .collect()
        }

        fn status(&self) -> Vec<(String, SidebandOperationStatus)> {
            find_operations(&self.records(), [])
                .0
                .iter()
                .map(|o| (o.operation().opcode().to_string(), o.status()))
                .collect()
        }
    }

    fn value(opcode: &str) -> u32 {
        if opcode.is_empty() {
            0
        } else {
            opcode.parse::<Opcode>().unwrap().0
        }
    }

    fn expected(
        status: &[(&str, SidebandOperationStatus)],
    ) -> Vec<(String, SidebandOperationStatus)> {
        status
            .iter()
            .map(|(opcode, status)| (value(opcode), status))
            .map(|(opcode, status)| (Opcode(opcode).to_string(), *status))
            .collect()
    }

    #[test]
    fn completed() {
        let mut trace = Trace::default();
        trace.write("LAST").poll("LAST", 10).read("");
        trace.write("GNSS").poll("GNSS", 10).read("ERR ");

        assert_eq!(
            trace.status(),
            expected(&[
                (
                    "LAST",
                    SidebandOperationStatus::Completed(Completion::Success)
                ),
                (
                    "GNSS",
                    SidebandOperationStatus::Completed(Completion::Failed)
                ),
            ])
        );
    }

    #[test]
    fn timed_out() {
        let mut trace = Trace::default();
        // Not a control packet so the indices are different.
        trace.line("something: else");
        trace.write("GNSS").poll("GNSS", 500);
        trace.write("USUP").poll("USUP", 500);
        // Next time the retimer is found.
        trace.ms += 100_000;
        trace.read("USUP");

        let records = trace.records();
        let (operations, _) = find_operations(&records, []);

        assert_eq!(
            trace.status(),
            expected(&[
                ("GNSS", SidebandOperationStatus::TimedOut),
                ("USUP", SidebandOperationStatus::TimedOut),
            ])
        );
        assert_eq!(operations[1].operation().polls(), 100);
        let operation = &operations[0];
        assert_eq!(operation.target(), SidebandTarget::Retimer(1));
        assert_eq!(operation.operation().polls(), 100);
        assert_eq!(operation.records()[0], 1);

        // The trace does not have the write responses so don't look for those here.
        let mut analysis = Analysis::default();
        analysis.check_operations(&records, []);
        let problems: Vec<_> = analysis.problems().collect();
        assert_eq!(
            problems,
            [
                (1, "GET_NVM_SECTOR_SIZE did not complete"),
                (
                    operations[1].records()[0],
                    "UNSET_INBOUND_SBTX did not complete"
                ),
            ]
        );
        assert_eq!(
            (*operation.ended() - *operation.operation().started()).num_milliseconds(),
            500
        );
    }

    #[test]
    fn unknown() {
        let mut trace = Trace::default();
        // The driver does not wait for this one.
        trace.write("ENUM");
        trace.ms += 1000;
        trace.write("ENUM");
        // This takes longer than the others.
        trace.write("RSMG").poll("RSMG", 1000).read("");
        trace.write("RSMG").poll("RSMG", 1000);
        // Retimer disappears.
        trace.write("LAST").poll("LAST", 10);
        trace.packet("WRITE", CS_1, RETIMER | PND);
        trace.packet("READ", CS_1, RETIMER | NR);
        // The trace ends.
        trace.write("GNSS").poll("GNSS", 100);

        let success = SidebandOperationStatus::Completed(Completion::Success);
        let unknown = SidebandOperationStatus::Unknown;
        assert_eq!(
            trace.status(),
            expected(&[
                ("ENUM", unknown),
                ("ENUM", unknown),
                ("RSMG", success),
                ("RSMG", unknown),
                ("LAST", unknown),
                ("GNSS", unknown),
            ])
        );
    }
}
