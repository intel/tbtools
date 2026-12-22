// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Interactive HTML page of the trace.

use super::{
    Entry, OtherEntry, Record, Registers, RingDirection, RingEntry, RingEvent, RouterOperation,
    RouterOperationDecoder, SidebandAccess, SidebandDecoder, access_problem, adapter_type,
    find_device, register_access, register_info,
};
use crate::{
    Device, Pdf,
    debugfs::{BitFields, Name},
    kmsg::Message,
    operation::Operations,
};
use nix::sys::time::{TimeVal, TimeValLike};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Write},
    path::Path,
};

const HTML_TEMPLATE: &str = include_str!("../html/trace.html");
const HTML_DATA: &str = "{{DATA}}";

/// Where the contents of the page come from.
#[derive(Debug, Default)]
pub struct HtmlInfo<'a> {
    /// Name of the trace file, or `live`.
    pub source: &'a str,
    /// Name of the kernel log file, or `live`.
    pub log: Option<&'a str>,
    /// When the system was booted, in seconds since the epoch.
    pub boot: Option<i64>,
    /// Show wall clock time by default.
    pub wall: bool,
    /// See [`Buffer::written()`](super::Buffer::written).
    pub written: Option<(u64, u64)>,
}

/// Collects the rows for the HTML page.
///
/// Strings and register descriptions are stored only once and referenced by their index. This keeps
/// the page size reasonable with large traces.
#[derive(Default)]
pub struct HtmlPage {
    registers: Registers,
    strs: Vec<String>,
    str_index: HashMap<String, usize>,
    regs: Vec<String>,
    reg_index: HashMap<String, usize>,
    rows: Vec<(i64, String)>,
    // Rows of the control packets.
    packets: Vec<usize>,
    decoder: SidebandDecoder,
    sideband: Vec<SidebandAccess>,
    operation_decoder: RouterOperationDecoder,
    operations: Vec<RouterOperation>,
}

impl HtmlPage {
    fn string(&mut self, s: &str) -> usize {
        if let Some(index) = self.str_index.get(s) {
            return *index;
        }
        self.strs.push(s.to_string());
        self.str_index.insert(s.to_string(), self.strs.len() - 1);
        self.strs.len() - 1
    }

    /// Adds description of the register. Writes do not change the `read_only` bits.
    fn register<T: BitFields<u32> + Name>(&mut self, register: &T, read_only: u32) -> usize {
        let fields: Vec<_> = register
            .fields()
            .into_iter()
            .flatten()
            .map(|f| {
                // Sort to keep the output same between runs.
                let values = if f.is_usb_vendor_id() {
                    // There can be thousands of these so add only the one that is needed.
                    let id = register.field_value(f);
                    f.value_name(id).map(|name| BTreeMap::from([(id, name)]))
                } else {
                    f.value_names()
                        .map(|v| v.iter().map(|(v, name)| (*v, name.as_str())).collect())
                };
                json!([
                    f.range().start(),
                    f.range().end(),
                    f.name(),
                    f.short_name(),
                    values
                ])
            })
            .collect();
        let register = json!([register.name(), fields, read_only]).to_string();

        if let Some(index) = self.reg_index.get(&register) {
            return *index;
        }
        self.regs.push(register.clone());
        self.reg_index.insert(register, self.regs.len() - 1);
        self.regs.len() - 1
    }

    fn add_row(&mut self, timestamp: &TimeVal, row: Value) {
        self.rows.push((usecs(timestamp), row.to_string()));
    }

    /// Adds one entry.
    ///
    /// The `devices` are used to get names of the registers. It can be empty if the trace is not from
    /// this system.
    pub fn add(&mut self, record: &Record, devices: &mut [Device]) -> io::Result<()> {
        match record {
            Record::Control(entry) => {
                let device = find_device(devices, entry)?;
                self.registers.update(entry);
                self.sideband
                    .extend(self.decoder.update(entry, device, &self.registers));
                self.operations.extend(self.operation_decoder.update(
                    entry,
                    device,
                    &self.registers,
                ));
                self.packets.push(self.rows.len());
                self.add_control(entry, device);
            }
            Record::Ring(entry) => self.add_ring(entry),
            Record::Other(entry) => self.add_other(entry),
            Record::Log(message) => self.add_message(message),
        }
        Ok(())
    }

    /// Adds kernel log message. These can be in any order.
    pub fn add_message(&mut self, message: &Message) {
        let ts = message.timestamp();
        self.add_row(ts, json!([0, usecs(ts), message.level(), message.text()]));
    }

    fn add_control(&mut self, entry: &Entry, device: Option<&Device>) {
        let packet = entry.packet();
        let packet = packet.as_ref();
        let data_address = packet.and_then(|p| p.data_address());
        let data_start = packet
            .filter(|p| p.data().is_some())
            .and_then(|p| p.data_start());

        let mut words = Vec::new();
        for (i, f) in packet.iter().flat_map(|p| p.fields()).enumerate() {
            let register = data_start
                .filter(|start| i as u16 >= *start)
                .and_then(|start| {
                    let address = data_address?.checked_add(i as u16 - start)?;
                    register_info(entry, device, &self.registers, i as u16, address, f.value())
                });
            words.push(f.value() as usize);
            words.push(match register {
                Some(register) => {
                    let access = register_access(entry, device, &self.registers, &register);
                    self.register(&register, access.read_only())
                }
                None => self.register(f, 0),
            });
        }

        let adapter = entry
            .adapter_num()
            .or_else(|| packet.and_then(|p| p.adapter_num()))
            .map(
                |num| match adapter_type(entry, device, &self.registers, num) {
                    Some(adapter_type) => format!("{num} / {adapter_type}"),
                    None => num.to_string(),
                },
            );
        let packet_type = packet
            .filter(|p| p.is_xdomain())
            .and_then(|p| p.field_by_bitfield_name("Packet Type"))
            .and_then(|f| {
                let bitfield = f.field_by_name("Packet Type")?;
                bitfield.value_name(f.field_value(bitfield))
            });

        let ts = entry.timestamp();
        let previous = packet
            .filter(|_| entry.pdf() == Pdf::WriteRequest)
            .and_then(|p| Some((p.data_address()?, p.data()?.len())))
            .map(|(address, len)| {
                (0..len)
                    .map(|i| {
                        let previous = self.registers.previous(address.checked_add(i as u16)?)?;
                        Some((previous.value(), usecs(ts) - usecs(previous.timestamp())))
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|previous| previous.iter().any(Option::is_some));
        let row = json!([
            1,
            usecs(ts),
            self.string(entry.task()),
            entry.pid(),
            entry.cpu(),
            self.string(entry.function()),
            self.string(&entry.pdf().to_string()),
            entry.dropped() as u8,
            entry.domain_index(),
            self.string(&format!("{:x}", entry.route())),
            adapter.map(|a| self.string(&a)),
            entry.cs().map(|cs| self.string(&cs.to_string())),
            data_address,
            packet.and_then(|p| p.data_size()),
            entry.event().map(|e| self.string(&e.to_string())),
            // Only the hotplug event has this.
            entry
                .unplug()
                .filter(|_| entry.pdf() == Pdf::HotPlugEvent)
                .map(|u| u as u8),
            packet_type.map(|t| self.string(t)),
            data_start,
            words,
            entry.pdf().to_num(),
            previous,
            access_problem(entry, device, &self.registers),
        ]);
        self.add_row(ts, row);
    }

    fn add_ring(&mut self, entry: &RingEntry) {
        let ts = entry.timestamp();
        let mut row = vec![
            json!(2),
            json!(usecs(ts)),
            json!(self.string(entry.task())),
            json!(entry.pid()),
            json!(entry.cpu()),
            json!(self.string(entry.function())),
            json!((entry.direction() == RingDirection::Tx) as u8),
            json!(entry.hop()),
            json!(entry.domain_index()),
        ];
        let event = match entry.event() {
            RingEvent::Start {
                size,
                flags,
                e2e_tx_hop,
                sof_mask,
                eof_mask,
            } => json!([size, flags, e2e_tx_hop, sof_mask, eof_mask]),
            RingEvent::Stop {
                head,
                tail,
                hw_index,
            } => json!([head, tail, hw_index]),
            RingEvent::Notify { head, tail } | RingEvent::Interrupt { head, tail } => {
                json!([head, tail])
            }
            // JavaScript numbers cannot hold all 64-bit addresses.
            RingEvent::Post(frame) | RingEvent::Complete(frame) => json!([
                frame.desc,
                format!("{:#x}", frame.addr),
                frame.size,
                frame.sof,
                frame.eof,
                frame.flags
            ]),
        };
        if let Value::Array(mut event) = event {
            row.append(&mut event);
        }
        self.add_row(ts, Value::Array(row));
    }

    fn add_other(&mut self, entry: &OtherEntry) {
        let ts = entry.timestamp();
        let row = json!([
            3,
            usecs(ts),
            self.string(entry.task()),
            entry.pid(),
            entry.cpu(),
            self.string(entry.function()),
            entry.message(),
        ]);
        self.add_row(ts, row);
    }

    /// Writes the page to `out`.
    pub fn write<W: Write>(mut self, info: &HtmlInfo, out: &mut W) -> io::Result<()> {
        let meta = json!({
            "version": env!("CARGO_PKG_VERSION"),
            // The pages are shared with others so leave the directories out.
            "source": file_name(info.source),
            "log": info.log.map(file_name),
            "boot": info.boot,
            "wall": info.wall,
            "written": info.written,
        });
        // The data is inside a script element so do not let it end that.
        let escape = |s: &str| s.replace('<', "\\u003c");
        let (header, footer) = HTML_TEMPLATE
            .split_once(HTML_DATA)
            .expect("no data in the HTML template");

        // This is stable so entries with the same timestamp stay in order.
        let mut order: Vec<_> = (0..self.rows.len()).collect();
        order.sort_by_key(|row| self.rows[*row].0);
        let mut position = vec![0; order.len()];
        for (i, row) in order.iter().enumerate() {
            position[*row] = i;
        }

        let to_rows = |packets: &[usize]| -> Vec<_> {
            packets
                .iter()
                .map(|packet| position[self.packets[*packet]])
                .collect()
        };

        let operations = Operations::new()?;
        self.sideband.extend(self.decoder.finish());
        let sideband: Vec<_> = self
            .sideband
            .iter()
            .map(|access| {
                let description = access.describe(&operations);
                let fields: Vec<_> = description
                    .fields
                    .iter()
                    .map(|f| json!([f.bits, f.format_value(), f.name, f.value_name]))
                    .collect();
                json!([
                    description.to_string(),
                    description.is_problem as u8,
                    access.is_poll() as u8,
                    fields,
                    to_rows(access.packets())
                ])
                .to_string()
            })
            .collect();

        self.operations.extend(self.operation_decoder.finish());
        let router_operations: Vec<_> = self
            .operations
            .iter()
            .map(|operation| {
                let description = operation.describe();
                let fields: Vec<_> = description
                    .fields
                    .iter()
                    .map(|f| json!([null, f.value, f.name, f.value_name]))
                    .collect();
                json!([
                    description.to_string(),
                    description.is_problem as u8,
                    0,
                    fields,
                    to_rows(operation.packets())
                ])
                .to_string()
            })
            .collect();

        write!(out, "{header}{{\"meta\":{},", escape(&meta.to_string()))?;
        writeln!(out, "\"strs\":{},", escape(&json!(self.strs).to_string()))?;
        writeln!(out, "\"regs\":[{}],", escape(&self.regs.join(",\n")))?;
        writeln!(out, "\"sideband\":[{}],", escape(&sideband.join(",\n")))?;
        writeln!(
            out,
            "\"operations\":[{}],",
            escape(&router_operations.join(",\n"))
        )?;
        writeln!(out, "\"rows\":[")?;
        for (i, row) in order.iter().enumerate() {
            let comma = if i + 1 < order.len() { "," } else { "" };
            writeln!(out, "{}{comma}", escape(&self.rows[*row].1))?;
        }
        write!(out, "]}}{footer}")
    }
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or(path.into(), |name| name.to_string_lossy())
        .into_owned()
}

fn usecs(ts: &TimeVal) -> i64 {
    ts.num_microseconds()
}
