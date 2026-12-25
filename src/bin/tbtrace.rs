// Trace the control traffic of the Thunderbolt/USB4 bus.
//
// Copyright (C) 2024, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::{self, Parser, Subcommand};
use csv::Writer;
use nix::{sys::time::TimeVal, unistd::Uid};
use nu_ansi_term::Color::{Cyan, Green, Purple, Red, White, Yellow};
use std::{
    io::{self, BufWriter, IsTerminal, Write},
    path::Path,
    process,
};
use tbtools::{
    Address, Device, Kind, Pdf,
    debugfs::{self, BitFields, Name},
    kmsg,
    operation::Operations,
    trace::{
        self, HtmlInfo, HtmlPage, RouterOperation, RouterOperationDecoder,
        RouterOperationDescription, SidebandAccess, SidebandDecoder, SidebandDescription,
    },
    util,
};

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
        /// Only sideband register accesses and port operations
        ///
        /// Use -v to show the fields too, and -vv to include also the reads that only wait for a
        /// port operation to complete.
        #[arg(short, long, group = "output", conflicts_with_all = ["dmesg", "no_dmesg"])]
        sideband: bool,
        /// Only router operations
        ///
        /// Use -v to show also the results of the operations.
        #[arg(long, group = "output", conflicts_with_all = ["dmesg", "no_dmesg"])]
        router_operations: bool,
        /// Timestamp as system wall clock time instead of seconds from boot
        #[arg(short = 'T', long)]
        time: bool,
        /// Verbose output. Use -vvv to show also the sideband accesses and router operations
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

fn color_error(s: &str) -> String {
    if io::stdout().is_terminal() {
        Red.paint(s).to_string()
    } else {
        s.to_string()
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
            record.push(
                trace::adapter_type(entry, device, registers, adapter_num).unwrap_or_default(),
            );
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
            if let Some(adapter_type) = trace::adapter_type(entry, device, registers, adapter_num) {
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
                    trace::register_info(entry, device, registers, i, data_address - 1, d)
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
                    trace::register_info(entry, device, registers, i, data_address - 1, f.value())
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

fn dump_sideband_description(description: &SidebandDescription) {
    if let Some(target) = &description.target {
        print!("{target} ");
    }
    print!(
        "{} ",
        if description.is_write {
            "Write"
        } else {
            "Read"
        }
    );
    print!("{}", color_function(&description.register));
    if let Some(value) = &description.value {
        print!(" {value}");
    }
    if let Some(operation) = &description.operation {
        print!(" → {}", color_field_value_name(operation));
    }
    if let Some(result) = &description.result {
        if description.is_problem {
            print!(" {}", color_error(result));
        } else {
            print!(" {result}");
        }
    }
    println!();
}

// This keeps what is decoded separate from the packet contents, also when the output is parsed.
const PACKET_PREFIX: &str = "               |";

fn dump_field(
    prefix: &str,
    bits: Option<(u8, u8)>,
    name: &str,
    value: &str,
    value_name: Option<&str>,
) {
    let bits = bits
        .map(|(start, end)| format!("[{start:>02}:{end:>02}] "))
        .unwrap_or_default();
    let value_name = value_name
        .map(|name| format!(" → {}", color_field_value_name(name)))
        .unwrap_or_default();
    println!(
        "{prefix:17}{bits}{} {name}{value_name}",
        color_field_value(value)
    );
}

fn dump_sideband_fields(description: &SidebandDescription, prefix: &str) {
    for field in &description.fields {
        dump_field(
            prefix,
            field.bits,
            &field.name,
            &field.format_value(),
            field.value_name.as_deref(),
        );
    }
}

fn dump_sideband(
    access: &SidebandAccess,
    operations: &Operations,
    boot_time: Option<TimeVal>,
    verbose: u8,
) {
    if access.is_poll() && verbose < 2 {
        return;
    }

    let ts = timestamp(access.timestamp(), boot_time);
    let description = access.describe(operations);

    print!("[{:5}.{:06}] ", ts.tv_sec(), ts.tv_usec());
    print!("Domain {} ", access.domain_index());
    print!("Route {:x} ", access.route());
    print!("Adapter {} ", access.adapter_num());
    dump_sideband_description(&description);
    if verbose > 0 {
        dump_sideband_fields(&description, "");
    }
}

/// Shows the access as part of the control packets.
fn dump_packet_sideband(access: &SidebandAccess, operations: &Operations) {
    let description = access.describe(operations);

    print!("{PACKET_PREFIX} {} ", color_function("Sideband"));
    dump_sideband_description(&description);
    dump_sideband_fields(&description, PACKET_PREFIX);
}

fn dump_router_operation_description(
    description: &RouterOperationDescription,
    fields: bool,
    prefix: &str,
) {
    print!("{} ", color_function(&description.operation));
    if !description.parameters.is_empty() {
        print!("{} ", description.format_parameters());
    }
    if description.is_problem {
        println!("→ {}", color_error(&description.result));
    } else {
        println!("→ {}", description.result);
    }
    if fields {
        for field in &description.fields {
            dump_field(
                prefix,
                None,
                &field.name,
                &field.value,
                field.value_name.as_deref(),
            );
        }
    }
}

fn dump_router_operation(operation: &RouterOperation, boot_time: Option<TimeVal>, verbose: u8) {
    let ts = timestamp(operation.started(), boot_time);

    print!("[{:5}.{:06}] ", ts.tv_sec(), ts.tv_usec());
    print!("Domain {} ", operation.domain_index());
    print!("Route {:x} ", operation.route());
    dump_router_operation_description(&operation.describe(), verbose > 0, "");
}

/// Shows the operation as part of the control packets.
fn dump_packet_router_operation(operation: &RouterOperation) {
    print!("{PACKET_PREFIX} {} ", color_function("Router Operation"));
    dump_router_operation_description(&operation.describe(), true, PACKET_PREFIX);
}

fn dump_message(message: &kmsg::Message, boot_time: Option<TimeVal>) {
    let ts = timestamp(message.timestamp(), boot_time);

    println!("[{:5}.{:06}] {}", ts.tv_sec(), ts.tv_usec(), message.text());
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

#[allow(clippy::too_many_arguments)]
fn dump(
    input: Option<String>,
    dmesg: Option<String>,
    no_dmesg: bool,
    script: bool,
    html: bool,
    sideband: bool,
    router_operations: bool,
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
        if verbose > 0 || html || sideband || router_operations {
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
    let only_decoded = sideband || router_operations;
    let show_packets = !only_decoded && !script && !html;
    let mut decoder = (sideband || (show_packets && verbose > 2))
        .then(|| Operations::new().map(|operations| (SidebandDecoder::default(), operations)))
        .transpose()?;
    let mut operation_decoder =
        (router_operations || (show_packets && verbose > 2)).then(RouterOperationDecoder::default);
    let mut packet_index = 0;
    let mut line = 0;

    for record in trace::skip_duplicates(trace_buf.records()) {
        if let Some(ref mut page) = page {
            page.add(&record, &mut devices)?;
            continue;
        }

        while let Some(message) =
            messages.next_if(|message| message.timestamp() <= record.timestamp())
        {
            dump_message(message, boot_time);
        }

        let entry = match record {
            trace::Record::Control(entry) => entry,
            trace::Record::Other(_) => continue,
            trace::Record::Log(message) => {
                if writer.is_none() && !only_decoded {
                    dump_message(&message, boot_time);
                }
                continue;
            }
        };

        registers.update(&entry);

        let device = trace::find_device(&mut devices, &entry)?;

        let mut accesses = Vec::new();
        if let Some((decoder, operations)) = &mut decoder {
            accesses = decoder.update(&entry, device, &registers);
            // Starting a new one means that the previous one did not complete.
            if sideband || entry.pdf() == Pdf::WriteRequest {
                for access in accesses.drain(..) {
                    if sideband {
                        dump_sideband(&access, operations, boot_time, verbose);
                    } else {
                        dump_packet_sideband(&access, operations);
                    }
                }
            }
            if sideband {
                continue;
            }
        }

        let mut operations = Vec::new();
        if let Some(decoder) = &mut operation_decoder {
            operations = decoder.update(&entry, device, &registers);
            // Some of these are known to have ended only when the next packet is something else.
            operations.retain(|operation| {
                if router_operations {
                    dump_router_operation(operation, boot_time, verbose);
                } else if operation.packets().last() != Some(&packet_index) {
                    dump_packet_router_operation(operation);
                } else {
                    return true;
                }
                false
            });
            packet_index += 1;
            if router_operations {
                continue;
            }
        }

        if let Some(packet) = entry.packet() {
            if let Some(ref mut writer) = writer {
                let mut header: Vec<String> = vec![line.to_string()];
                // Header part is always the same.
                dump_header(
                    &entry,
                    &packet,
                    Some(&mut header),
                    device,
                    &registers,
                    boot_time,
                );
                dump_script_packet(
                    &entry, &packet, &header, writer, verbose, device, &registers,
                )?;
                line += 1;
            } else {
                dump_header(&entry, &packet, None, device, &registers, boot_time);
                dump_packet(&entry, &packet, verbose, device, &registers);
                if let Some((_, operations)) = &decoder {
                    for access in &accesses {
                        dump_packet_sideband(access, operations);
                    }
                }
                operations.iter().for_each(dump_packet_router_operation);
            }
        }
    }

    if let Some((decoder, operations)) = decoder {
        for access in decoder.finish() {
            if sideband {
                dump_sideband(&access, &operations, boot_time, verbose);
            } else {
                dump_packet_sideband(&access, &operations);
            }
        }
    }

    for operation in operation_decoder.into_iter().flat_map(|d| d.finish()) {
        if router_operations {
            dump_router_operation(&operation, boot_time, verbose);
        } else {
            dump_packet_router_operation(&operation);
        }
    }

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
        let info = HtmlInfo {
            source: &source,
            log: log.as_ref().map(|(name, _)| name.as_str()),
            boot,
            wall: time,
            written: trace_buf.written(),
        };
        let mut out = BufWriter::new(io::stdout().lock());
        page.write(&info, &mut out)?;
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
            sideband,
            router_operations,
            time,
            verbose,
        } => {
            if input.is_none() {
                check_access();
            }

            if verbose > 0 || ((html || sideband || router_operations) && input.is_none()) {
                if trace::enabled() {
                    eprintln!(
                        "Note you should disable tracing to avoid this tool affecting the results"
                    );
                }
                if input.is_some() && !sideband && !router_operations {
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

            dump(
                input,
                dmesg,
                no_dmesg,
                script,
                html,
                sideband,
                router_operations,
                time,
                verbose,
            )?;
        }

        Commands::Clear => {
            check_access();
            trace::clear()?;
            println!("Thunderbolt/USB4 tracing: cleared");
        }
    }

    Ok(())
}
