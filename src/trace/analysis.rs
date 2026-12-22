// Thunderbolt/USB4 debug tools.
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Relations between the trace records.

use super::{Entry, Record};
use crate::{ConfigSpace, Pdf};
use nix::sys::time::{TimeVal, TimeValLike};
use regex::Regex;
use std::{
    collections::{BTreeMap, HashMap},
    sync::LazyLock,
};

// The trace can end before the response arrives so don't complain about the most recent ones.
const RESPONSE_TIMEOUT_US: i64 = 1_000_000;

type Route = (u32, u64);
type Request = (Route, bool, u32);

/// Finds records that belong together and the ones that look like a problem.
///
/// Read and write requests are paired with their responses. Records are referred to by their index.
///
/// # Examples
/// ```no_run
/// # use std::{io, path::Path};
/// use tbtools::trace::{self, Analysis, Record};
///
/// # fn main() -> io::Result<()> {
/// let records: Vec<Record> = trace::buffer(Path::new("trace.out"))?.records().collect();
/// let analysis = Analysis::new(&records);
///
/// for (index, problem) in analysis.problems() {
///     println!("{:?}: {problem}", records[index].timestamp());
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default)]
pub struct Analysis {
    pairs: HashMap<usize, usize>,
    problems: BTreeMap<usize, String>,
}

impl Analysis {
    /// Goes through the records. They need to be in the order they were recorded.
    pub fn new(records: &[Record]) -> Self {
        let mut analysis = Self::default();
        let mut requests = Requests::default();

        for (index, record) in records.iter().enumerate() {
            match record {
                Record::Control(entry) => analysis.control(index, entry, &mut requests),
                Record::Log(message) => {
                    if is_problem(message.level(), message.text()) {
                        analysis.problem_at(index, "Looks like an error or a warning");
                    }
                }
                Record::Other(_) => (),
            }
        }

        if let Some(end) = records.last().map(Record::timestamp) {
            for index in requests.pending.into_values() {
                if elapsed_us(records[index].timestamp(), end) > RESPONSE_TIMEOUT_US {
                    analysis.no_response(index);
                }
            }
        }

        analysis
    }

    /// Returns index of the other half, for example the response if `index` is a request.
    pub fn pair(&self, index: usize) -> Option<usize> {
        self.pairs.get(&index).copied()
    }

    /// Returns description of the problem if there is one with the given record.
    pub fn problem(&self, index: usize) -> Option<&str> {
        self.problems.get(&index).map(String::as_str)
    }

    /// Returns iterator over all the problems in the order of the records.
    pub fn problems(&self) -> impl Iterator<Item = (usize, &str)> {
        self.problems.iter().map(|(i, p)| (*i, p.as_str()))
    }

    fn link(&mut self, a: usize, b: usize) {
        self.pairs.insert(a, b);
        self.pairs.insert(b, a);
    }

    fn problem_at(&mut self, index: usize, problem: impl Into<String>) {
        self.problems.insert(index, problem.into());
    }

    fn no_response(&mut self, index: usize) {
        self.problem_at(index, "No response to this request");
    }

    fn control(&mut self, index: usize, entry: &Entry, requests: &mut Requests) {
        if entry.dropped() && !is_icm_ack(entry) {
            self.problem_at(index, "Packet was dropped by the driver");
        }
        if let Some(event) = entry.event()
            && event.is_error()
        {
            self.problem_at(index, format!("Error notification {event}"));
        }

        let route = (entry.domain_index(), entry.route());

        match entry.pdf() {
            Pdf::ReadRequest | Pdf::WriteRequest => {
                if let Some(request) = request(entry) {
                    if let Some(previous) = requests.pending.insert(request, index) {
                        self.no_response(previous);
                    }
                    requests.latest.insert(route, request);
                }
            }

            Pdf::ReadResponse | Pdf::WriteResponse if !entry.dropped() => {
                if let Some(request) = request(entry)
                    && let Some(other) = requests.pending.remove(&request)
                {
                    self.link(other, index);
                }
            }

            // Router sends an error notification instead of the response if the request fails.
            _ if entry.function() == "tb_rx" && !entry.dropped() && entry.event().is_some() => {
                if let Some(request) = requests.latest.get(&route)
                    && let Some(other) = requests.pending.remove(request)
                {
                    self.link(other, index);
                }
            }

            _ => (),
        }
    }
}

#[derive(Default)]
struct Requests {
    pending: HashMap<Request, usize>,
    latest: HashMap<Route, Request>,
}

/// Returns what is common in the request and in its response.
fn request(entry: &Entry) -> Option<Request> {
    const ADAPTER_MASK: u32 = 0x3f << 19;

    let is_write = matches!(entry.pdf(), Pdf::WriteRequest | Pdf::WriteResponse);
    let mut address = *entry.data().get(2)?;

    // Router fills in the upstream adapter number to the response.
    if entry.cs() == Some(ConfigSpace::Router) {
        address &= !ADAPTER_MASK;
    }

    Some(((entry.domain_index(), entry.route()), is_write, address))
}

/// Returns `true` if the packet is an acknowledgment from the firmware connection manager.
///
/// The driver never sends a request with this code so there is nothing waiting for it.
fn is_icm_ack(entry: &Entry) -> bool {
    const CODE: u32 = 0x08;

    entry.pdf() == Pdf::IcmResponse && matches!(entry.data(), [header] if header & 0xff == CODE)
}

fn is_problem(level: Option<u8>, text: &str) -> bool {
    const WARNING: u8 = 4;

    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(warning|bug|errors?|fail(ed|ure)?|timeout|timed out|call trace|oops|panic|hung|lockup)\b"
        )
        .unwrap()
    });

    level.map_or_else(|| RE.is_match(text), |level| level <= WARNING)
}

fn elapsed_us(start: &TimeVal, end: &TimeVal) -> i64 {
    (*end - *start).num_microseconds()
}

#[cfg(test)]
mod test {
    use super::*;

    fn records(lines: &[&str]) -> Vec<Record> {
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| {
                Record::parse(&format!(
                    "     kworker/0:1-10      [000] .....    {i}.000000: {line}"
                ))
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn requests() {
        let records = records(&[
            // Router config space, the response has the upstream adapter number.
            "tb_tx: type=TB_CFG_PKG_READ, size=3, domain=0, route=0, offset=0x0, len=1, port=0, config=0x2, seq=0, data=[0x00000000, 0x00000000, 0x04002000]",
            "tb_tx: type=TB_CFG_PKG_READ, size=3, domain=0, route=0, offset=0x37, len=1, port=3, config=0x1, seq=0, data=[0x00000000, 0x00000000, 0x02182037]",
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=0, route=0, offset=0x0, len=1, port=5, config=0x2, seq=0, data=[0x80000000, 0x00000000, 0x04282000, 0x15d38086]",
            "tb_rx: type=TB_CFG_PKG_READ, dropped=0, size=4, domain=0, route=0, offset=0x37, len=1, port=3, config=0x1, seq=0, data=[0x80000000, 0x00000000, 0x02182037, 0x0814001c]",
        ]);
        let analysis = Analysis::new(&records);

        assert_eq!(analysis.pair(0), Some(2));
        assert_eq!(analysis.pair(2), Some(0));
        assert_eq!(analysis.pair(1), Some(3));
        assert_eq!(analysis.problems().count(), 0);
    }

    #[test]
    fn failed_requests() {
        let request = "tb_tx: type=TB_CFG_PKG_READ, size=3, domain=0, route=0, offset=0x37, len=1, port=3, config=0x1, seq=0, data=[0x00000000, 0x00000000, 0x02182037]";
        let records = records(&[
            request,
            request,
            "tb_rx: type=TB_CFG_PKG_ERROR, dropped=0, size=3, domain=0, route=0, error=0x0, port=3, plug=0x0, data=[0x80000000, 0x00000000, 0x00000300]",
            "tb_rx: type=TB_CFG_PKG_READ, dropped=1, size=4, domain=0, route=0, offset=0x37, len=1, port=3, config=0x1, seq=0, data=[0x80000000, 0x00000000, 0x02182037, 0x0814001c]",
            request,
        ]);
        let analysis = Analysis::new(&records);

        assert_eq!(analysis.pair(0), None);
        assert_eq!(analysis.pair(1), Some(2));
        assert_eq!(analysis.pair(3), None);
        // The last one still has time to complete.
        let problems: Vec<_> = analysis.problems().map(|(i, _)| i).collect();
        assert_eq!(problems, [0, 2, 3]);
        assert_eq!(analysis.problem(2), Some("Error notification ERR_CONN"));
    }

    #[test]
    fn icm_ack() {
        let records = records(&[
            "tb_rx: type=TB_CFG_PKG_ICM_RESP, dropped=1, size=1, domain=0, route=0, data=[0x01000008]",
            // This one the driver was waiting for.
            "tb_rx: type=TB_CFG_PKG_ICM_RESP, dropped=1, size=1, domain=0, route=0, data=[0x01000004]",
        ]);
        let problems: Vec<_> = Analysis::new(&records).problems().map(|(i, _)| i).collect();

        assert_eq!(problems, [1]);
    }

    #[test]
    fn log() {
        assert!(is_problem(Some(4), "something"));
        assert!(!is_problem(Some(6), "failed"));
        assert!(is_problem(None, "0: failed to read"));
        assert!(!is_problem(None, "debugging enabled"));
    }
}
