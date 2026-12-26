// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Read kernel log messages.
//!
//! The messages can come from the running kernel or from a file that holds output of `dmesg`. The
//! timestamps are comparable with the ones in the [trace](crate::trace) buffer.
//!
//! This also allows enabling debug messages of the driver with [`enable_debug()`].

use nix::{
    libc,
    sys::time::{TimeVal, time_t},
};
use regex::Regex;
use std::{
    fs::{self, OpenOptions},
    io::{Error, ErrorKind, Read, Result, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::LazyLock,
};

const DEV_KMSG: &str = "/dev/kmsg";
// This is available without debugfs too.
const DYNAMIC_DEBUG_CONTROL: &str = "/proc/dynamic_debug/control";
// Same as PRINTK_MESSAGE_MAX in the kernel. Reads with smaller buffer than the record fail.
const KMSG_RECORD_MAX: usize = 8192;

/// Single kernel log message.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    timestamp: TimeVal,
    level: Option<u8>,
    text: String,
}

impl Message {
    /// Timestamp of the message.
    pub fn timestamp(&self) -> &TimeVal {
        &self.timestamp
    }

    /// Log level from `0` (emergency) to `7` (debug) if known.
    ///
    /// Plain `dmesg` output does not include this, `dmesg -r` and `dmesg -x` do.
    pub fn level(&self) -> Option<u8> {
        self.level
    }

    /// The message itself. This can have multiple lines.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Formats the message the same way as `dmesg -r`.
    pub(crate) fn format(&self) -> String {
        let level = self.level.map_or(String::new(), |l| format!("<{l}>"));
        let (secs, usecs) = (self.timestamp.tv_sec(), self.timestamp.tv_usec());
        format!("{level}[{secs:5}.{usecs:06}] {}", self.text)
    }

    fn parse_level(name: &str) -> Option<u8> {
        let level = match name {
            "emerg" => 0,
            "alert" => 1,
            "crit" => 2,
            "err" => 3,
            "warn" => 4,
            "notice" => 5,
            "info" => 6,
            "debug" => 7,
            _ => return None,
        };
        Some(level)
    }

    pub(crate) fn append(&mut self, line: &str) {
        self.text.push('\n');
        self.text.push_str(line);
    }

    pub(crate) fn parse_line(line: &str) -> Option<Self> {
        static RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:<(\d+)>|\w+\s*:(\w+)\s*:\s*)?\[\s*(\d+)\.(\d{6})\] ?(.*)$").unwrap()
        });
        let caps = RE.captures(line)?;
        let level = if let Some(prio) = caps.get(1) {
            // Lowest 3 bits are the level, the rest is facility.
            prio.as_str().parse::<u32>().ok().map(|p| (p & 7) as u8)
        } else {
            caps.get(2).and_then(|l| Self::parse_level(l.as_str()))
        };

        Some(Self {
            timestamp: TimeVal::new(caps[3].parse().ok()?, caps[4].parse().ok()?),
            level,
            text: caps[5].to_string(),
        })
    }

    fn parse_record(record: &str) -> Option<Self> {
        let (header, text) = record.split_once(';')?;
        let mut header = header.split(',');
        let prio = header.next()?.parse::<u32>().ok()?;
        let usecs = header.nth(1)?.parse::<i64>().ok()?;
        // The lines following the message are the device properties.
        let text = text.lines().next().unwrap_or("");

        Some(Self {
            timestamp: TimeVal::new((usecs / 1_000_000) as time_t, (usecs % 1_000_000) as _),
            level: Some((prio & 7) as u8),
            text: unescape(text),
        })
    }
}

/// Non-printable characters are escaped as `\xNN` in the records.
fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i..].starts_with(b"\\x")
            && let Some(hex) = s.get(i + 2..i + 4)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse(log: &str) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();

    for line in log.lines() {
        if let Some(message) = Message::parse_line(line) {
            messages.push(message);
        } else if let Some(last) = messages.last_mut() {
            last.append(line);
        }
    }

    messages
}

/// Reads kernel log messages from file containing `dmesg` output.
///
/// The timestamps must be seconds from boot which is the default format of `dmesg`.
pub fn read(path: &Path) -> Result<Vec<Message>> {
    Ok(parse(&String::from_utf8_lossy(&fs::read(path)?)))
}

/// Reads kernel log messages of the running kernel. User must be `root`.
pub fn live() -> Result<Vec<Message>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(DEV_KMSG)?;
    let mut buf = [0; KMSG_RECORD_MAX];
    let mut messages = Vec::new();

    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(len) => {
                if let Some(message) = Message::parse_record(&String::from_utf8_lossy(&buf[..len]))
                {
                    messages.push(message);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            // The record got overwritten, next read continues from the oldest available.
            Err(err) if err.raw_os_error() == Some(libc::EPIPE) => continue,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    Ok(messages)
}

/// Returns `true` if any of the driver debug messages is enabled in the contents of the control
/// file, and `None` if the driver does not have any.
fn parse_debug_enabled(control: &str) -> Option<bool> {
    // Each line is in format: file:line [module]function =flags "format".
    let mut flags = control
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once(" [thunderbolt]")?;
            rest.split_whitespace().nth(1)?.strip_prefix('=')
        })
        .peekable();

    flags.peek()?;
    Some(flags.any(|flags| flags.contains('p')))
}

/// Returns `true` if debug messages of the Thunderbolt/USB4 driver are enabled.
///
/// Fails with [`ErrorKind::Unsupported`] if the driver is not loaded or the kernel does not have
/// `CONFIG_DYNAMIC_DEBUG=y`. User must be `root`.
pub fn debug_enabled() -> Result<bool> {
    let control = match fs::read(DYNAMIC_DEBUG_CONTROL) {
        Ok(control) => control,
        Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err),
    };

    parse_debug_enabled(&String::from_utf8_lossy(&control)).ok_or_else(|| {
        Error::new(
            ErrorKind::Unsupported,
            "the driver does not support dynamic debug",
        )
    })
}

/// Enables or disables debug messages of the Thunderbolt/USB4 driver.
///
/// Fails in the same way as [`debug_enabled()`].
pub fn enable_debug(enable: bool) -> Result<()> {
    // The kernel does not fail if nothing matches.
    debug_enabled()?;

    // Only change whether they are printed and leave the other flags as is.
    let query = format!("module thunderbolt {}p\n", if enable { '+' } else { '-' });
    OpenOptions::new()
        .write(true)
        .open(DYNAMIC_DEBUG_CONTROL)?
        .write_all(query.as_bytes())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parse_dmesg() {
        let messages = parse(
            "garbage\n\
             [    0.000000] Linux version\n\
             [  340.763405] thunderbolt 0000:00:0d.2: first\n\
             second\n\
             <4>[  341.000001] warning\n\
             kern  :err   : [  342.000002] error\n\
             [12345.678901][  T123] caller\n",
        );
        assert_eq!(messages.len(), 5);
        assert_eq!(*messages[0].timestamp(), TimeVal::new(0, 0));
        assert_eq!(messages[0].level(), None);
        assert_eq!(*messages[1].timestamp(), TimeVal::new(340, 763405));
        assert_eq!(
            messages[1].text(),
            "thunderbolt 0000:00:0d.2: first\nsecond"
        );
        assert_eq!(messages[2].level(), Some(4));
        assert_eq!(messages[2].text(), "warning");
        assert_eq!(messages[3].level(), Some(3));
        assert_eq!(messages[3].text(), "error");
        assert_eq!(messages[4].text(), "[  T123] caller");
    }

    #[test]
    fn format() {
        let log = "<6>[    0.000000] first\n\
                   [  340.763405]   second\n\
                   more\n\
                   <3>[123456.000001] third";
        let messages = parse(log);
        assert_eq!(messages.len(), 3);
        let formatted: Vec<_> = messages.iter().map(Message::format).collect();
        assert_eq!(formatted.join("\n"), log);
    }

    #[test]
    fn debug_flags() {
        let other = "init/main.c:1 [main]initcall =p \"[thunderbolt]x =p\\n\"\n";
        let line = |flags| {
            format!("drivers/thunderbolt/tb.c:2 [thunderbolt]tb_start ={flags} \"%s =p\\n\"\n")
        };

        assert_eq!(parse_debug_enabled(""), None);
        assert_eq!(parse_debug_enabled(other), None);
        assert_eq!(
            parse_debug_enabled(&(other.to_string() + &line("_"))),
            Some(false)
        );
        assert_eq!(parse_debug_enabled(&line("mf")), Some(false));
        assert_eq!(parse_debug_enabled(&(line("_") + &line("pmf"))), Some(true));
    }

    #[test]
    fn parse_kmsg_record() {
        let message = Message::parse_record(
            "12,339,5140900,-,caller=T1;a\\x5cb; c\\x0ad\n SUBSYSTEM=pci\n DEVICE=+pci:0000\n",
        )
        .unwrap();
        assert_eq!(*message.timestamp(), TimeVal::new(5, 140900));
        assert_eq!(message.level(), Some(4));
        assert_eq!(message.text(), "a\\b; c\nd");
        assert_eq!(Message::parse_record("garbage"), None);
    }
}
