// Trace the control traffic of the Thunderbolt/USB4 bus.
//
// Copyright (C) 2024, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::{self, Parser, Subcommand};
use csv::Writer;
use nix::{sys::time::TimeVal, unistd::Uid};
use nu_ansi_term::Color::{Green, White};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, IsTerminal, Read, Write},
    path::Path,
    process,
};
use tbtools::{
    Address, Device, Kind,
    debugfs::{self, Name},
    kmsg,
    operation::Operations,
    state::State,
    trace::{
        self, Buffer, HtmlInfo, HtmlPage, RouterOperationDecoder, SidebandDecoder, TextWriter,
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
        /// Trace DMA rings too. Busy rings fill the trace buffer quickly
        #[arg(short, long)]
        ring: bool,
        /// Trace only DMA rings with this HopID
        #[arg(long, requires = "ring")]
        hop: Option<u16>,
        /// Enable also debug messages of the driver in the kernel log
        #[arg(long)]
        dyndbg: bool,
    },
    /// Disables tracing
    Disable {
        /// Disable also debug messages of the driver in the kernel log
        #[arg(long)]
        dyndbg: bool,
    },
    /// Dumps the current tracing buffer
    Dump {
        /// Trace input file if not reading through tracefs. Can also be text output of this tool, or
        /// file saved with tbdump --export --trace
        #[arg(short, long)]
        input: Option<String>,
        /// Merge kernel log from this file (output of dmesg) with the trace
        #[arg(short = 'k', long, conflicts_with = "script")]
        dmesg: Option<String>,
        /// Do not include kernel log of the running system, or the saved one, in the HTML output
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

fn color_tracing(enabled: bool) -> String {
    let s = if enabled { "Enabled" } else { "Disabled" };

    if io::stdout().is_terminal() {
        let c = if enabled { Green } else { White };
        c.paint(s).to_string()
    } else {
        s.to_string()
    }
}

fn enable_dyndbg(enable: bool) {
    if let Err(err) = kmsg::enable_debug(enable) {
        eprintln!("Error: failed to change debug messages: {err}");
        process::exit(1);
    }
    println!("Thunderbolt/USB4 debug messages: {}", color_tracing(enable));
}

fn dump_script_header(
    line: usize,
    entry: &trace::Entry,
    packet: &trace::ControlPacket,
    device: Option<&Device>,
    registers: &trace::Registers,
    boot_time: Option<TimeVal>,
) -> Vec<String> {
    let format_time = |ts: TimeVal| format!("{}.{:06}", ts.tv_sec(), ts.tv_usec());
    let adapter_num = packet.adapter_num();

    vec![
        line.to_string(),
        format_time(*entry.timestamp()),
        boot_time
            .map(|boot_time| format_time(boot_time + *entry.timestamp()))
            .unwrap_or_default(),
        entry.function().to_string(),
        entry.dropped().to_string(),
        entry.pdf().to_string(),
        entry.cs().map(|cs| cs.to_string()).unwrap_or_default(),
        entry.domain_index().to_string(),
        format!("{:x}", entry.route()),
        adapter_num.map(|num| num.to_string()).unwrap_or_default(),
        adapter_num
            .and_then(|num| trace::adapter_type(entry, device, registers, num))
            .unwrap_or_default(),
    ]
}

fn dump_script_name(record: &mut Vec<String>, name: &dyn Name) {
    record.push(name.name().unwrap_or_default().to_string());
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
                    dump_script_name(&mut record, &register);
                } else {
                    dump_script_name(&mut record, f);
                }
            } else {
                dump_script_name(&mut record, f);
            }
        } else {
            record.push(String::new());
        }

        writer.write_record(record)?;
    }

    Ok(())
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

/// What the trace is read from.
enum Input {
    Trace(Box<dyn Read>),
    State(Box<State>),
}

fn open_input(path: &str) -> io::Result<Input> {
    let mut reader = BufReader::new(File::open(path)?);

    // Trace never starts with this.
    if reader.fill_buf()?.first() == Some(&b'{') {
        let mut contents = String::new();
        reader.read_to_string(&mut contents)?;
        return Ok(Input::State(Box::new(State::parse(&contents)?)));
    }

    Ok(Input::Trace(Box::new(reader)))
}

fn is_router(device: &Device) -> bool {
    device.kind() == Kind::Router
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
    let source = input.clone().unwrap_or_else(|| "live".to_string());
    // Read this first because reading the registers below can add more messages.
    let mut log = read_dmesg(dmesg.as_deref(), html && input.is_none() && !no_dmesg)?;

    let input = input.map(|input| {
        open_input(&input).unwrap_or_else(|e| {
            eprintln!("Error: failed open trace input file: {e}");
            process::exit(1);
        })
    });
    let mut saved_boot_time = None;

    let reader: Box<dyn Read> = match input {
        Some(Input::Trace(reader)) => {
            if verbose > 0 && !sideband && !router_operations {
                eprintln!(
                    "Note only basic register details are available unless the input already has them"
                );
            }
            if time {
                eprintln!(
                    "Note you should run on the same system you took the trace to get accurate times"
                );
            }
            reader
        }

        Some(Input::State(state)) => {
            let Some(trace) = state.trace_text().map(String::from) else {
                eprintln!("Error: trace is not part of the saved state");
                process::exit(1);
            };
            saved_boot_time = state.boot_time().map(|seconds| TimeVal::new(seconds, 0));
            if time && saved_boot_time.is_none() {
                eprintln!("Error: boot time is not part of the saved state");
                process::exit(1);
            }
            if log.is_none()
                && html
                && !no_dmesg
                && let Some(messages) = state.dmesg()
            {
                log = Some((source.clone(), messages.to_vec()));
            }
            devices.extend(state.into_devices().into_iter().filter(is_router));
            Box::new(io::Cursor::new(trace))
        }

        None => {
            let reader = trace::live_reader()?;
            if verbose > 0 || html || sideband || router_operations {
                devices.extend(tbtools::find_devices(None)?.into_iter().filter(is_router));
            }
            Box::new(reader)
        }
    };
    let mut trace_buf = Buffer::from_reader(reader);

    let boot_time = if time {
        match saved_boot_time {
            Some(boot_time) => Some(boot_time),
            None => Some(util::system_boot_time()?),
        }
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
    let stdout = io::stdout();
    let mut text = TextWriter::new(BufWriter::new(stdout.lock()), verbose)?
        .colors(stdout.is_terminal())
        .boot_time(boot_time);
    let mut sideband_decoder = sideband
        .then(|| Operations::new().map(|operations| (SidebandDecoder::default(), operations)))
        .transpose()?;
    let mut router_decoder = router_operations.then(RouterOperationDecoder::default);
    let mut line = 0;
    let mut is_empty = true;

    for record in trace::skip_duplicates(trace_buf.records()) {
        is_empty = false;

        if let Some(ref mut page) = page {
            page.add(&record, &mut devices)?;
            continue;
        }

        while let Some(message) =
            messages.next_if(|message| message.timestamp() <= record.timestamp())
        {
            text.add_message(message)?;
        }

        if !script && !sideband && !router_operations {
            text.add(&record, &mut devices)?;
            continue;
        }

        let trace::Record::Control(entry) = record else {
            continue;
        };

        registers.update(&entry);

        let device = trace::find_device(&mut devices, &entry)?;

        if let Some((decoder, operations)) = &mut sideband_decoder {
            for access in decoder.update(&entry, device, &registers) {
                if !access.is_poll() || verbose > 1 {
                    text.add_sideband(&access, operations)?;
                }
            }
        } else if let Some(decoder) = &mut router_decoder {
            for operation in decoder.update(&entry, device, &registers) {
                text.add_router_operation(&operation)?;
            }
        } else if let Some(ref mut writer) = writer
            && let Some(packet) = entry.packet()
        {
            // Header part is always the same.
            let header = dump_script_header(line, &entry, &packet, device, &registers, boot_time);
            dump_script_packet(
                &entry, &packet, &header, writer, verbose, device, &registers,
            )?;
            line += 1;
        }
    }

    if let Some((decoder, operations)) = sideband_decoder {
        for access in decoder.finish() {
            if !access.is_poll() || verbose > 1 {
                text.add_sideband(&access, &operations)?;
            }
        }
    }

    for operation in router_decoder.into_iter().flat_map(|d| d.finish()) {
        text.add_router_operation(&operation)?;
    }

    if let Some(mut page) = page {
        for message in messages {
            page.add_message(message);
        }

        // Without -T this is best effort and only makes sense on the same system.
        let boot = match boot_time.or(saved_boot_time) {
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
        text.finish()?;
        for message in messages {
            text.add_message(message)?;
        }
        text.finish()?;
    }

    if is_empty {
        eprintln!("Note the trace is empty, use 'tbtrace enable' to enable tracing first");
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
            let enabled = trace::enabled();
            println!("Thunderbolt/USB4 tracing: {}", color_tracing(enabled));
            if let Ok(enabled) = kmsg::debug_enabled() {
                println!(
                    "Thunderbolt/USB4 debug messages: {}",
                    color_tracing(enabled)
                );
            }
            if !enabled {
                process::exit(1);
            }
        }

        Commands::Enable {
            domain,
            ring,
            hop,
            dyndbg,
        } => {
            check_access();
            if ring && !trace::ring_supported() {
                eprintln!("Error: the driver does not support tracing DMA rings");
                process::exit(1);
            }
            if dyndbg {
                enable_dyndbg(true);
            }
            // Do not leave filters from the previous run behind.
            trace::clear_filters()?;
            if let Some(domain) = domain {
                trace::add_filter(&Address::Domain { domain })?;
            }
            if let Some(hop) = hop {
                trace::add_ring_filter(domain, hop)?;
            }
            trace::enable()?;
            if trace::ring_supported() {
                trace::enable_ring(ring)?;
            }
            println!("Thunderbolt/USB4 tracing: {}", color_tracing(true));
        }

        Commands::Disable { dyndbg } => {
            check_access();
            trace::disable()?;
            println!("Thunderbolt/USB4 tracing: {}", color_tracing(false));
            if dyndbg {
                enable_dyndbg(false);
            }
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

            if (verbose > 0 || ((html || sideband || router_operations) && input.is_none()))
                && trace::enabled()
            {
                eprintln!(
                    "Note you should disable tracing to avoid this tool affecting the results"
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
