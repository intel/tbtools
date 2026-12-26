// Thunderbolt/USB4 live device manager
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::{self, Parser};
use nix::unistd::Uid;
use std::{path::PathBuf, process};
use tbtools::{debugfs, state::State};

mod app;
mod theme;
mod views;

#[derive(Parser, Debug)]
#[command(version)]
#[command(about = "Live Thunderbolt/USB4 device manager", long_about = None)]
struct Args {
    /// View file saved with tbdump --export or this tool instead of this system
    #[arg(short = 'I', long, value_name = "FILE")]
    input: Option<PathBuf>,
    /// Colors to use. The default is dark except on basic terminals like the Linux console
    #[arg(short, long)]
    theme: Option<theme::Look>,
}

fn main() {
    let args = Args::parse();

    if let Some(input) = &args.input {
        match State::read(input) {
            Ok(state) => app::set_saved(input, state),
            Err(err) => {
                eprintln!("Error: failed to read {}: {err}", input.display());
                process::exit(1);
            }
        }
    } else {
        if !Uid::current().is_root() {
            eprintln!("Error: debugfs access requires root permissions");
            process::exit(1);
        }

        if let Err(err) = debugfs::mount() {
            eprintln!("Error: failed to mount debugfs: {err}");
            process::exit(1);
        }
    }

    theme::init(args.theme);
    app::run();
}
