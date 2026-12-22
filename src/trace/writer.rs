// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Text output of `tbtrace dump`.

use super::{
    ControlPacket, Entry, Record, Registers, RingEntry, RingEvent, RouterOperation,
    RouterOperationDecoder, RouterOperationDescription, SidebandAccess, SidebandDecoder,
    SidebandDescription, adapter_type, find_device, register_info,
};
use crate::{
    Device, Pdf,
    debugfs::{BitFields, Name},
    kmsg::Message,
    operation::Operations,
    util,
};
use nix::sys::time::TimeVal;
use nu_ansi_term::{
    Color::{Cyan, Green, Purple, Red, White, Yellow},
    Style,
};
use std::io::{Result, Write};

// This keeps what is decoded separate from the packet contents, also when the output is parsed.
pub(super) const PACKET_PREFIX: &str = "               |";

struct Decoders {
    sideband: SidebandDecoder,
    operations: Operations,
    router: RouterOperationDecoder,
    packet_index: usize,
}

/// Writes the trace as text.
///
/// This is the same format `tbtrace dump` uses, and it can be read back with
/// [`buffer()`](super::buffer) or passed to `tbtrace`. Task, PID and CPU are not part of it.
///
/// # Examples
/// The following keeps only the packets of one router.
///
/// ```no_run
/// # use std::{fs::File, io::{self, BufWriter}, path::Path};
/// use tbtools::trace::{self, Record, TextWriter};
///
/// # fn main() -> io::Result<()> {
/// let out = BufWriter::new(File::create("filtered.out")?);
/// let mut writer = TextWriter::new(out, 2)?;
///
/// for record in trace::buffer(Path::new("trace.out"))?.records() {
///     if let Record::Control(entry) = &record
///         && entry.route() == 0x301
///     {
///         writer.add(&record, &mut [])?;
///     }
/// }
/// writer.finish()?;
/// # Ok(())
/// # }
/// ```
pub struct TextWriter<W: Write> {
    out: W,
    verbose: u8,
    colors: bool,
    boot_time: Option<TimeVal>,
    registers: Registers,
    decoders: Option<Decoders>,
}

impl<W: Write> TextWriter<W> {
    /// Creates new writer.
    ///
    /// `verbose` is the same as number of `-v` options passed to `tbtrace dump`:
    ///
    /// - `0` only the packets
    /// - `1` names of the registers too
    /// - `2` fields of the registers too
    /// - `3` sideband accesses and router operations too
    ///
    /// Use at least `2` if the output is going to be parsed, otherwise the names and fields that
    /// were read from the hardware are lost.
    pub fn new(out: W, verbose: u8) -> Result<Self> {
        let decoders = if verbose > 2 {
            Some(Decoders {
                sideband: SidebandDecoder::default(),
                operations: Operations::new()?,
                router: RouterOperationDecoder::default(),
                packet_index: 0,
            })
        } else {
            None
        };

        Ok(Self {
            out,
            verbose,
            colors: false,
            boot_time: None,
            registers: Registers::default(),
            decoders,
        })
    }

    /// Use colors in the output. Do not use this if the output is going to be parsed.
    pub fn colors(mut self, colors: bool) -> Self {
        self.colors = colors;
        self
    }

    /// Write timestamps as wall clock time.
    ///
    /// See also [`util::system_boot_time()`].
    pub fn boot_time(mut self, boot_time: Option<TimeVal>) -> Self {
        self.boot_time = boot_time;
        self
    }

    /// Writes one record.
    ///
    /// The register names come from `devices` if the router is there. This can be empty.
    /// [`Record::Other`] is not part of the format so it is skipped.
    pub fn add(&mut self, record: &Record, devices: &mut [Device]) -> Result<()> {
        match record {
            Record::Control(entry) => self.add_entry(entry, devices),
            Record::Ring(entry) => self.write_ring(entry),
            Record::Log(message) => self.add_message(message),
            Record::Other(_) => Ok(()),
        }
    }

    /// Writes one kernel log message.
    pub fn add_message(&mut self, message: &Message) -> Result<()> {
        self.write_timestamp(message.timestamp())?;
        writeln!(self.out, "{}", message.text())
    }

    /// Writes sideband access as single line, and the fields below it if `verbose` is at least `1`.
    ///
    /// This is for reading only, the packets cannot be parsed back from it.
    pub fn add_sideband(&mut self, access: &SidebandAccess, operations: &Operations) -> Result<()> {
        let description = access.describe(operations);

        self.write_timestamp(access.timestamp())?;
        write!(
            self.out,
            "Domain {} Route {:x} Adapter {} ",
            access.domain_index(),
            access.route(),
            access.adapter_num()
        )?;
        self.write_sideband(&description, self.verbose > 0, "")
    }

    /// Writes router operation as single line, and the results below it if `verbose` is at least
    /// `1`.
    ///
    /// This is for reading only, the packets cannot be parsed back from it.
    pub fn add_router_operation(&mut self, operation: &RouterOperation) -> Result<()> {
        self.write_timestamp(operation.started())?;
        write!(
            self.out,
            "Domain {} Route {:x} ",
            operation.domain_index(),
            operation.route()
        )?;
        self.write_router_operation(&operation.describe(), self.verbose > 0, "")
    }

    /// Writes what is still pending and flushes the output.
    ///
    /// Call this after the last record.
    pub fn finish(&mut self) -> Result<()> {
        if let Some(decoders) = self.decoders.take() {
            for access in decoders.sideband.finish() {
                self.write_packet_sideband(&access, &decoders.operations)?;
            }
            for operation in decoders.router.finish() {
                self.write_packet_router_operation(&operation)?;
            }
        }

        self.out.flush()
    }

    fn add_entry(&mut self, entry: &Entry, devices: &mut [Device]) -> Result<()> {
        self.registers.update(entry);
        let device = find_device(devices, entry)?;

        // Borrowed separately because writing needs self.
        let mut decoders = self.decoders.take();
        let result = self.add_packet(entry, device, decoders.as_mut());
        self.decoders = decoders;
        result
    }

    fn add_packet(
        &mut self,
        entry: &Entry,
        device: Option<&Device>,
        decoders: Option<&mut Decoders>,
    ) -> Result<()> {
        let Some(decoders) = decoders else {
            return self.write_packet(entry, device);
        };

        let accesses = decoders.sideband.update(entry, device, &self.registers);
        // Starting a new one means that the previous one did not complete.
        let (before, after) = if entry.pdf() == Pdf::WriteRequest {
            (accesses, Vec::new())
        } else {
            (Vec::new(), accesses)
        };

        // Some of these are known to have ended only when the next packet is something else.
        let (completed, ended): (Vec<_>, Vec<_>) = decoders
            .router
            .update(entry, device, &self.registers)
            .into_iter()
            .partition(|operation| operation.packets().last() == Some(&decoders.packet_index));
        decoders.packet_index += 1;

        for access in &before {
            self.write_packet_sideband(access, &decoders.operations)?;
        }
        for operation in &ended {
            self.write_packet_router_operation(operation)?;
        }
        self.write_packet(entry, device)?;
        for access in &after {
            self.write_packet_sideband(access, &decoders.operations)?;
        }
        for operation in &completed {
            self.write_packet_router_operation(operation)?;
        }

        Ok(())
    }

    fn paint(&self, style: impl Into<Style>, text: &str) -> String {
        if self.colors {
            style.into().paint(text).to_string()
        } else {
            text.to_string()
        }
    }

    fn write_timestamp(&mut self, timestamp: &TimeVal) -> Result<()> {
        let ts = match self.boot_time {
            Some(boot_time) => boot_time + *timestamp,
            None => *timestamp,
        };
        write!(self.out, "[{:5}.{:06}] ", ts.tv_sec(), ts.tv_usec())
    }

    fn write_packet(&mut self, entry: &Entry, device: Option<&Device>) -> Result<()> {
        let Some(packet) = entry.packet() else {
            return Ok(());
        };

        self.write_header(entry, &packet, device)?;

        let mut data_address = packet.data_address().unwrap_or(0);
        let data_start = packet.data_start().unwrap_or(0);

        for (i, field) in (0u16..).zip(packet.fields()) {
            let is_data = packet.data().is_some() && i >= data_start;

            write!(self.out, "{:15}0x{i:02x}", "")?;
            if self.verbose > 1 {
                let address = if is_data {
                    self.paint(Purple.bold(), &format!("{data_address:04x}"))
                } else {
                    "----".to_string()
                };
                write!(self.out, "/{address}")?;
            }

            let value = field.value();
            let [b3, b2, b1, b0] = value.to_be_bytes();
            write!(
                self.out,
                " 0x{value:08x} 0b{b3:08b} {b2:08b} {b1:08b} {b0:08b} {} ",
                util::bytes_to_ascii(&value.to_be_bytes())
            )?;

            let register = (self.verbose > 0 && is_data)
                .then(|| register_info(entry, device, &self.registers, i, data_address, value))
                .flatten();
            match &register {
                Some(register) => self.write_register(register)?,
                None => self.write_register(field)?,
            }

            if is_data {
                data_address += 1;
            }
        }

        Ok(())
    }

    fn write_header(
        &mut self,
        entry: &Entry,
        packet: &ControlPacket,
        device: Option<&Device>,
    ) -> Result<()> {
        let function = self.paint(White.bold(), entry.function());
        let dropped = if entry.dropped() {
            self.paint(Red, "!")
        } else {
            String::new()
        };
        let pdf = self.paint(Green, &entry.pdf().to_string());

        self.write_timestamp(entry.timestamp())?;
        write!(
            self.out,
            "{function} {dropped}{pdf} Domain {} Route {:x} ",
            entry.domain_index(),
            entry.route()
        )?;
        if let Some(adapter_num) = packet.adapter_num() {
            write!(self.out, "Adapter {adapter_num} ")?;
            if let Some(adapter_type) = adapter_type(entry, device, &self.registers, adapter_num) {
                write!(self.out, "/ {adapter_type}")?;
            }
        }
        writeln!(self.out)
    }

    fn write_ring(&mut self, entry: &RingEntry) -> Result<()> {
        let function = self.paint(White.bold(), entry.function());

        self.write_timestamp(entry.timestamp())?;
        write!(
            self.out,
            "{function} Domain {} {} Ring {} ",
            entry.domain_index(),
            entry.direction(),
            entry.hop()
        )?;

        match entry.event() {
            RingEvent::Start {
                size,
                e2e_tx_hop,
                sof_mask,
                eof_mask,
                ..
            } => write!(
                self.out,
                "Size {size} E2E HopID {e2e_tx_hop} SOF Mask {sof_mask:#x} EOF Mask {eof_mask:#x}"
            )?,
            RingEvent::Stop {
                head,
                tail,
                hw_index,
            } => write!(self.out, "Head {head} Tail {tail} Hardware {hw_index}")?,
            RingEvent::Notify { head, tail } | RingEvent::Interrupt { head, tail } => {
                write!(self.out, "Head {head} Tail {tail}")?
            }
            RingEvent::Post(frame) | RingEvent::Complete(frame) => {
                write!(
                    self.out,
                    "Descriptor {} Address {:#x}",
                    frame.desc, frame.addr
                )?;
                if frame.size > 0 {
                    write!(
                        self.out,
                        " Size {} SOF {} EOF {}",
                        frame.size, frame.sof, frame.eof
                    )?;
                }
            }
        }

        let flags = entry.flag_names();
        if !flags.is_empty() {
            let flags = self.paint(Cyan.bold(), &flags.join("|"));
            write!(self.out, " {flags}")?;
        }
        writeln!(self.out)
    }

    fn write_register<T: Name + BitFields<u32>>(&mut self, register: &T) -> Result<()> {
        let name = register.name().filter(|_| self.verbose > 0);
        writeln!(self.out, "{}", name.unwrap_or_default())?;

        if self.verbose < 2 {
            return Ok(());
        }

        for field in register.fields().into_iter().flatten() {
            let value = register.field(field.name());
            let mut name = field.name().to_string();
            if let Some(short_name) = field.short_name() {
                name += &format!(" ({})", self.paint(Yellow.bold(), short_name));
            }
            self.write_field(
                "",
                Some((*field.range().start(), *field.range().end())),
                &name,
                &format!("{value:#x}"),
                field.value_name(value),
            )?;
        }

        Ok(())
    }

    fn write_field(
        &mut self,
        prefix: &str,
        bits: Option<(u8, u8)>,
        name: &str,
        value: &str,
        value_name: Option<&str>,
    ) -> Result<()> {
        let bits = bits
            .map(|(start, end)| format!("[{start:>02}:{end:>02}] "))
            .unwrap_or_default();
        let value = self.paint(Cyan, &format!("{value:>10}"));
        let value_name = value_name
            .map(|name| format!(" → {}", self.paint(Cyan.bold(), name)))
            .unwrap_or_default();

        writeln!(self.out, "{prefix:17}{bits}{value} {name}{value_name}")
    }

    fn write_packet_sideband(
        &mut self,
        access: &SidebandAccess,
        operations: &Operations,
    ) -> Result<()> {
        let title = self.paint(White.bold(), "Sideband");
        write!(self.out, "{PACKET_PREFIX} {title} ")?;
        self.write_sideband(&access.describe(operations), true, PACKET_PREFIX)
    }

    fn write_sideband(
        &mut self,
        description: &SidebandDescription,
        fields: bool,
        prefix: &str,
    ) -> Result<()> {
        if let Some(target) = &description.target {
            write!(self.out, "{target} ")?;
        }
        let direction = if description.is_write {
            "Write"
        } else {
            "Read"
        };
        let register = self.paint(White.bold(), &description.register);
        write!(self.out, "{direction} {register}")?;
        if let Some(value) = &description.value {
            write!(self.out, " {value}")?;
        }
        if let Some(operation) = &description.operation {
            let operation = self.paint(Cyan.bold(), operation);
            write!(self.out, " → {operation}")?;
        }
        if let Some(result) = &description.result {
            let result = self.paint_result(result, description.is_problem);
            write!(self.out, " {result}")?;
        }
        writeln!(self.out)?;

        if fields {
            for field in &description.fields {
                self.write_field(
                    prefix,
                    field.bits,
                    &field.name,
                    &field.format_value(),
                    field.value_name.as_deref(),
                )?;
            }
        }

        Ok(())
    }

    fn write_packet_router_operation(&mut self, operation: &RouterOperation) -> Result<()> {
        let title = self.paint(White.bold(), "Router Operation");
        write!(self.out, "{PACKET_PREFIX} {title} ")?;
        self.write_router_operation(&operation.describe(), true, PACKET_PREFIX)
    }

    fn write_router_operation(
        &mut self,
        description: &RouterOperationDescription,
        fields: bool,
        prefix: &str,
    ) -> Result<()> {
        let operation = self.paint(White.bold(), &description.operation);
        write!(self.out, "{operation} ")?;
        if !description.parameters.is_empty() {
            write!(self.out, "{} ", description.format_parameters())?;
        }
        let result = self.paint_result(&description.result, description.is_problem);
        writeln!(self.out, "→ {result}")?;

        if fields {
            for field in &description.fields {
                self.write_field(
                    prefix,
                    None,
                    &field.name,
                    &field.value,
                    field.value_name.as_deref(),
                )?;
            }
        }

        Ok(())
    }

    fn paint_result(&self, result: &str, is_problem: bool) -> String {
        if is_problem {
            self.paint(Red, result)
        } else {
            result.to_string()
        }
    }
}

#[cfg(test)]
mod test {
    use super::super::{
        Buffer,
        test::{RING_TRACE, TRACE},
    };
    use super::*;

    fn write(input: &str, verbose: u8) -> String {
        let mut out = Vec::new();
        let mut writer = TextWriter::new(&mut out, verbose).unwrap();
        for record in Buffer::from_reader(input.as_bytes()).records() {
            writer.add(&record, &mut []).unwrap();
        }
        writer.finish().unwrap();
        drop(writer);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn output_can_be_parsed() {
        let expected: Vec<_> = Buffer::from_reader(TRACE.as_bytes()).collect();

        for verbose in 0..=3 {
            let text = write(TRACE, verbose);
            let entries: Vec<_> = Buffer::from_reader(text.as_bytes()).collect();

            assert_eq!(entries.len(), expected.len());
            for (entry, expected) in entries.iter().zip(&expected) {
                assert_eq!(entry.timestamp(), expected.timestamp());
                assert_eq!(entry.function(), expected.function());
                assert_eq!(entry.dropped(), expected.dropped());
                assert_eq!(entry.pdf(), expected.pdf());
                assert_eq!(entry.domain_index(), expected.domain_index());
                assert_eq!(entry.route(), expected.route());
                assert_eq!(entry.adapter_num(), expected.adapter_num());
                assert_eq!(entry.data(), expected.data());
            }
            // Nothing is lost if this is done again.
            assert_eq!(write(&text, verbose), text);
        }
    }

    #[test]
    fn ring_events_can_be_parsed() {
        let rings = |input: &str| -> Vec<_> {
            Buffer::from_reader(input.as_bytes())
                .records()
                .filter_map(|record| match record {
                    Record::Ring(entry) => Some((entry.hop(), *entry.event())),
                    _ => None,
                })
                .collect()
        };

        let text = write(RING_TRACE, 2);
        assert_eq!(rings(&text), rings(RING_TRACE));
        assert_eq!(write(&text, 2), text);
    }

    #[test]
    fn colors_are_optional() {
        let record = Buffer::from_reader(TRACE.as_bytes()).records().next();
        let record = record.unwrap();

        for colors in [false, true] {
            let mut out = Vec::new();
            let mut writer = TextWriter::new(&mut out, 2).unwrap().colors(colors);
            writer.add(&record, &mut []).unwrap();
            drop(writer);
            assert_eq!(out.contains(&0x1b), colors);
        }
    }
}
