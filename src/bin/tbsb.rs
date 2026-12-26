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
    operation::{self, Operation, Operations, Params, Request, Response, Target},
    sideband::{Opcode, Sideband},
    util,
};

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
    /// Return the port back to normal when all the operations are done
    #[arg(long, conflicts_with_all = ["list", "index", "dry_run", "operation"])]
    release: bool,
    /// Name or opcode of the operation
    #[arg(required_unless_present_any = ["list", "release"])]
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

fn parse_params(params: &[String]) -> io::Result<Params> {
    let number = |s: &str| {
        operation::parse_number(s).ok_or_else(|| invalid_input(format!("invalid number {s}")))
    };
    let mut parsed = Params::default();

    for param in params {
        let (name, value) = param
            .split_once('=')
            .ok_or_else(|| invalid_input(format!("{param} is not in format name=value")))?;

        match name.to_ascii_lowercase().as_str() {
            "metadata" => parsed.metadata = Some(number(value)?),
            "data" => parsed.data = value.split(',').map(number).collect::<io::Result<_>>()?,
            _ => parsed.fields.push((name.to_string(), value.to_string())),
        }
    }

    Ok(parsed)
}

fn hex(values: &[u32]) -> String {
    values
        .iter()
        .map(|v| format!("{v:#010x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn output(request: &Request, response: Response, args: &Args) -> io::Result<()> {
    // Column, name and value.
    let values: Vec<(String, String, String)> = match request.operation() {
        Some(operation) if operation.is_completion_known() => response
            .fields
            .into_iter()
            .map(|(field, value)| {
                let text = match field.value_name(value) {
                    Some(name) if !args.script => format!("{value} ({name})"),
                    _ => value.to_string(),
                };
                (field.column(), field.name().to_string(), text)
            })
            .collect(),
        _ => [
            ("metadata", "Metadata", vec![response.metadata]),
            ("data", "Data", response.data),
        ]
        .into_iter()
        .map(|(column, name, values)| (column.into(), name.into(), hex(&values)))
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
            request.name(),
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
    let mut request = operations.prepare(name, &sideband, target, parse_params(&args.params)?)?;

    if let Some(problem) = request.problem() {
        eprintln!("Warning: {problem}!");
    }
    if let Some(timeout) = args.timeout {
        request.set_timeout(Duration::from_millis(timeout));
    }

    if args.dry_run {
        let opcode = request.opcode();
        println!("Opcode: {:#010x} ({opcode})", opcode.0);
        println!("Metadata: {:#010x}", request.metadata());
        println!(
            "Data: {}",
            if request.data().is_empty() {
                "0".into()
            } else {
                hex(request.data())
            }
        );
        return Ok(());
    }

    let reserve = request.needs_reserve(&sideband);
    if reserve {
        eprintln!("Reserving port {adapter}, run with --release when done");
    }
    let result = request.run(&mut sideband);
    if result.is_err() && reserve && sideband.is_managed() == Some(true) {
        eprintln!("Released port {adapter}");
    }
    output(&request, result?, args)
}

fn release(route: u64, adapter: u8, args: &Args) -> io::Result<()> {
    let sideband = Sideband::new(&Address::Adapter {
        domain: args.domain,
        route,
        adapter,
    })?;

    match sideband.is_managed() {
        Some(true) => Ok(()),
        Some(false) => sideband.set_managed(true),
        None => Err(Error::new(
            ErrorKind::Unsupported,
            "the kernel does not support reserving this port",
        )),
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
    let (Some(route), Some(adapter)) = (args.route, args.adapter) else {
        return Err(invalid_input(String::from("missing parameters")));
    };

    if !Uid::current().is_root() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "debugfs access requires root permissions",
        ));
    }
    debugfs::mount()?;

    match &args.operation {
        Some(name) => run(&operations, route, adapter, name, args),
        // Only possible with --release.
        None => release(route, adapter, args),
    }
}

fn main() {
    if let Err(err) = tbsb(&Args::parse()) {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}
