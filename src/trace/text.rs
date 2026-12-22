// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Parser for the text output of `tbtrace dump`.

use super::{
    Entry, Event, Record, RingDirection, RingEntry, RingEvent, RingFrame, writer::PACKET_PREFIX,
};
use crate::{
    ConfigSpace, Pdf,
    debugfs::{BitField, BitFields, Name},
    genmask_t,
    kmsg::Message,
    util,
};
use nix::sys::time::TimeVal;
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};

const PDFS: &[Pdf] = &[
    Pdf::ReadRequest,
    Pdf::ReadResponse,
    Pdf::WriteRequest,
    Pdf::WriteResponse,
    Pdf::Notification,
    Pdf::NotificationAck,
    Pdf::HotPlugEvent,
    Pdf::XdomainRequest,
    Pdf::XdomainResponse,
    Pdf::EnhancedNotificationAck,
    Pdf::IcmEvent,
    Pdf::IcmRequest,
    Pdf::IcmResponse,
];

/// Register details that were stored in the text output.
///
/// The names come from the system where the trace was taken so they are available even if the
/// router is not.
#[derive(Clone, Debug)]
pub struct RecordedRegister {
    name: Option<String>,
    value: u32,
    fields: Option<Vec<BitField>>,
    removed: bool,
}

impl RecordedRegister {
    /// Returns [`true`] if the value was removed from the output.
    pub fn is_removed(&self) -> bool {
        self.removed
    }
}

impl Name for RecordedRegister {
    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

impl BitFields<u32> for RecordedRegister {
    fn fields(&self) -> Option<&Vec<BitField>> {
        self.fields.as_ref()
    }

    fn field_value(&self, field: &BitField) -> u32 {
        let (start, end) = (*field.range().start() as u32, *field.range().end() as u32);
        (self.value & genmask_t!(u32, end, start)) >> start
    }
}

/// Details that are only in the text output.
#[derive(Clone, Debug, Default)]
pub(super) struct Recorded {
    pub(super) adapter_type: Option<String>,
    pub(super) registers: Vec<RecordedRegister>,
}

/// Does the line start a new item? Everything until the next such line belongs to it.
pub(super) fn is_start(line: &str) -> bool {
    line.starts_with('[') && Message::parse_line(line).is_some()
}

/// Parses single item. If this is not from `tbtrace` it is expected to be kernel log message, there
/// are tools that merge these two.
pub(super) fn parse(first: &str, rest: &[String]) -> Option<Record> {
    let mut message = Message::parse_line(first)?;

    if let Some(entry) = parse_control(*message.timestamp(), message.text(), rest) {
        return Some(Record::Control(entry));
    }
    if let Some(entry) = parse_ring(*message.timestamp(), message.text()) {
        return Some(Record::Ring(entry));
    }

    // Decoded accesses and operations can end up below a message too.
    for line in rest.iter().filter(|l| !l.starts_with(PACKET_PREFIX)) {
        message.append(line);
    }
    Some(Record::Log(message))
}

fn parse_field(line: &str) -> Option<BitField> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s+\[(\d\d):(\d\d)\]\s+0x([0-9a-f]+) (.*?)(?: \(([^()]*)\))?(?: → (.*))?$")
            .unwrap()
    });
    let caps = RE.captures(line)?;
    let start = caps[1].parse::<u8>().ok()?;
    let end = caps[2].parse::<u8>().ok()?;
    if start > end || end > 31 {
        return None;
    }
    let value = u32::from_str_radix(&caps[3], 16).ok()?;
    // Only the name of the current value is known.
    let value_names = caps
        .get(6)
        .map(|name| HashMap::from([(value, name.as_str().to_string())]));

    Some(BitField::new(
        start..=end,
        &caps[4],
        caps.get(5).map(|m| m.as_str()),
        value_names,
    ))
}

fn parse_word(line: &str) -> Option<RecordedRegister> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s+0x[0-9a-f]+(?:/\S+)? (\S+)(?: 0b[01]{8}(?: [01]{8}){3} .{4}| \S+)? ?(.*)$")
            .unwrap()
    });
    let caps = RE.captures(line)?;
    let name = Some(caps[2].trim())
        .filter(|name| !name.is_empty())
        .map(String::from);

    if let Some(value) = caps[1]
        .strip_prefix("0x")
        .and_then(|v| u32::from_str_radix(v, 16).ok())
    {
        return Some(RecordedRegister {
            name,
            value,
            fields: None,
            removed: false,
        });
    }

    // People remove things like UUIDs before sharing. Keep the place so that the dwords following
    // this one stay at the right offset.
    Some(RecordedRegister {
        name: Some(format!("{} (value removed)", name.unwrap_or_default())),
        value: 0,
        fields: None,
        removed: true,
    })
}

fn parse_control(timestamp: TimeVal, header: &str, body: &[String]) -> Option<Entry> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(tb_tx|tb_rx|tb_event) (!?)(.+?) Domain (\d+) Route ([0-9a-f]+)(?: Adapter \d+(?: / (.+?))?)?\s*$"
        )
        .unwrap()
    });
    let caps = RE.captures(header)?;
    let pdf = *PDFS.iter().find(|pdf| pdf.to_string() == caps[3])?;

    let mut registers: Vec<RecordedRegister> = Vec::new();
    for line in body {
        if let Some(field) = parse_field(line) {
            registers
                .last_mut()?
                .fields
                .get_or_insert_default()
                .push(field);
        } else if let Some(register) = parse_word(line) {
            registers.push(register);
        }
    }
    // Route string is always there.
    if registers.len() < 2 {
        return None;
    }

    let data: Vec<_> = registers.iter().map(|r| r.value).collect();
    let mut entry = Entry {
        task: String::new(),
        pid: 0,
        cpu: 0,
        timestamp,
        function: caps[1].to_string(),
        pdf,
        size: data.len() as u16,
        dropped: &caps[2] == "!",
        domain_index: caps[4].parse().ok()?,
        route: util::parse_route(&caps[5]).ok()?,
        offset: None,
        event: None,
        dwords: None,
        adapter_num: None,
        cs: None,
        sn: None,
        unplug: None,
        data,
        recorded: Some(Box::new(Recorded {
            adapter_type: caps.get(6).map(|m| m.as_str().to_string()),
            registers,
        })),
    };

    // These are not in the text so take them from the packet the same way the kernel does.
    if let Some(dword) = entry.data.get(2).copied() {
        match pdf {
            Pdf::ReadRequest | Pdf::ReadResponse | Pdf::WriteRequest | Pdf::WriteResponse => {
                entry.offset = Some((dword & 0x1fff) as u16);
                entry.dwords = Some((dword >> 13 & 0x3f) as u16);
                entry.adapter_num = Some((dword >> 19 & 0x3f) as u8);
                entry.cs = Some(ConfigSpace::from((dword >> 25 & 0x3) as u8));
                entry.sn = Some((dword >> 27 & 0x3) as u8);
            }
            Pdf::Notification => {
                entry.event = Some(Event::from((dword & 0xff) as u8));
                entry.adapter_num = Some((dword >> 8 & 0x3f) as u8);
            }
            Pdf::HotPlugEvent => {
                entry.adapter_num = Some((dword & 0x3f) as u8);
                entry.unplug = Some((dword >> 31) as u8);
            }
            _ => (),
        }
    }

    Some(entry)
}

fn parse_ring(timestamp: TimeVal, line: &str) -> Option<RingEntry> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(tb_ring_\w+) Domain (\d+) (TX|RX) Ring (\d+) (.*)$").unwrap()
    });
    let caps = RE.captures(line)?;
    let direction = if &caps[3] == "TX" {
        RingDirection::Tx
    } else {
        RingDirection::Rx
    };
    let details = &caps[5];
    let get = |key: &str| {
        let (_, value) = details.split_once(key)?;
        let value = value.split_whitespace().next()?;
        match value.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => value.parse().ok(),
        }
    };
    let index = |key: &str| get(key)?.try_into().ok();
    // Only present if there are any flags.
    let flag_names: Vec<_> = details
        .split_whitespace()
        .last()
        .unwrap_or("")
        .split('|')
        .collect();
    let flags = |names: &[&str; 4]| {
        names
            .iter()
            .enumerate()
            .filter(|(_, name)| flag_names.contains(name))
            .fold(0, |flags, (i, _)| flags | 1 << i)
    };
    let frame = || {
        let rx_completed = direction == RingDirection::Rx && flag_names.contains(&"COMPLETED");
        Some(RingFrame {
            desc: index("Descriptor ")?,
            addr: get("Address ")?,
            size: get("Size ").unwrap_or(0) as u32,
            sof: get("SOF ").unwrap_or(0) as u8,
            eof: get("EOF ").unwrap_or(0) as u8,
            flags: flags(if rx_completed {
                RingEntry::RX_FLAGS
            } else {
                RingEntry::TX_FLAGS
            }),
        })
    };

    let event = match &caps[1] {
        "tb_ring_start" => RingEvent::Start {
            size: get("Size ")? as u32,
            flags: flags(RingEntry::RING_FLAGS),
            e2e_tx_hop: index("E2E HopID ")?,
            sof_mask: index("SOF Mask ")?,
            eof_mask: index("EOF Mask ")?,
        },
        "tb_ring_stop" => RingEvent::Stop {
            head: index("Head ")?,
            tail: index("Tail ")?,
            hw_index: index("Hardware ")?,
        },
        "tb_ring_post" => RingEvent::Post(frame()?),
        "tb_ring_notify" => RingEvent::Notify {
            head: index("Head ")?,
            tail: index("Tail ")?,
        },
        "tb_ring_complete" => RingEvent::Complete(frame()?),
        "tb_ring_interrupt" => RingEvent::Interrupt {
            head: index("Head ")?,
            tail: index("Tail ")?,
        },
        _ => return None,
    };

    Some(RingEntry {
        task: String::new(),
        pid: 0,
        cpu: 0,
        timestamp,
        function: caps[1].to_string(),
        direction,
        hop: caps[4].parse().ok()?,
        domain_index: caps[2].parse().ok()?,
        event,
    })
}

#[cfg(test)]
mod test {
    use super::*;

    fn parse_block(block: &str) -> Record {
        let mut lines = block.lines();
        let first = lines.next().unwrap();
        assert!(is_start(first));
        let rest: Vec<_> = lines.map(String::from).collect();
        assert!(rest.iter().all(|line| !is_start(line)));
        parse(first, &rest).unwrap()
    }

    #[test]
    fn control_packet() {
        let Record::Control(entry) = parse_block(
            "[  186.463359] tb_rx !Read Response Domain 1 Route 301 Adapter 9 / PCIe Down
               0x00/---- 0x80000003 0b10000000 00000000 00000000 00000000 .... Route String High
               0x01/---- 0x00000001 0b00000000 00000000 00000000 00000000 .... Route String Low
               0x02/---- 0x02484039 0b00000010 01001000 01000000 00111001 .H@9 
                 [00:12]       0x39 Address
               0x03/0039 <redacted> <redacted> ADP_FOO
                 [00:31] <redacted> UUID
               0x04/003a 0x80060402 0b10000000 00000110 00000100 00000010 .... ADP_PCIE_CS_0
                 [16:16]        0x0 Link
                 [17:18]        0x3 TX EI (TXEI) → Idle",
        ) else {
            panic!("not a control packet");
        };
        assert_eq!(*entry.timestamp(), TimeVal::new(186, 463359));
        assert_eq!(entry.function(), "tb_rx");
        assert!(entry.dropped());
        assert_eq!(entry.pdf(), Pdf::ReadResponse);
        assert_eq!(entry.domain_index(), 1);
        assert_eq!(entry.route(), 0x301);
        assert_eq!(entry.offset(), Some(0x39));
        assert_eq!(entry.dwords(), Some(2));
        assert_eq!(entry.adapter_num(), Some(9));
        assert_eq!(entry.adapter_type(), Some("PCIe Down"));
        assert_eq!(entry.cs(), Some(ConfigSpace::Adapter));
        assert_eq!(entry.data()[2..], [0x02484039, 0, 0x80060402]);

        assert_eq!(
            entry.register(3).unwrap().name(),
            Some("ADP_FOO (value removed)")
        );
        assert!(entry.register(3).unwrap().fields().is_none());
        let register = entry.register(4).unwrap();
        assert_eq!(register.name(), Some("ADP_PCIE_CS_0"));
        let field = register.field_by_name("TXEI").unwrap();
        assert_eq!(field.name(), "TX EI");
        assert_eq!(register.field_value(field), 3);
        assert_eq!(field.value_name(3), Some("Idle"));
        assert!(entry.register(5).is_none());
    }

    #[test]
    fn hotplug_packet_without_details() {
        let Record::Control(entry) = parse_block(
            "[  187.000001] tb_event Hot Plug Event Packet Domain 0 Route 0 Adapter 1 
               0x00 0x80000000 0b10000000 00000000 00000000 00000000 .... 
               0x01 0x00000000 0b00000000 00000000 00000000 00000000 .... 
               0x02 0x80000001 0b10000000 00000000 00000000 00000001 .... ",
        ) else {
            panic!("not a control packet");
        };
        assert_eq!(entry.adapter_num(), Some(1));
        assert_eq!(entry.unplug(), Some(true));
        assert_eq!(entry.adapter_type(), None);
    }

    #[test]
    fn truncated_packet() {
        let Record::Control(entry) = parse_block(
            "[  187.000001] tb_rx Read Response Domain 0 Route 0 Adapter 1 
               0x00 0x80000000 0b10000000 00000000 00000000 00000000 .... 
               0x01 0x00000000 0b00000000 00000000 00000000 00000000 .... ",
        ) else {
            panic!("not a control packet");
        };
        // Must not panic.
        assert!(entry.packet().unwrap().data().is_none());
    }

    #[test]
    fn ring_events() {
        let Record::Ring(entry) = parse_block(
            "[  762.648335] tb_ring_complete Domain 1 RX Ring 8 Descriptor 2 Address 0x10000a000 Size 4096 SOF 1 EOF 2 CRC_ERROR|COMPLETED",
        ) else {
            panic!("not a ring event");
        };
        assert_eq!(entry.direction(), RingDirection::Rx);
        assert_eq!(entry.hop(), 8);
        assert_eq!(
            *entry.event(),
            RingEvent::Complete(RingFrame {
                desc: 2,
                addr: 0x10000a000,
                size: 4096,
                sof: 1,
                eof: 2,
                flags: 3
            })
        );
    }

    #[test]
    fn kernel_log() {
        let Record::Log(message) =
            parse_block("[    1.000000] thunderbolt 0000:00:0d.2: tb_tx first\nsecond")
        else {
            panic!("not a kernel log message");
        };
        assert_eq!(
            message.text(),
            "thunderbolt 0000:00:0d.2: tb_tx first\nsecond"
        );

        let Record::Log(message) = parse_block(
            "[    1.000000] thunderbolt 0000:00:0d.2: first
               | Router Operation Read NVM Sector Size → Timed out",
        ) else {
            panic!("not a kernel log message");
        };
        assert_eq!(message.text(), "thunderbolt 0000:00:0d.2: first");

        assert!(!is_start(
            "     kworker/0:1-10      [000] .....    59.259648: tb_tx: type=TB_CFG_PKG_WRITE"
        ));
    }
}
