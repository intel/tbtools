// Run port operations over the sideband of USB4 ports and retimers
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

use std::{
    io::{self, Error, ErrorKind},
    path::PathBuf,
    process,
    time::Duration,
};

use clap::Parser;
use csv::Writer;
use nix::unistd::Uid;

use tbtools::{
    Address, debugfs,
    operation::{self, Operation, Operations, Target},
    sideband::{self, Completion, Opcode, Sideband},
    util,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "Run port operations on USB4 ports and retimers", long_about = None)]
struct Args {
    /// Domain number
    #[arg(short, long, default_value_t = 0)]
    domain: u8,
    /// Route string of the device
    #[arg(value_parser = util::parse_route, short, long, required_unless_present = "list")]
    route: Option<u64>,
    /// Lane 0 adapter number of the USB4 port
    #[arg(
        short,
        long,
        required_unless_present = "list",
        value_parser = clap::value_parser!(u8).range(1..64)
    )]
    adapter: Option<u8>,
    /// Retimer index if running on retimer
    #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..=6))]
    index: Option<u8>,
    /// List known operations, or parameters of the given operation
    #[arg(short, long)]
    list: bool,
    /// Add vendor specific operations from JSON file
    #[arg(short = 'O', long, value_name = "FILE")]
    operations: Vec<PathBuf>,
    /// Only show what would be written to the hardware
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Timeout in ms
    #[arg(short, long)]
    timeout: Option<u64>,
    /// Output suitable for scripting
    #[arg(short = 'S', long)]
    script: bool,
    /// Name or opcode of the operation
    #[arg(required_unless_present = "list")]
    operation: Option<String>,
    /// Parameters of the operation in format name=value
    ///
    /// Any operation accepts also metadata=value and data=value,value... The values are names,
    /// decimal numbers, or hexadecimal numbers if they start with 0x.
    params: Vec<String>,
}

fn invalid_input(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn list_operations(operations: &Operations, args: &Args) -> io::Result<()> {
    let vendors = |o: &Operation| {
        o.vendor_ids()
            .iter()
            .map(|v| format!("{v:04x}"))
            .collect::<Vec<_>>()
            .join(" ")
    };

    if args.script {
        let mut writer = Writer::from_writer(io::stdout());
        writer.write_record(["name", "opcode", "target", "vendors"])?;
        for o in operations.all() {
            writer.write_record([
                o.name(),
                &o.opcode().to_string(),
                o.target().unwrap_or_default(),
                &vendors(o),
            ])?;
        }
        return writer.flush();
    }

    for o in operations.all() {
        let line = format!(
            "{} {:<24} {:<8} {}",
            o.opcode(),
            o.name(),
            o.target().unwrap_or_default(),
            vendors(o)
        );
        println!("{}", line.trim_end());
    }
    Ok(())
}

fn list_params(operations: &Operations, name: &str, args: &Args) -> io::Result<()> {
    let opcode = name.parse::<Opcode>().ok();
    let matches: Vec<_> = operations
        .all()
        .iter()
        .filter(|o| o.name().eq_ignore_ascii_case(name) || Some(o.opcode()) == opcode)
        .collect();

    if matches.is_empty() {
        return Err(invalid_input(format!("unknown operation {name}")));
    }

    let fields = matches.iter().flat_map(|o| o.metadata());

    if args.script {
        let mut writer = Writer::from_writer(io::stdout());
        writer.write_record(["name", "target", "required", "values"])?;
        for field in fields {
            let values: Vec<_> = field.values().into_iter().map(|(_, name)| name).collect();
            writer.write_record([
                field.key().as_str(),
                field.target().unwrap_or_default(),
                if field.is_required() { "true" } else { "false" },
                &values.join(" "),
            ])?;
        }
        return writer.flush();
    }

    for field in fields {
        print!("{}", field.key());
        if let Some(target) = field.target() {
            print!(" ({target} only)");
        }
        if field.is_required() {
            print!(" (required)");
        }
        println!();
        for (value, name) in field.values() {
            println!("  {value:>2} {name}");
        }
    }
    Ok(())
}

type Param = (String, String);

/// Splits `params` into raw metadata, raw data and the rest.
fn parse_params(params: &[String]) -> io::Result<(Option<u32>, Vec<u32>, Vec<Param>)> {
    let number = |s: &str| {
        operation::parse_number(s).ok_or_else(|| invalid_input(format!("invalid number {s}")))
    };
    let mut metadata = None;
    let mut data = Vec::new();
    let mut rest = Vec::new();

    for param in params {
        let (name, value) = param
            .split_once('=')
            .ok_or_else(|| invalid_input(format!("{param} is not in format name=value")))?;

        match name.to_ascii_lowercase().as_str() {
            "metadata" => metadata = Some(number(value)?),
            "data" => data = value.split(',').map(number).collect::<io::Result<_>>()?,
            _ => rest.push((name.to_string(), value.to_string())),
        }
    }

    Ok((metadata, data, rest))
}

fn hex(values: &[u32]) -> String {
    values
        .iter()
        .map(|v| format!("{v:#010x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn output(
    sideband: &Sideband,
    operation: Option<&Operation>,
    name: &str,
    target: Target,
    args: &Args,
) -> io::Result<()> {
    let register = |offset| {
        sideband
            .register_by_offset(offset)
            .ok_or_else(|| Error::other("completion is not accessible"))
    };
    let metadata = register(sideband::METADATA)?;
    let data = register(sideband::DATA)?;

    // Column, name and value.
    let values: Vec<(String, String, String)> = match operation {
        Some(operation) if operation.is_completion_known() => operation
            .completion(target, metadata.bytes(), data.bytes())
            .into_iter()
            .map(|(field, value)| {
                let text = match field.value_name(value) {
                    Some(name) if !args.script => format!("{value} ({name})"),
                    _ => value.to_string(),
                };
                (field.column(), field.name().to_string(), text)
            })
            .collect(),
        _ => [("metadata", "Metadata", metadata), ("data", "Data", data)]
            .into_iter()
            .map(|(column, name, reg)| (column.into(), name.into(), hex(&reg.dwords())))
            .collect(),
    };

    if args.script {
        let mut header: Vec<_> = ["domain", "route", "adapter", "index", "operation"]
            .map(String::from)
            .into();
        let mut record = vec![
            args.domain.to_string(),
            args.route.map(|r| format!("{r:x}")).unwrap_or_default(),
            args.adapter.map(|a| a.to_string()).unwrap_or_default(),
            args.index.map(|i| i.to_string()).unwrap_or_default(),
            name.to_string(),
        ];

        for (column, _, value) in values {
            header.push(column);
            record.push(value);
        }

        let mut writer = Writer::from_writer(io::stdout());
        writer.write_record(header)?;
        writer.write_record(record)?;
        return writer.flush();
    }

    for (_, name, value) in values {
        println!("{name}: {value}");
    }
    Ok(())
}

fn run(
    operations: &Operations,
    route: u64,
    adapter: u8,
    name: &str,
    args: &Args,
) -> io::Result<()> {
    let (address, target) = match args.index {
        Some(index) => (
            Address::Retimer {
                domain: args.domain,
                route,
                adapter,
                index,
            },
            Target::Retimer,
        ),
        None => (
            Address::Adapter {
                domain: args.domain,
                route,
                adapter,
            },
            Target::Port(adapter),
        ),
    };

    let mut sideband = Sideband::new(&address)?;
    let vendor = sideband
        .find("Vendor ID")
        .map(|r| r.dwords()[0] as u16)
        .unwrap_or_default();
    let operation = operations.find(name, target, vendor)?;
    let (metadata, data, params) = parse_params(&args.params)?;

    let (opcode, metadata) = match operation {
        Some(operation) => (
            operation.opcode(),
            operation.encode(target, metadata, &params)?,
        ),
        None => {
            let opcode: Opcode = name
                .parse()
                .map_err(|_| invalid_input(format!("unknown operation {name}")))?;

            if let Some((param, _)) = params.first() {
                return Err(invalid_input(format!(
                    "{opcode} is not known, use metadata and data instead of {param}"
                )));
            }
            if !opcode.is_vendor_specific() {
                eprintln!("Warning: opcode {opcode} is reserved in the USB4 spec!");
            }

            (opcode, metadata.unwrap_or(0))
        }
    };

    if args.dry_run {
        println!("Opcode: {:#010x} ({opcode})", opcode.0);
        println!("Metadata: {metadata:#010x}");
        println!(
            "Data: {}",
            if data.is_empty() {
                "0".into()
            } else {
                hex(&data)
            }
        );
        return Ok(());
    }

    if !sideband.is_writable() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "sideband registers are not writeable, is CONFIG_USB4_DEBUGFS_WRITE=y set?",
        ));
    }

    let timeout = args
        .timeout
        .map(Duration::from_millis)
        .or(operation.and_then(|o| o.timeout()))
        .unwrap_or(DEFAULT_TIMEOUT);
    let opcode_name = opcode.to_string();
    let name = operation.map_or(opcode_name.as_str(), |o| o.name());

    match sideband.run(opcode, metadata, &data, timeout)? {
        Completion::Success => output(&sideband, operation, name, target, args),
        Completion::Failed => Err(Error::other(format!("{name} failed"))),
        Completion::NotSupported => Err(Error::other(format!("{name} is not supported"))),
    }
}

fn tbsb(args: &Args) -> io::Result<()> {
    let mut operations = Operations::new()?;

    for path in &args.operations {
        operations.add_file(path)?;
    }

    if args.list {
        return match &args.operation {
            Some(name) => list_params(&operations, name, args),
            None => list_operations(&operations, args),
        };
    }

    // These are always there without --list.
    let (Some(route), Some(adapter), Some(name)) = (args.route, args.adapter, &args.operation)
    else {
        return Err(invalid_input(String::from("missing parameters")));
    };

    if !Uid::current().is_root() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "debugfs access requires root permissions",
        ));
    }
    debugfs::mount()?;

    run(&operations, route, adapter, name, args)
}

fn main() {
    if let Err(err) = tbsb(&Args::parse()) {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}
