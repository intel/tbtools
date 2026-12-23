// Trace the control traffic of the Thunderbolt/USB4 bus.
//
// Copyright (C) 2024, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::{self, Parser, Subcommand};
use csv::Writer;
use nix::{sys::time::TimeVal, unistd::Uid};
use nu_ansi_term::Color::{Cyan, Green, Purple, Red, White, Yellow};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::{self, BufWriter, IsTerminal, Write},
    path::Path,
    process,
};
use tbtools::{
    Address, ConfigSpace, Device, Kind, Pdf,
    debugfs::{self, BitField, BitFields, Name, Register},
    kmsg, trace, util,
};

const HTML_TEMPLATE: &str = include_str!("../html/trace.html");
const HTML_DATA: &str = "{{DATA}}";

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "Trace Thunderbolt/USB4 transport layer configuration traffic", long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Shows tracing status (enabled/disabled)
    Status,
    /// Enables tracing
    Enable {
        /// Filter by domain number
        #[arg(short, long)]
        domain: Option<u8>,
    },
    /// Disables tracing
    Disable,
    /// Dumps the current tracing buffer
    Dump {
        /// Trace input file if not reading through tracefs. Can also be text output of this tool
        #[arg(short, long)]
        input: Option<String>,
        /// Merge kernel log from this file (output of dmesg) with the trace
        #[arg(short = 'k', long, conflicts_with = "script")]
        dmesg: Option<String>,
        /// Do not include kernel log of the running system in the HTML output
        #[arg(long, conflicts_with = "dmesg")]
        no_dmesg: bool,
        /// Output suitable for scripting
        #[arg(short = 'S', long, group = "output")]
        script: bool,
        /// Interactive HTML page with everything in the trace buffer and the kernel log
        #[arg(short = 'H', long, group = "output")]
        html: bool,
        /// Timestamp as system wall clock time instead of seconds from boot
        #[arg(short = 'T', long)]
        time: bool,
        /// Verbose output
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,
    },
    /// Clears the tracing buffer
    Clear,
}

fn color_function(function: &str) -> String {
    if io::stdout().is_terminal() {
        White.bold().paint(function).to_string()
    } else {
        function.to_string()
    }
}

fn color_dropped(dropped: bool) -> String {
    if !dropped {
        return String::from("");
    }
    if io::stdout().is_terminal() {
        Red.paint("!").to_string()
    } else {
        "!".to_string()
    }
}

fn color_pdf(pdf: &Pdf) -> String {
    if io::stdout().is_terminal() {
        Green.paint(pdf.to_string()).to_string()
    } else {
        pdf.to_string()
    }
}

fn color_field_value(value: &str) -> String {
    if io::stdout().is_terminal() {
        Cyan.paint(format!("{value:>10}")).to_string()
    } else {
        format!("{value:>10}")
    }
}

fn color_field_value_name(name: &str) -> String {
    if io::stdout().is_terminal() {
        Cyan.bold().paint(name).to_string()
    } else {
        name.to_string()
    }
}

fn color_field_short_name(short_name: &str) -> String {
    if io::stdout().is_terminal() {
        Yellow.bold().paint(short_name).to_string()
    } else {
        short_name.to_string()
    }
}

fn color_address(address: u16) -> String {
    if io::stdout().is_terminal() {
        Purple.bold().paint(format!("{address:04x}")).to_string()
    } else {
        format!("{address:04x}")
    }
}

fn color_tracing(enabled: bool) -> String {
    let s = if enabled { "Enabled" } else { "Disabled" };

    if io::stdout().is_terminal() {
        let c = if enabled { Green } else { White };
        c.paint(s).to_string()
    } else {
        s.to_string()
    }
}

fn timestamp(ts: &TimeVal, boot_time: Option<TimeVal>) -> TimeVal {
    if let Some(boot_time) = boot_time {
        boot_time + *ts
    } else {
        *ts
    }
}

fn dump_header(
    entry: &trace::Entry,
    packet: &trace::ControlPacket,
    record: Option<&mut Vec<String>>,
    device: Option<&Device>,
    registers: &trace::Registers,
    boot_time: Option<TimeVal>,
) {
    let ts = timestamp(entry.timestamp(), boot_time);

    if let Some(record) = record {
        record.push(format!(
            "{}.{:06}",
            entry.timestamp().tv_sec(),
            entry.timestamp().tv_usec()
        ));
        if ts != *entry.timestamp() {
            record.push(format!("{}.{:06}", ts.tv_sec(), ts.tv_usec()));
        } else {
            record.push(String::new());
        }
        record.push(entry.function().to_string());
        record.push(entry.dropped().to_string());
        record.push(entry.pdf().to_string());
        if let Some(cs) = entry.cs() {
            record.push(cs.to_string());
        } else {
            record.push(String::new());
        }
        record.push(format!("{}", entry.domain_index()));
        record.push(format!("{:x}", entry.route()));
        if let Some(adapter_num) = packet.adapter_num() {
            record.push(adapter_num.to_string());
            record.push(adapter_type(entry, device, registers, adapter_num).unwrap_or_default());
        } else {
            record.push(String::new());
            record.push(String::new());
        }
    } else {
        print!("[{:5}.{:06}] ", ts.tv_sec(), ts.tv_usec());
        print!("{} ", color_function(entry.function()));
        print!("{}", color_dropped(entry.dropped()));
        print!("{} ", color_pdf(&entry.pdf()));
        print!("Domain {} ", entry.domain_index());
        print!("Route {:x} ", entry.route());

        if let Some(adapter_num) = packet.adapter_num() {
            print!("Adapter {adapter_num} ");
            if let Some(adapter_type) = adapter_type(entry, device, registers, adapter_num) {
                print!("/ {adapter_type}");
            }
        }

        println!();
    }
}

fn dump_name(verbose: u8, record: Option<&mut Vec<String>>, name: &dyn Name) {
    if verbose < 1 {
        println!();
        return;
    }
    if let Some(name) = name.name() {
        if let Some(record) = record {
            record.push(name.to_string());
        } else {
            println!("{name}");
        }
    } else if let Some(record) = record {
        record.push(String::new());
    } else {
        println!();
    }
}

fn dump_fields(verbose: u8, bitfields: &dyn BitFields<u32>) {
    if verbose < 2 {
        return;
    }
    if let Some(fields) = bitfields.fields() {
        for field in fields {
            let v = bitfields.field(field.name());
            let value = color_field_value(&format!("{v:#x}"));
            let value_name = if let Some(value_name) = field.value_name(v) {
                format!(" → {}", color_field_value_name(value_name))
            } else {
                String::from("")
            };
            let short_name = if let Some(short_name) = field.short_name() {
                format!(" ({})", color_field_short_name(short_name))
            } else {
                String::from("")
            };
            println!(
                "{:15}  [{:>02}:{:>02}] {} {}{}{}",
                "",
                field.range().start(),
                field.range().end(),
                value,
                field.name(),
                short_name,
                value_name,
            );
        }
    }
}

fn live_register(
    entry: &trace::Entry,
    device: Option<&Device>,
    data_address: u16,
    data: u32,
) -> Option<Register> {
    if let Some(device) = device {
        // Use the register metadata to print the details if it is available.
        if let Some(register) = match entry.cs() {
            Some(ConfigSpace::Adapter) => {
                if let Some(adapter_num) = entry.adapter_num() {
                    if let Some(adapter) = device.adapter(adapter_num) {
                        adapter.register_by_offset(data_address)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Some(ConfigSpace::Path) => {
                if let Some(adapter_num) = entry.adapter_num() {
                    if let Some(adapter) = device.adapter(adapter_num) {
                        adapter.path_register_by_offset(data_address)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Some(ConfigSpace::Router) => device.register_by_offset(data_address),
            _ => None,
        } {
            // Clone it so that we can fill in the value and use the field metadata too
            // without changing the actual contents.
            let mut register = register.clone();
            register.set_value(data);

            return Some(register);
        }
    }

    None
}

/// Register from the live system or from the text output of this same tool.
enum RegisterInfo<'a> {
    Live(Box<Register>),
    Recorded(&'a trace::RecordedRegister),
}

impl Name for RegisterInfo<'_> {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Live(register) => register.name(),
            Self::Recorded(register) => register.name(),
        }
    }
}

impl BitFields<u32> for RegisterInfo<'_> {
    fn fields(&self) -> Option<&Vec<BitField>> {
        match self {
            Self::Live(register) => register.fields(),
            Self::Recorded(register) => register.fields(),
        }
    }

    fn field_value(&self, field: &BitField) -> u32 {
        match self {
            Self::Live(register) => register.field_value(field),
            Self::Recorded(register) => register.field_value(field),
        }
    }
}

fn extract_register_info<'a>(
    entry: &'a trace::Entry,
    device: Option<&Device>,
    registers: &trace::Registers,
    offset: u16,
    data_address: u16,
    data: u32,
) -> Option<RegisterInfo<'a>> {
    if let Some(register) = entry.register(offset)
        && register.name().is_some()
    {
        return Some(RegisterInfo::Recorded(register));
    }
    live_register(entry, device, data_address, data)
        // The router may be gone already, or this is not the same system.
        .or_else(|| registers.register(entry, data_address, data))
        .map(|r| RegisterInfo::Live(Box::new(r)))
}

fn adapter_type(
    entry: &trace::Entry,
    device: Option<&Device>,
    registers: &trace::Registers,
    adapter_num: u8,
) -> Option<String> {
    if let Some(adapter_type) = entry.adapter_type() {
        return Some(adapter_type.to_string());
    }
    device
        .and_then(|device| device.adapter(adapter_num))
        .map(|adapter| adapter.kind())
        .or_else(|| registers.adapter_type(entry, adapter_num))
        .map(|kind| kind.to_string())
}

fn dump_packet(
    entry: &trace::Entry,
    packet: &trace::ControlPacket,
    verbose: u8,
    device: Option<&Device>,
    registers: &trace::Registers,
) {
    let mut data_address = packet.data_address().unwrap_or(0);
    let data_start = packet.data_start().unwrap_or(0);

    for (i, f) in packet
        .fields()
        .iter()
        .enumerate()
        .map(|(i, f)| (i as u16, f))
    {
        print!("{:15}", "");

        print!("0x{i:02x}");
        if verbose > 1 {
            if packet.data().is_some() && i >= data_start {
                print!("/{}", color_address(data_address));
            } else {
                print!("/----");
            }
        }

        let d = f.value();

        print!(" 0x{d:08x} ");

        print!("0b{:08b}", (d >> 24) & 0xff);
        print!(" {:08b}", (d >> 16) & 0xff);
        print!(" {:08b}", (d >> 8) & 0xff);
        print!(" {:08b} ", d & 0xff);

        print!("{} ", util::bytes_to_ascii(&d.to_be_bytes()));

        if verbose > 0 {
            if packet.data().is_some() && i >= data_start {
                data_address += 1;

                if let Some(register) =
                    extract_register_info(entry, device, registers, i, data_address - 1, d)
                {
                    dump_name(verbose, None, &register);
                    dump_fields(verbose, &register);
                    continue;
                }
            }

            dump_name(verbose, None, f);
            dump_fields(verbose, f);
        } else {
            println!();
        }
    }
}

fn dump_script_packet<W: Write>(
    entry: &trace::Entry,
    packet: &trace::ControlPacket,
    header: &[String],
    writer: &mut Writer<W>,
    verbose: u8,
    device: Option<&Device>,
    registers: &trace::Registers,
) -> io::Result<()> {
    let mut data_address = packet.data_address().unwrap_or(0);
    let data_start = packet.data_start().unwrap_or(0);

    for (i, f) in packet
        .fields()
        .iter()
        .enumerate()
        .map(|(i, f)| (i as u16, f))
    {
        let mut record = header.to_owned();

        record.push(format!("0x{i:02x}"));
        if verbose > 1 {
            if packet.data().is_some() && i >= data_start {
                record.push(format!("0x{data_address:04x}"));
            } else {
                record.push(String::new());
            }
        } else {
            record.push(String::new());
        }
        record.push(format!("0x{:08x}", f.value()));

        if verbose > 0 {
            if packet.data().is_some() && i >= data_start {
                data_address += 1;

                if let Some(register) =
                    extract_register_info(entry, device, registers, i, data_address - 1, f.value())
                {
                    dump_name(verbose, Some(&mut record), &register);
                } else {
                    dump_name(verbose, Some(&mut record), f);
                }
            } else {
                dump_name(verbose, Some(&mut record), f);
            }
        } else {
            record.push(String::new());
        }

        writer.write_record(record)?;
    }

    Ok(())
}

fn dump_message(message: &kmsg::Message, boot_time: Option<TimeVal>) {
    let ts = timestamp(message.timestamp(), boot_time);

    println!("[{:5}.{:06}] {}", ts.tv_sec(), ts.tv_usec(), message.text());
}

/// Collects the rows for the HTML page.
///
/// Strings and register descriptions are stored only once and referenced by their index. This keeps
/// the page size reasonable with large traces.
#[derive(Default)]
struct HtmlPage {
    strs: Vec<String>,
    str_index: HashMap<String, usize>,
    regs: Vec<String>,
    reg_index: HashMap<String, usize>,
    rows: Vec<(i64, String)>,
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

    fn register<T: BitFields<u32> + Name>(&mut self, register: &T) -> usize {
        let fields: Vec<_> = register
            .fields()
            .into_iter()
            .flatten()
            .map(|f| {
                // Sort to keep the output same between runs.
                let values = f
                    .value_names()
                    .map(|v| v.iter().collect::<BTreeMap<_, _>>());
                json!([
                    f.range().start(),
                    f.range().end(),
                    f.name(),
                    f.short_name(),
                    values
                ])
            })
            .collect();
        let register = json!([register.name(), fields]).to_string();

        if let Some(index) = self.reg_index.get(&register) {
            return *index;
        }
        self.regs.push(register.clone());
        self.reg_index.insert(register, self.regs.len() - 1);
        self.regs.len() - 1
    }

    fn add(&mut self, timestamp: &TimeVal, row: Value) {
        self.rows.push((usecs(timestamp), row.to_string()));
    }

    fn add_message(&mut self, message: &kmsg::Message) {
        let ts = message.timestamp();
        self.add(ts, json!([0, usecs(ts), message.level(), message.text()]));
    }

    fn add_control(
        &mut self,
        entry: &trace::Entry,
        device: Option<&Device>,
        registers: &trace::Registers,
    ) {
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
                    extract_register_info(entry, device, registers, i as u16, address, f.value())
                });
            words.push(f.value() as usize);
            words.push(match register {
                Some(register) => self.register(&register),
                None => self.register(f),
            });
        }

        let adapter = entry
            .adapter_num()
            .or_else(|| packet.and_then(|p| p.adapter_num()))
            .map(|num| match adapter_type(entry, device, registers, num) {
                Some(adapter_type) => format!("{num} / {adapter_type}"),
                None => num.to_string(),
            });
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
                        let previous = registers.previous(address.checked_add(i as u16)?)?;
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
        ]);
        self.add(ts, row);
    }

    fn add_other(&mut self, entry: &trace::OtherEntry) {
        let ts = entry.timestamp();
        let row = json!([
            2,
            usecs(ts),
            self.string(entry.task()),
            entry.pid(),
            entry.cpu(),
            self.string(entry.function()),
            entry.message(),
        ]);
        self.add(ts, row);
    }

    fn write<W: Write>(mut self, meta: &Value, out: &mut W) -> io::Result<()> {
        // The data is inside a script element so do not let it end that.
        let escape = |s: &str| s.replace('<', "\\u003c");
        let (header, footer) = HTML_TEMPLATE
            .split_once(HTML_DATA)
            .expect("no data in the HTML template");

        // This is stable so entries with the same timestamp stay in order.
        self.rows.sort_by_key(|(usecs, _)| *usecs);

        write!(out, "{header}{{\"meta\":{},", escape(&meta.to_string()))?;
        writeln!(out, "\"strs\":{},", escape(&json!(self.strs).to_string()))?;
        writeln!(out, "\"regs\":[{}],", escape(&self.regs.join(",\n")))?;
        writeln!(out, "\"rows\":[")?;
        for (i, (_, row)) in self.rows.iter().enumerate() {
            let comma = if i + 1 < self.rows.len() { "," } else { "" };
            writeln!(out, "{}{comma}", escape(row))?;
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
    ts.tv_sec() * 1_000_000 + ts.tv_usec()
}

fn read_dmesg(dmesg: Option<&str>, live: bool) -> io::Result<Option<(String, Vec<kmsg::Message>)>> {
    if let Some(dmesg) = dmesg {
        let messages = kmsg::read(Path::new(dmesg)).map_err(|e| {
            io::Error::new(e.kind(), format!("failed to read kernel log {dmesg}: {e}"))
        })?;
        if messages.is_empty() {
            eprintln!("Warning: no messages with timestamp from boot found in {dmesg}");
        }
        return Ok(Some((dmesg.to_string(), messages)));
    }

    if live {
        match kmsg::live() {
            Ok(messages) => return Ok(Some(("live".to_string(), messages))),
            Err(err) => eprintln!("Warning: failed to read kernel log: {err}"),
        }
    }

    Ok(None)
}

fn is_received_too(
    event: &trace::Entry,
    ahead: &mut VecDeque<trace::Record>,
    records: &mut impl Iterator<Item = trace::Record>,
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
        if let trace::Record::Control(entry) = &ahead[i]
            && entry.pid() == event.pid()
        {
            return entry.function() == "tb_rx" && entry.data() == event.data();
        }
    }

    false
}

fn dump(
    input: Option<String>,
    dmesg: Option<String>,
    no_dmesg: bool,
    script: bool,
    html: bool,
    time: bool,
    verbose: u8,
) -> io::Result<()> {
    let mut devices: Vec<Device> = Vec::new();
    let mut trace_buf;
    let source = input.clone().unwrap_or_else(|| "live".to_string());
    // Read this first because reading the registers below can add more messages.
    let log = read_dmesg(dmesg.as_deref(), html && input.is_none() && !no_dmesg)?;

    if let Some(input) = input {
        trace_buf = trace::buffer(Path::new(&input)).unwrap_or_else(|e| {
            eprintln!("Error: failed open trace input file: {e}");
            process::exit(1);
        });
    } else {
        trace_buf = trace::live_buffer()?;

        // Only add register information if we are running on a live system.
        if verbose > 0 || html {
            let devs = tbtools::find_devices(None)?;
            let mut devs: Vec<_> = devs
                .into_iter()
                .filter(|d| d.kind() == Kind::Router)
                .collect();
            devices.append(&mut devs);
        }
    };

    let boot_time = if time {
        Some(util::system_boot_time()?)
    } else {
        None
    };

    let mut writer = if script {
        let mut writer = Writer::from_writer(io::stdout());
        // Add header.
        writer.write_record([
            "entry",
            "timestamp",
            "datetime",
            "function",
            "dropped",
            "pdf",
            "cs",
            "domain",
            "route",
            "adapter",
            "adapter_type",
            "offset",
            "data_offset",
            "value",
            "name",
        ])?;
        Some(writer)
    } else {
        None
    };

    let mut page = html.then(HtmlPage::default);
    let mut messages = log
        .as_ref()
        .map_or(&[][..], |(_, messages)| messages)
        .iter()
        .peekable();
    let mut registers = trace::Registers::default();
    let mut line = 0;

    let mut records = trace_buf.records();
    let mut ahead = VecDeque::new();

    while let Some(record) = ahead.pop_front().or_else(|| records.next()) {
        if page.is_none() {
            while let Some(message) =
                messages.next_if(|message| message.timestamp() <= record.timestamp())
            {
                dump_message(message, boot_time);
            }
        }

        let entry = match record {
            trace::Record::Control(entry) => entry,
            trace::Record::Other(entry) => {
                if let Some(ref mut page) = page {
                    page.add_other(&entry);
                }
                continue;
            }
            trace::Record::Log(message) => {
                if let Some(ref mut page) = page {
                    page.add_message(&message);
                } else if writer.is_none() {
                    dump_message(&message, boot_time);
                }
                continue;
            }
        };

        registers.update(&entry);

        let mut device = devices
            .iter_mut()
            .find(|d| d.domain_index() == entry.domain_index() && d.route() == entry.route());

        if let Some(ref mut device) = device {
            device.read_registers_cached()?;
            device.read_adapters_cached()?;
            if let Some(adapters) = device.adapters_mut() {
                for adapter in adapters {
                    let _ = adapter.read_paths_cached();
                }
            }
        }

        // If the event handler did not consume the packet the kernel records it as received too so
        // we skip the event to avoid outputting duplicate data.
        if matches!(entry.pdf(), Pdf::XdomainRequest | Pdf::XdomainResponse)
            && entry.function() == "tb_event"
            && is_received_too(&entry, &mut ahead, &mut records)
        {
            continue;
        }

        if let Some(ref mut page) = page {
            page.add_control(&entry, device.as_deref(), &registers);
        } else if let Some(packet) = entry.packet() {
            if let Some(ref mut writer) = writer {
                let mut header: Vec<String> = vec![line.to_string()];
                // Header part is always the same.
                dump_header(
                    &entry,
                    &packet,
                    Some(&mut header),
                    device.as_deref(),
                    &registers,
                    boot_time,
                );
                dump_script_packet(
                    &entry,
                    &packet,
                    &header,
                    writer,
                    verbose,
                    device.as_deref(),
                    &registers,
                )?;
                line += 1;
            } else {
                dump_header(
                    &entry,
                    &packet,
                    None,
                    device.as_deref(),
                    &registers,
                    boot_time,
                );
                dump_packet(&entry, &packet, verbose, device.as_deref(), &registers);
            }
        }
    }

    drop(records);

    if let Some(mut page) = page {
        for message in messages {
            page.add_message(message);
        }

        // Without -T this is best effort and only makes sense on the same system.
        let boot = match boot_time {
            Some(boot_time) => Some(boot_time.tv_sec()),
            None if source == "live" => util::system_boot_time().ok().map(|t| t.tv_sec()),
            None => None,
        };
        let meta = json!({
            "version": env!("CARGO_PKG_VERSION"),
            // The pages are shared with others so leave the directories out.
            "source": file_name(&source),
            "log": log.as_ref().map(|(name, _)| file_name(name)),
            "boot": boot,
            "wall": time,
            "written": trace_buf.written(),
        });
        let mut out = BufWriter::new(io::stdout().lock());
        page.write(&meta, &mut out)?;
        out.flush()?;
    } else {
        for message in messages {
            dump_message(message, boot_time);
        }
    }

    Ok(())
}

fn check_access() {
    if !Uid::current().is_root() {
        eprintln!("Error: debugfs access requires root permissions!");
        process::exit(1);
    }

    if let Err(err) = debugfs::mount() {
        eprintln!("Error: failed to mount debugfs: {err}");
        process::exit(1);
    }

    if let Err(err) = trace::mount() {
        eprintln!("Error: failed to mount tracefs: {err}");
        process::exit(1);
    }

    if !trace::supported() {
        eprintln!("Error: no tracing support detected");
        process::exit(1);
    }
}

fn main() -> io::Result<()> {
    let args = Args::parse();

    match args.command {
        Commands::Status => {
            check_access();
            if !trace::enabled() {
                println!("Thunderbolt/USB4 tracing: {}", color_tracing(false));
                process::exit(1);
            }
            println!("Thunderbolt/USB4 tracing: {}", color_tracing(true));
        }

        Commands::Enable { domain } => {
            check_access();
            if let Some(domain) = domain {
                trace::add_filter(&Address::Domain { domain })?;
            }
            trace::enable()?;
            println!("Thunderbolt/USB4 tracing: {}", color_tracing(true));
        }

        Commands::Disable => {
            check_access();
            trace::disable()?;
            println!("Thunderbolt/USB4 tracing: {}", color_tracing(false));
        }

        Commands::Dump {
            input,
            dmesg,
            no_dmesg,
            script,
            html,
            time,
            verbose,
        } => {
            if input.is_none() {
                check_access();
            }

            if verbose > 0 || (html && input.is_none()) {
                if trace::enabled() {
                    eprintln!(
                        "Note you should disable tracing to avoid this tool affecting the results"
                    );
                }
                if input.is_some() {
                    eprintln!(
                        "Note only basic register details are available unless the input already has them"
                    );
                }
            }

            if time && input.is_some() {
                eprintln!(
                    "Note you should run on the same system you took the trace to get accurate times"
                );
            }

            dump(input, dmesg, no_dmesg, script, html, time, verbose)?;
        }

        Commands::Clear => {
            check_access();
            trace::clear()?;
            println!("Thunderbolt/USB4 tracing: cleared");
        }
    }

    Ok(())
}
