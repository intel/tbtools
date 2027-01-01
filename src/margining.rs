// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

//! Utilities to support receiver lane margining.
//!
//! The kernel must be compiled with `CONFIG_USB4_DEBUGFS_MARGINING=y`. for these to work.

use std::{
    fmt::{self, Display},
    fs::{OpenOptions, read_to_string},
    io::{BufWriter, Error, ErrorKind, Result, Write},
    path::{Path, PathBuf},
    str::FromStr,
    sync::LazyLock,
};

use regex::Regex;
use serde::Serialize;

use crate::debugfs::{self, Speed};
use crate::device::{Address, find_device};
use crate::usb4;
use crate::util;

static BER_LEVEL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r".+ \((\d+)\)").unwrap());
static SELECT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(\w+)\]").unwrap());

// Margining directory and the possible attributes.
pub(crate) const MARGINING_DIR: &str = "margining";
const MARGINING_BER_LEVEL_CONTOUR: &str = "ber_level_contour";
const MARGINING_CAPS: &str = "caps";
const MARGINING_DWELL_TIME: &str = "dwell_time";
const MARGINING_ERROR_COUNTER: &str = "error_counter";
const MARGINING_EYE: &str = "eye";
const MARGINING_LANES: &str = "lanes";
const MARGINING_MARGIN: &str = "margin";
const MARGINING_MODE: &str = "mode";
const MARGINING_OPTIONAL_VOLTAGE_OFFSET: &str = "optional_voltage_offset";
const MARGINING_RESULTS: &str = "results";
const MARGINING_RUN: &str = "run";
const MARGINING_TEST: &str = "test";
const MARGINING_VOLTAGE_TIME_OFFSET: &str = "voltage_time_offset";

const MARGINING_HELP: &str = "Note margining support needs to be built into the Thunderbolt driver
by setting following in your kernel .config:

    CONFIG_USB4_DEBUGFS_WRITE=y
    CONFIG_USB4_DEBUGFS_MARGINING=y
";

fn invalid_data(message: impl Display) -> Error {
    Error::new(ErrorKind::InvalidData, message.to_string())
}

fn invalid_input(message: impl Display) -> Error {
    Error::new(ErrorKind::InvalidInput, message.to_string())
}

fn read_attr(path: &Path, attr: &str) -> Result<String> {
    read_to_string(path.join(attr))
}

fn write_attr(path: &Path, attr: &str, value: &str) -> Result<()> {
    let path_buf = path.join(attr);

    let file = OpenOptions::new().write(true).open(path_buf)?;
    let mut buf = BufWriter::new(file);
    writeln!(&mut buf, "{value}")?;
    buf.flush()
}

fn read_ber_level_contour(path: &Path) -> Result<u32> {
    let value = read_attr(path, MARGINING_BER_LEVEL_CONTOUR)?;

    BER_LEVEL_RE
        .captures(&value)
        .and_then(|caps| caps[1].parse().ok())
        .ok_or_else(|| invalid_data(format!("invalid BER level contour: {}", value.trim())))
}

/// Reads `[value0] value1 value2` attribute and returns the one that is
/// currently selected (in brackets)
fn read_select<T: FromStr<Err = Error>>(path: &Path, attr: &str) -> Result<T> {
    let value = read_attr(path, attr)?;
    let caps = SELECT_RE
        .captures(&value)
        .ok_or_else(|| invalid_data(format!("nothing selected in {attr}: {}", value.trim())))?;

    caps[1].parse().map_err(invalid_data)
}

fn read_number(path: &Path, attr: &str) -> Result<u32> {
    let value = read_attr(path, attr)?;
    let value = value.trim();

    value
        .parse()
        .map_err(|_| invalid_data(format!("invalid value in {attr}: {value}")))
}

/// Attributes that older kernels do not have, or that do not apply to this port are `None`.
fn optional<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_margin(path: &Path) -> Result<Margin> {
    read_select(path, MARGINING_MARGIN)
}

fn read_mode(path: &Path) -> Result<Mode> {
    read_select(path, MARGINING_MODE)
}

fn write_mode(path: &Path, value: &Mode) -> Result<()> {
    write_attr(path, MARGINING_MODE, &value.to_string())
}

fn read_test(path: &Path) -> Result<Test> {
    read_select(path, MARGINING_TEST)
}

fn write_test(path: &Path, value: &Test) -> Result<()> {
    write_attr(path, MARGINING_TEST, &value.to_string())
}

fn read_lanes(path: &Path) -> Result<Lanes> {
    read_select(path, MARGINING_LANES)
}

fn write_lanes(path: &Path, value: &Lanes) -> Result<()> {
    write_attr(path, MARGINING_LANES, &value.to_string())
}

fn read_dwords<const NUM_DWORDS: usize>(path: &Path, attr: &str) -> Result<[u32; NUM_DWORDS]> {
    let value = read_attr(path, attr)?;
    let lines = value.lines().filter(|line| line.starts_with("0x"));
    let mut dwords = [0; NUM_DWORDS];

    for (dword, line) in dwords.iter_mut().zip(lines) {
        *dword = util::parse_hex(line)
            .ok_or_else(|| invalid_data(format!("invalid value in {attr}: {line}")))?;
    }
    Ok(dwords)
}

fn read_results(path: &Path) -> Result<[u32; 5]> {
    read_dwords(path, MARGINING_RESULTS)
}

/// Which type of independent voltage margins are supported.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum IndependentVoltage {
    /// Minimum between high and low margins is returned.
    Gen23Minimum,
    /// Either high or low margins is returned.
    Gen23Either,
    /// Both high and low margins are returned.
    Gen23Both,
    /// Minimum between high and low margins of the upper and lower eye is returned.
    Gen4Minimum,
    /// Both high and low margins are returned for upper and lower eye.
    Gen4Both,
}

/// Which type of independent timing margins are supported.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum IndependentTiming {
    /// Minimum between right and left margins is returned.
    Gen23Minimum,
    /// Either right or left margins is returned.
    Gen23Either,
    /// Both right and left margins are returned.
    Gen23Both,
    /// Minimum between right and left margins of the upper and lower eye is returned.
    Gen4Minimum,
    /// Both right and left margins are returned for upper and lower eye.
    Gen4Both,
}

/// Timing margining specific capabilities result from `READ_LANE_MARGIN_CAP` USB4 port operation.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct TimeCaps {
    /// Is time margining supported.
    pub destructive: bool,
    /// Type of independent time margins.
    pub independent_margins: IndependentTiming,
    /// Maximum time offset in `UI` (Unit Interval).
    pub max_offset: f64,
    /// Number of time margining steps supported.
    pub steps: u32,
}

/// Optional voltage range capabilities.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct OptionalVoltageCaps {
    /// Maximum voltage offset in `mV`.
    pub max_offset: f64,
    /// Number of voltage margining steps supported.
    pub steps: u32,
}

/// Margining capabilities result from `READ_LANE_MARGIN_CAP` USB4 port operation.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Caps {
    /// Is hardware margining supported.
    pub hardware: bool,
    /// Is software margining supported.
    pub software: bool,
    /// Does margining run on individual lanes or all lanes at once.
    pub all_lanes: bool,
    /// Time margining capabilities if supported.
    pub time: Option<TimeCaps>,
    /// Type of independent voltage margins.
    pub independent_voltage_margins: IndependentVoltage,
    /// Maximum voltage offset in `mV`.
    pub max_voltage_offset: f64,
    /// Number of voltage margining steps supported.
    pub voltage_steps: u32,
    /// Extended voltage range if supported. Only applies to Gen 2 and Gen 3 links.
    pub optional_voltage: Option<OptionalVoltageCaps>,
    /// Minimum and maximum BER level contour supported by the hardware margining.
    pub ber_level_contour: Option<(u32, u32)>,
    /// Are the error counters of the software margining 16 bits instead of 4.
    pub extended_error_counter: bool,
}

impl Caps {
    fn new(values: [u32; 3], speed: Speed) -> Result<Self> {
        let (hardware, software, has_time) = match speed {
            Speed::Gen4 => (
                usb4::margin::cap_2::ModesHW::get_bit(&values),
                usb4::margin::cap_2::ModesSW::get_bit(&values),
                usb4::margin::cap_2::Time::get_bit(&values),
            ),
            _ => (
                usb4::margin::cap_0::ModesHW::get_bit(&values),
                usb4::margin::cap_0::ModesSW::get_bit(&values),
                usb4::margin::cap_0::Time::get_bit(&values),
            ),
        };
        let all_lanes = usb4::margin::cap_0::MultiLane::get_bit(&values);

        let time = if has_time {
            let destructive = usb4::margin::cap_1::TimeDestr::get_bit(&values);

            let independent_margins = match speed {
                Speed::Gen4 => match usb4::margin::cap_2::TimeIndp::get_field(&values) {
                    usb4::margin::cap_2::TIME_INDP_MIN => IndependentTiming::Gen4Minimum,
                    usb4::margin::cap_2::TIME_INDP_BOTH => IndependentTiming::Gen4Both,
                    _ => {
                        return Err(invalid_data(
                            "unsupported independent Gen4 timing margin capability",
                        ));
                    }
                },
                _ => match usb4::margin::cap_1::TimeIndp::get_field(&values) {
                    usb4::margin::cap_1::TIME_INDP_MIN => IndependentTiming::Gen23Minimum,
                    usb4::margin::cap_1::TIME_INDP_EITHER => IndependentTiming::Gen23Either,
                    usb4::margin::cap_1::TIME_INDP_BOTH => IndependentTiming::Gen23Both,
                    _ => {
                        return Err(invalid_data(
                            "unsupported independent timing margin capability",
                        ));
                    }
                },
            };
            let max_offset = {
                let value = usb4::margin::cap_1::TimeOffset::get_field(&values);
                0.2 + 0.01 * value as f64
            };
            let steps = usb4::margin::cap_1::TimeSteps::get_field(&values);
            Some(TimeCaps {
                destructive,
                independent_margins,
                max_offset,
                steps,
            })
        } else {
            None
        };

        let independent_voltage_margins = match speed {
            Speed::Gen4 => match usb4::margin::cap_2::VoltageIndp::get_field(&values) {
                usb4::margin::cap_2::VOLTAGE_INDP_MIN => IndependentVoltage::Gen4Minimum,
                usb4::margin::cap_2::VOLTAGE_INDP_BOTH => IndependentVoltage::Gen4Both,
                _ => {
                    return Err(invalid_data(
                        "unsupported independent Gen4 voltage margin capability",
                    ));
                }
            },
            _ => match usb4::margin::cap_0::VoltageIndp::get_field(&values) {
                usb4::margin::cap_0::VOLTAGE_INDP_MIN => IndependentVoltage::Gen23Minimum,
                usb4::margin::cap_0::VOLTAGE_INDP_EITHER => IndependentVoltage::Gen23Either,
                usb4::margin::cap_0::VOLTAGE_INDP_BOTH => IndependentVoltage::Gen23Both,
                _ => {
                    return Err(invalid_data(
                        "unsupported independent voltage margin capability",
                    ));
                }
            },
        };

        let (max_voltage_offset, voltage_steps) = match speed {
            Speed::Gen4 => (
                74.0 / 2.0 + usb4::margin::cap_2::MaxVoltageOffset::get_field(&values) as f64,
                usb4::margin::cap_2::VoltageSteps::get_field(&values),
            ),
            _ => (
                74.0 + usb4::margin::cap_0::MaxVoltageOffset::get_field(&values) as f64 * 2.0,
                usb4::margin::cap_0::VoltageSteps::get_field(&values),
            ),
        };

        let has_optional_voltage =
            speed != Speed::Gen4 && usb4::margin::cap_0::OptionalVoltage::get_bit(&values);
        let optional_voltage = has_optional_voltage.then(|| OptionalVoltageCaps {
            max_offset: 74.0
                + usb4::margin::cap_1::MaxOptionalVoltageOffset::get_field(&values) as f64 * 2.0,
            steps: usb4::margin::cap_0::OptionalVoltageSteps::get_field(&values),
        });

        let ber_level_contour = hardware.then(|| {
            (
                usb4::margin::cap_1::MinBER::get_field(&values),
                usb4::margin::cap_1::MaxBER::get_field(&values),
            )
        });

        Ok(Self {
            hardware,
            software,
            all_lanes,
            time,
            independent_voltage_margins,
            max_voltage_offset,
            voltage_steps,
            optional_voltage,
            ber_level_contour,
            extended_error_counter: usb4::margin::cap_0::ExtendedErrorCounter::get_bit(&values),
        })
    }

    fn with_path(path: &Path, speed: Speed) -> Result<Self> {
        Self::new(Self::read_values(path)?, speed)
    }

    /// Reads the values from the margining directory. The kernel has these already so this does not
    /// access the hardware.
    pub(crate) fn read_values(path: &Path) -> Result<[u32; 3]> {
        read_dwords(path, MARGINING_CAPS)
    }

    /// Returns `None` if margining is not actually supported. Some routers such as the Anker one
    /// are like this even though it's spec violation.
    pub(crate) fn parse(values: [u32; 3], speed: Speed) -> Result<Option<Self>> {
        let caps = Self::new(values, speed)?;
        Ok(caps.is_supported().then_some(caps))
    }

    fn is_supported(&self) -> bool {
        self.hardware || self.software
    }
}

/// Determines the margin in case independent margins are supported.
///
/// See also [`Caps::independent_voltage_margins`] and
/// [`Caps::time.independent_margins`](TimeCaps::independent_margins).
#[derive(Clone, Debug)]
pub enum Margin {
    /// Low voltage margin.
    Low,
    /// High voltage margin.
    High,
    /// Left time margin.
    Left,
    /// Right time margin.
    Right,
}

impl FromStr for Margin {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "low" => Ok(Self::Low),
            "high" => Ok(Self::High),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            _ => Err(invalid_input(format!("unsupported margin: {s}"))),
        }
    }
}

impl Display for Margin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = match *self {
            Self::Low => "low",
            Self::High => "high",
            Self::Left => "left",
            Self::Right => "right",
        };
        write!(f, "{val}")
    }
}

/// Determines margining mode.
#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// Hardware margining.
    Hardware,
    /// Software margining.
    Software,
}

impl FromStr for Mode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "hardware" => Ok(Self::Hardware),
            "software" => Ok(Self::Software),
            _ => Err(invalid_input(format!("unsupported margining mode: {s}"))),
        }
    }
}

impl Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = match *self {
            Self::Hardware => "hardware",
            Self::Software => "software",
        };
        write!(f, "{val}")
    }
}

/// Selected lanes used for margining.
///
/// If [`Caps::all_lanes`] is `true` only `All` can be selected. Otherwise both lanes can be
/// used separately.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lanes {
    /// Run only on lane 0.
    Lane0,
    /// Run only on lane 1.
    Lane1,
    /// Run only on lane 2.
    Lane2,
    /// Run on all lanes simultaneusly.
    All,
}

impl Lanes {
    fn intersects_with(&self, other: Self) -> bool {
        *self == Lanes::All || other == Lanes::All || *self == other
    }
}

impl FromStr for Lanes {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "0" => Ok(Self::Lane0),
            "1" => Ok(Self::Lane1),
            "2" => Ok(Self::Lane2),
            "all" => Ok(Self::All),
            _ => Err(invalid_input(format!(
                "unsupported lanes configuration: {s}"
            ))),
        }
    }
}

impl Display for Lanes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = match *self {
            Self::Lane0 => "0",
            Self::Lane1 => "1",
            Self::Lane2 => "2",
            Self::All => "all",
        };
        write!(f, "{val}")
    }
}

/// What to do with the error counters when software margining is run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ErrorCounter {
    /// Leave the counters as they are.
    Nop,
    /// Clear the counters.
    Clear,
    /// Run the test until there are errors or the dwell time has passed.
    Start,
    /// Stop the counters.
    Stop,
}

impl FromStr for ErrorCounter {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "nop" => Ok(Self::Nop),
            "clear" => Ok(Self::Clear),
            "start" => Ok(Self::Start),
            "stop" => Ok(Self::Stop),
            _ => Err(invalid_input(format!(
                "unsupported error counter operation: {s}"
            ))),
        }
    }
}

impl Display for ErrorCounter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = match *self {
            Self::Nop => "nop",
            Self::Clear => "clear",
            Self::Start => "start",
            Self::Stop => "stop",
        };
        write!(f, "{val}")
    }
}

/// Which eye of the Gen 4 PAM3 signal is tested.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Eye {
    /// Lower eye.
    Lower,
    /// Upper eye.
    Upper,
}

impl FromStr for Eye {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "lower" => Ok(Self::Lower),
            "upper" => Ok(Self::Upper),
            _ => Err(invalid_input(format!("unsupported eye: {s}"))),
        }
    }
}

impl Display for Eye {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = match *self {
            Self::Lower => "lower",
            Self::Upper => "upper",
        };
        write!(f, "{val}")
    }
}

/// Selected margining test.
///
/// Time margining can only be selected if [`Caps::time`] is `true`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Test {
    /// Run voltage margining.
    Voltage,
    /// Run time margining.
    Time,
}

impl FromStr for Test {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "voltage" => Ok(Self::Voltage),
            "time" => Ok(Self::Time),
            _ => Err(invalid_input(format!("unsupported margining test: {s}"))),
        }
    }
}

impl Display for Test {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = match *self {
            Self::Voltage => "voltage",
            Self::Time => "time",
        };
        write!(f, "{val}")
    }
}

/// Margining result value.
#[derive(Debug)]
pub enum ResultValue {
    /// Result exceeds the maximum.
    Exceeds(f64),
    /// Result is within the expected range.
    Ok(f64),
}

impl ResultValue {
    fn new(value: f64, exceeds: bool) -> Self {
        if exceeds {
            Self::Exceeds(value)
        } else {
            Self::Ok(value)
        }
    }
}

/// Holds either Gen 4 upper eye or lower eye result.
#[derive(Debug)]
pub enum LaneResultGen4Both {
    UpperEye(ResultValue),
    LowerEye(ResultValue),
}

impl LaneResultGen4Both {
    fn new(value: ResultValue, rhu: bool) -> Self {
        match rhu {
            true => Self::UpperEye(value),
            false => Self::LowerEye(value),
        }
    }
}

/// Holds voltage lane margining result.
#[derive(Debug)]
pub enum LaneVoltageResult {
    /// Result contains minimum between high and low voltage margins.
    Minimum(ResultValue),
    /// Results contains both high and low voltage margins.
    Both { low: ResultValue, high: ResultValue },
    /// Result contains high voltage margin.
    High(ResultValue),
    /// Result contains low voltage margin.
    Low(ResultValue),
    /// Result contains high and low voltage margins if both eyes.
    Gen4Both {
        low: LaneResultGen4Both,
        high: LaneResultGen4Both,
    },
}

/// Holds time lane margining result.
#[derive(Debug)]
pub enum LaneTimingResult {
    /// Result contains minimum between left and right time margins.
    Minimum(ResultValue),
    /// Result contains both left and right time margins.
    Both {
        left: ResultValue,
        right: ResultValue,
    },
    /// Result contains right time margin.
    Right(ResultValue),
    /// Result contains left time margin.
    Left(ResultValue),
    Gen4Both {
        left: LaneResultGen4Both,
        right: LaneResultGen4Both,
    },
}

/// Type of the margining result.
#[derive(Debug)]
pub enum LaneResult {
    /// Result is voltage margining.
    Voltage(LaneVoltageResult),
    /// Result is time margining.
    Timing(LaneTimingResult),
}

impl LaneResult {
    /// Table 8-84 of the USB4 specification tells which of the two fields is used.
    fn new(
        caps: &Caps,
        test: Test,
        rhu: bool,
        low_left: ResultValue,
        high_right: ResultValue,
    ) -> Self {
        match test {
            Test::Voltage => LaneResult::Voltage(match caps.independent_voltage_margins {
                // Minimum is returned in the high/right field.
                IndependentVoltage::Gen23Minimum | IndependentVoltage::Gen4Minimum => {
                    LaneVoltageResult::Minimum(high_right)
                }
                IndependentVoltage::Gen23Both => LaneVoltageResult::Both {
                    low: low_left,
                    high: high_right,
                },
                IndependentVoltage::Gen23Either => match rhu {
                    true => LaneVoltageResult::High(high_right),
                    false => LaneVoltageResult::Low(low_left),
                },
                IndependentVoltage::Gen4Both => LaneVoltageResult::Gen4Both {
                    low: LaneResultGen4Both::new(low_left, rhu),
                    high: LaneResultGen4Both::new(high_right, rhu),
                },
            }),
            Test::Time => LaneResult::Timing(match caps.time.unwrap().independent_margins {
                IndependentTiming::Gen23Minimum | IndependentTiming::Gen4Minimum => {
                    LaneTimingResult::Minimum(high_right)
                }
                IndependentTiming::Gen23Both => LaneTimingResult::Both {
                    left: low_left,
                    right: high_right,
                },
                IndependentTiming::Gen23Either => match rhu {
                    true => LaneTimingResult::Right(high_right),
                    false => LaneTimingResult::Left(low_left),
                },
                IndependentTiming::Gen4Both => LaneTimingResult::Gen4Both {
                    left: LaneResultGen4Both::new(low_left, rhu),
                    right: LaneResultGen4Both::new(high_right, rhu),
                },
            }),
        }
    }
}

/// Single value of [`LaneResult`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarginValue {
    /// Margin such as `low` or `right`, or `minimum` if this is minimum of the both sides.
    pub name: &'static str,
    /// Which eye this is. Only for Gen 4 links that return both sides.
    pub eye: Option<Eye>,
    /// Margin in either `mV` or `UI`.
    pub value: f64,
    /// The margin is larger than what can be tested.
    pub exceeds: bool,
}

impl LaneResult {
    /// Returns unit of the values.
    pub fn unit(&self) -> &'static str {
        match self {
            Self::Voltage(_) => "mV",
            Self::Timing(_) => "UI",
        }
    }

    /// Returns all the values regardless of what the port supports.
    pub fn values(&self) -> Vec<MarginValue> {
        let margin = |name, value: &ResultValue| {
            let (value, exceeds) = match *value {
                ResultValue::Ok(value) => (value, false),
                ResultValue::Exceeds(value) => (value, true),
            };
            MarginValue {
                name,
                eye: None,
                value,
                exceeds,
            }
        };
        let eye_margin = |name, result: &LaneResultGen4Both| {
            let (eye, value) = match result {
                LaneResultGen4Both::UpperEye(value) => (Eye::Upper, value),
                LaneResultGen4Both::LowerEye(value) => (Eye::Lower, value),
            };
            MarginValue {
                eye: Some(eye),
                ..margin(name, value)
            }
        };

        match self {
            Self::Voltage(result) => match result {
                LaneVoltageResult::Minimum(value) => vec![margin("minimum", value)],
                LaneVoltageResult::Both { low, high } => {
                    vec![margin("low", low), margin("high", high)]
                }
                LaneVoltageResult::High(value) => vec![margin("high", value)],
                LaneVoltageResult::Low(value) => vec![margin("low", value)],
                LaneVoltageResult::Gen4Both { low, high } => {
                    vec![eye_margin("low", low), eye_margin("high", high)]
                }
            },
            Self::Timing(result) => match result {
                LaneTimingResult::Minimum(value) => vec![margin("minimum", value)],
                LaneTimingResult::Both { left, right } => {
                    vec![margin("left", left), margin("right", right)]
                }
                LaneTimingResult::Right(value) => vec![margin("right", value)],
                LaneTimingResult::Left(value) => vec![margin("left", value)],
                LaneTimingResult::Gen4Both { left, right } => {
                    vec![eye_margin("left", left), eye_margin("right", right)]
                }
            },
        }
    }
}

/// Results returned from a receiver lane margining operation.
///
/// These are returned from [`Margining::run()`] after successful execution.
#[derive(Debug)]
pub struct Results {
    mode: Mode,
    result: [u32; 5],
    caps: Caps,
    test: Test,
    lanes: Lanes,
    rhu: bool,
    voltage_ratio: f64,
    time_ratio: f64,
}

impl Results {
    fn new(caps: &Caps, mode: &Mode, values: [u32; 5]) -> Result<Self> {
        let voltage_ratio = match caps.optional_voltage {
            Some(optional) if usb4::margin::hw_res_0::OptionalVoltage::get_bit(&values) => {
                optional.max_offset / optional.steps as f64
            }
            _ => caps.max_voltage_offset / caps.voltage_steps as f64,
        };

        let test = if usb4::margin::hw_res_0::Time::get_bit(&values) {
            Test::Time
        } else {
            Test::Voltage
        };

        let lanes = match usb4::margin::hw_res_0::LaneSelect::get_field(&values) {
            0 => Lanes::Lane0,
            1 => Lanes::Lane1,
            2 => Lanes::Lane2,
            7 => Lanes::All,
            lanes => return Err(invalid_data(format!("unsupported lanes: {lanes:#x}"))),
        };

        let time_ratio = match caps.time {
            Some(time) => time.max_offset / time.steps as f64,
            None if test == Test::Time => {
                return Err(invalid_data("time margins without the capability"));
            }
            None => 0.0,
        };

        let rhu = usb4::margin::hw_res_0::RHU::get_bit(&values);

        Ok(Self {
            mode: mode.clone(),
            result: values,
            caps: *caps,
            lanes,
            test,
            rhu,
            voltage_ratio,
            time_ratio,
        })
    }

    fn to_margin(&self, value: u32) -> f64 {
        match self.test {
            Test::Time => value as f64 * self.time_ratio,
            Test::Voltage => value as f64 * self.voltage_ratio,
        }
    }

    fn result_value(&self, lane: Lanes, rhu: bool) -> ResultValue {
        use usb4::margin::hw_res_1::*;
        use usb4::margin::hw_res_2::*;
        let (margin_value, exceeds) = match (lane, rhu) {
            (Lanes::Lane0, false) => (
                LowLeftMarginRX0::get_field(&self.result),
                LowLeftExceedsRX0::get_bit(&self.result),
            ),
            (Lanes::Lane0, true) => (
                HighRightMarginRX0::get_field(&self.result),
                HighRightExceedsRX0::get_bit(&self.result),
            ),
            (Lanes::Lane1, false) => (
                LowLeftMarginRX1::get_field(&self.result),
                LowLeftExceedsRX1::get_bit(&self.result),
            ),
            (Lanes::Lane1, true) => (
                HighRightMarginRX1::get_field(&self.result),
                HighRightExceedsRX1::get_bit(&self.result),
            ),
            (Lanes::Lane2, false) => (
                LowLeftMarginRX2::get_field(&self.result),
                LowLeftExceedsRX2::get_bit(&self.result),
            ),
            (Lanes::Lane2, true) => (
                HighRightMarginRX2::get_field(&self.result),
                HighRightExceedsRX2::get_bit(&self.result),
            ),
            (Lanes::All, _) => unreachable!("not a single lane"),
        };
        ResultValue::new(self.to_margin(margin_value), exceeds)
    }

    /// Returns margins of each lane that was tested with hardware margining.
    ///
    /// The values are in either `mV` or `UI` depending on the test. If all the lanes were tested,
    /// the last one is only there if the link is asymmetric with 3 receivers.
    pub fn margins(&self) -> [Option<LaneResult>; 3] {
        let handle_lane = |l: Lanes| {
            // Without the third receiver there are no results for it.
            let is_tested = self.mode == Mode::Hardware
                && self.lanes.intersects_with(l)
                && (l != Lanes::Lane2 || self.lanes == Lanes::Lane2 || self.result[2] != 0);
            is_tested.then(|| {
                LaneResult::new(
                    &self.caps,
                    self.test,
                    self.rhu,
                    self.result_value(l, false),
                    self.result_value(l, true),
                )
            })
        };
        [
            handle_lane(Lanes::Lane0),
            handle_lane(Lanes::Lane1),
            handle_lane(Lanes::Lane2),
        ]
    }

    /// Returns error counters of each lane that was tested with software margining.
    ///
    /// If all the lanes were tested, the last one is only there if it has errors. It is only used
    /// with asymmetric links that have 3 receivers.
    pub fn errors(&self) -> [Option<u32>; 3] {
        let counters = [
            usb4::margin::sw_err::RX0::get_field(&self.result),
            usb4::margin::sw_err::RX1::get_field(&self.result),
            usb4::margin::sw_err::RX2::get_field(&self.result),
        ];
        let lanes = [Lanes::Lane0, Lanes::Lane1, Lanes::Lane2];

        std::array::from_fn(|i| {
            let mut errors = counters[i];
            // The rest of the bits are in a separate double word for each lane.
            if self.caps.extended_error_counter {
                errors |= (self.result[i + 2] & 0xfff) << 4;
            }
            let is_tested = self.mode == Mode::Software
                && self.lanes.intersects_with(lanes[i])
                && (lanes[i] != Lanes::Lane2 || self.lanes == Lanes::Lane2 || errors != 0);
            is_tested.then_some(errors)
        })
    }
}

/// Main interface to margining.
///
/// Each entity (USB4 port, retimer) that is capable of running receiver lane margining can be
/// presented by this object.
///
/// # Examples
/// ```no_run
/// # use std::io;
/// use tbtools::Address;
/// use tbtools::margining::Margining;
///
/// # fn main() -> io::Result<()> {
/// // Run margining on host router, first USB4 port.
/// let address = Address::Adapter { domain: 0, route: 0, adapter: 1 };
/// let mut margining = Margining::new(&address)?;
///
/// // Do additional configuration according to margining.caps().
/// // ...
///
/// let results = margining.run()?;
/// // Parse results.
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Margining {
    caps: Caps,
    margin: Option<Margin>,
    mode: Mode,
    ber_level_contour: Option<u32>,
    voltage_time_offset: Option<u32>,
    error_counter: Option<ErrorCounter>,
    dwell_time: Option<u32>,
    optional_voltage_offset: Option<bool>,
    eye: Option<Eye>,
    lanes: Lanes,
    test: Test,
    path: PathBuf,
}

impl Margining {
    /// Returns the capabilities of the USB4 port or retimer.
    pub fn caps(&self) -> Caps {
        self.caps
    }

    /// Returns current BER level contour value.
    ///
    /// This is `None` if hardware margining is not supported, or if the current mode was software
    /// when this was created. The kernel uses its current value then, unless a new one is set.
    pub fn ber_level_contour(&self) -> Option<u32> {
        self.ber_level_contour
    }

    /// Sets new BER level contour value.
    pub fn set_ber_level_contour(&mut self, ber_level_contour: u32) {
        self.ber_level_contour = Some(ber_level_contour)
    }

    /// Returns the offset used in software margining, in voltage or time steps.
    ///
    /// This and the other settings of software margining are `None` if it is not supported, or if
    /// the current mode was hardware when this was created. The kernel uses its current values then,
    /// unless new ones are set.
    pub fn voltage_time_offset(&self) -> Option<u32> {
        self.voltage_time_offset
    }

    /// Sets the offset used in software margining.
    ///
    /// Maximum is the number of steps in the capabilities, depending on the test.
    pub fn set_voltage_time_offset(&mut self, offset: u32) {
        self.voltage_time_offset = Some(offset)
    }

    /// Returns what is done to the error counters in software margining.
    ///
    /// `None` runs the whole test.
    pub fn error_counter(&self) -> Option<ErrorCounter> {
        self.error_counter
    }

    /// Sets what is done to the error counters in software margining.
    ///
    /// By default the counters are cleared before the test. Use this only if they need to be
    /// controlled separately. The kernel stops the counters after [`ErrorCounter::Start`], but
    /// [`ErrorCounter::Clear`] can leave them running. `None` goes back to running the whole test.
    pub fn set_error_counter(&mut self, error_counter: Option<ErrorCounter>) {
        self.error_counter = error_counter
    }

    /// Returns how long software margining is run in `ms`.
    pub fn dwell_time(&self) -> Option<u32> {
        self.dwell_time
    }

    /// Sets how long software margining is run in `ms`.
    ///
    /// The kernel limits this, so check [`dwell_time()`](Self::dwell_time) after the test.
    pub fn set_dwell_time(&mut self, dwell_time: u32) {
        self.dwell_time = Some(dwell_time)
    }

    /// Is the optional voltage range used. Returns `None` if it is not supported.
    pub fn optional_voltage_offset(&self) -> Option<bool> {
        self.optional_voltage_offset
    }

    /// Selects between the mandatory and the optional voltage range.
    pub fn set_optional_voltage_offset(&mut self, enable: bool) {
        self.optional_voltage_offset = Some(enable)
    }

    /// Returns the eye that is tested. This is `None` if the link is not Gen 4.
    pub fn eye(&self) -> Option<Eye> {
        self.eye
    }

    /// Sets the eye to be tested.
    pub fn set_eye(&mut self, eye: Eye) {
        self.eye = Some(eye)
    }

    /// Returns the lanes currently used for margining.
    pub fn lanes(&self) -> Lanes {
        self.lanes
    }

    /// Sets lanes to be used for margining.
    pub fn set_lanes(&mut self, lanes: Lanes) {
        self.lanes = lanes
    }

    /// Returns currently selected margin.
    pub fn margin(&self) -> Option<Margin> {
        if let Some(margin) = &self.margin {
            return Some(margin.clone());
        }
        None
    }

    /// Selects margin.
    pub fn set_margin(&mut self, margin: &Margin) {
        self.margin = Some(margin.clone())
    }

    /// Returns current margining mode.
    pub fn mode(&self) -> Mode {
        self.mode.clone()
    }

    /// Sets current margining mode.
    pub fn set_mode(&mut self, mode: &Mode) {
        self.mode = mode.clone()
    }

    /// Returns `true` if current mode is hardware margining.
    pub fn is_hardware(&self) -> bool {
        self.mode == Mode::Hardware
    }

    /// Returns `true` if current mode is software margining.
    pub fn is_software(&self) -> bool {
        !self.is_hardware()
    }

    /// Returns which "test" is selected.
    pub fn test(&self) -> Test {
        self.test
    }

    /// Returns `true` if time margining is currently selected.
    pub fn is_time(&self) -> bool {
        self.test == Test::Time
    }

    /// Sets desired margining "test".
    ///
    /// If one side is selected with [`set_margin()`](Self::set_margin) it changes to the
    /// corresponding one of this test.
    pub fn set_test(&mut self, test: &Test) {
        self.test = *test;
        self.margin = self.margin.take().map(|margin| match (test, margin) {
            (Test::Voltage, Margin::Left) => Margin::Low,
            (Test::Voltage, Margin::Right) => Margin::High,
            (Test::Time, Margin::Low) => Margin::Left,
            (Test::Time, Margin::High) => Margin::Right,
            (_, margin) => margin,
        });
    }

    /// The kernel uses the maximum if the offset is too large, so check it here.
    fn check_offset(&self) -> Result<()> {
        let Some(offset) = self.voltage_time_offset else {
            return Ok(());
        };
        let max = match (self.test, self.caps.optional_voltage, self.caps.time) {
            (Test::Time, _, time) => time.map_or(0, |time| time.steps),
            (Test::Voltage, Some(optional), _) if self.optional_voltage_offset == Some(true) => {
                optional.steps
            }
            (Test::Voltage, ..) => self.caps.voltage_steps,
        };
        if offset > max {
            return Err(invalid_input(format!(
                "offset {offset} is too large, maximum is {max}"
            )));
        }
        Ok(())
    }

    /// Runs margining according to the configured settings.
    ///
    /// Returns [`Results`] object if the test succeeded. If there was an error a [`Result`] is
    /// returned instead. This function can be called several times, changing parameters if needed.
    pub fn run(&mut self) -> Result<Results> {
        if self.is_software() {
            self.check_offset()?;
        }

        // The rest depend on this. For example the BER level contour is only accessible in the
        // hardware mode.
        write_mode(&self.path, &self.mode)?;
        write_lanes(&self.path, &self.lanes)?;
        write_test(&self.path, &self.test)?;

        let write = |attr, value: Option<String>| match value {
            Some(value) => write_attr(&self.path, attr, &value),
            None => Ok(()),
        };

        write(
            MARGINING_MARGIN,
            self.margin.as_ref().map(Margin::to_string),
        )?;
        write(MARGINING_EYE, self.eye.map(|eye| eye.to_string()))?;
        write(
            MARGINING_OPTIONAL_VOLTAGE_OFFSET,
            self.optional_voltage_offset
                .map(|enable| u32::from(enable).to_string()),
        )?;

        if self.is_hardware() {
            write(
                MARGINING_BER_LEVEL_CONTOUR,
                self.ber_level_contour.map(|level| level.to_string()),
            )?;
        } else {
            // Limits of this depend on the test and the voltage range.
            write(
                MARGINING_VOLTAGE_TIME_OFFSET,
                self.voltage_time_offset.map(|offset| offset.to_string()),
            )?;
            if let Some(dwell_time) = self.dwell_time {
                write_attr(&self.path, MARGINING_DWELL_TIME, &dwell_time.to_string())?;
                self.dwell_time = Some(read_number(&self.path, MARGINING_DWELL_TIME)?);
            }
        }

        if self.is_software() {
            let error_counters = match self.error_counter {
                Some(error_counter) => vec![error_counter],
                // Starting continues from the previous value so clear the counters first. This
                // also enables them so they need to be stopped before the test. The kernel stops
                // them after it.
                None if self.path.join(MARGINING_ERROR_COUNTER).exists() => {
                    vec![ErrorCounter::Clear, ErrorCounter::Stop, ErrorCounter::Start]
                }
                // Older kernels always do all this.
                None => vec![],
            };
            if let Some((last, first)) = error_counters.split_last() {
                for error_counter in first {
                    write_attr(
                        &self.path,
                        MARGINING_ERROR_COUNTER,
                        &error_counter.to_string(),
                    )?;
                    write_attr(&self.path, MARGINING_RUN, "1")?;
                }
                write_attr(&self.path, MARGINING_ERROR_COUNTER, &last.to_string())?;
            }
        }

        // Start the test
        write_attr(&self.path, MARGINING_RUN, "1")?;

        // Read back results
        let results = read_results(&self.path)?;
        Results::new(&self.caps, &self.mode, results)
    }

    /// Attaches margining to a given USB4 port or retimer.
    pub fn new(address: &Address) -> Result<Self> {
        let no_device = || Error::new(ErrorKind::NotFound, "no such device");
        let mut device = find_device(address)?.ok_or_else(no_device)?;
        let mut path_buf = debugfs::path_buf()?;
        let speed: Speed;

        match address {
            Address::Adapter {
                domain,
                route,
                adapter,
            } => {
                path_buf.push(format!("{domain}-{route:x}"));
                path_buf.push(format!("port{adapter}"));

                device.read_adapters()?;

                if let Some(adapter) = device.adapter(*adapter) {
                    speed = adapter.link_speed();
                } else {
                    return Err(Error::from(ErrorKind::InvalidData));
                }
            }
            Address::Retimer {
                domain,
                route,
                adapter,
                index,
            } => {
                path_buf.push(format!("{domain}-{route:x}:{adapter}.{index}"));

                let mut parent = find_device(&Address::Router {
                    domain: *domain,
                    route: *route,
                })?
                .ok_or_else(no_device)?;

                parent.read_adapters()?;

                if let Some(adapter) = parent.adapter(*adapter) {
                    speed = adapter.link_speed();
                } else {
                    return Err(Error::from(ErrorKind::InvalidData));
                }
            }
            _ => return Err(Error::from(ErrorKind::InvalidData)),
        }

        path_buf.push(MARGINING_DIR);
        Self::with_path(path_buf, speed)
    }

    fn with_path(path_buf: PathBuf, speed: Speed) -> Result<Self> {
        let path = path_buf.as_path();
        let caps = match Caps::with_path(path, speed) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                eprintln!("{MARGINING_HELP}");
                Err(err)
            }
            Err(err) => Err(err),
            Ok(caps) => Ok(caps),
        }?;

        if !caps.is_supported() {
            return Err(Error::from(ErrorKind::Unsupported));
        }

        let mode = read_mode(path)?;
        let ber_level_contour = if mode == Mode::Hardware {
            Some(read_ber_level_contour(path)?)
        } else {
            None
        };
        let margin = if (caps.independent_voltage_margins == IndependentVoltage::Gen23Either)
            || caps
                .time
                .is_some_and(|time| time.independent_margins == IndependentTiming::Gen23Either)
        {
            Some(read_margin(path)?)
        } else {
            None
        };

        let (voltage_time_offset, dwell_time) = if mode == Mode::Software {
            (
                optional(read_number(path, MARGINING_VOLTAGE_TIME_OFFSET))?,
                optional(read_number(path, MARGINING_DWELL_TIME))?,
            )
        } else {
            (None, None)
        };
        let optional_voltage_offset =
            optional(read_number(path, MARGINING_OPTIONAL_VOLTAGE_OFFSET))?.map(|value| value != 0);
        let eye = optional(read_select(path, MARGINING_EYE))?;

        let test = read_test(path)?;
        let lanes = read_lanes(path)?;

        Ok(Margining {
            caps,
            margin,
            mode,
            ber_level_contour,
            voltage_time_offset,
            error_counter: None,
            dwell_time,
            optional_voltage_offset,
            eye,
            lanes,
            test,
            path: path_buf,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Offset is 74 mV in 37 steps so 2 mV each.
    const VOLTAGE: u32 = 37 << 6;
    // Offset is 0.2 UI in 20 steps.
    const TIME: u32 = 20 << 11;

    const TIME_TEST: u32 = 1 << 3;
    const RHU: u32 = 1 << 4;
    const ALL: u32 = 7;

    // Steps are high/right 10 and 12, and low/left 11 and 13. The last one exceeds the maximum.
    const LANES: u32 = 10 | 11 << 8 | 12 << 16 | (13 | 0x80) << 24;

    fn gen3(indp: u32) -> Caps {
        let cap = 0x1 | 1 << 5 | VOLTAGE | indp << 3;
        Caps::new([cap, TIME | indp << 9, 0], Speed::Gen3).unwrap()
    }

    fn gen4(indp: u32) -> Caps {
        // Offset is 74 / 2 mV in 37 steps so 1 mV each. Time steps are not Gen 4 specific.
        let cap = 0x1 | 1 << 2 | 37 << 9 | indp << 16 | indp << 18;
        Caps::new([0, TIME, cap], Speed::Gen4).unwrap()
    }

    fn margins(caps: &Caps, selected: u32, rx2: u32) -> Vec<String> {
        Results::new(caps, &Mode::Hardware, [selected, LANES, rx2, 0, 0])
            .unwrap()
            .margins()
            .iter()
            .flatten()
            .map(|lane| format!("{lane:.2?}"))
            .collect()
    }

    #[test]
    fn minimum() {
        assert_eq!(
            margins(&gen3(0), ALL, 0),
            ["Voltage(Minimum(Ok(20.00)))", "Voltage(Minimum(Ok(24.00)))"]
        );
        assert_eq!(
            margins(&gen3(0), ALL | TIME_TEST, 0),
            ["Timing(Minimum(Ok(0.10)))", "Timing(Minimum(Ok(0.12)))"]
        );
        assert_eq!(
            margins(&gen4(0), ALL, 14),
            [
                "Voltage(Minimum(Ok(10.00)))",
                "Voltage(Minimum(Ok(12.00)))",
                "Voltage(Minimum(Ok(14.00)))"
            ]
        );
    }

    #[test]
    fn either() {
        assert_eq!(margins(&gen3(1), 0, 0), ["Voltage(Low(Ok(22.00)))"]);
        assert_eq!(margins(&gen3(1), RHU, 0), ["Voltage(High(Ok(20.00)))"]);
        assert_eq!(margins(&gen3(1), 1, 0), ["Voltage(Low(Exceeds(26.00)))"]);
        assert_eq!(
            margins(&gen3(1), 1 | RHU | TIME_TEST, 0),
            ["Timing(Right(Ok(0.12)))"]
        );
    }

    #[test]
    fn both() {
        assert_eq!(
            margins(&gen3(2), ALL, 0),
            [
                "Voltage(Both { low: Ok(22.00), high: Ok(20.00) })",
                "Voltage(Both { low: Exceeds(26.00), high: Ok(24.00) })"
            ]
        );
        assert_eq!(
            margins(&gen3(2), TIME_TEST, 0),
            ["Timing(Both { left: Ok(0.11), right: Ok(0.10) })"]
        );
        assert_eq!(
            margins(&gen4(1), RHU, 0),
            ["Voltage(Gen4Both { low: UpperEye(Ok(11.00)), high: UpperEye(Ok(10.00)) })"]
        );
        assert_eq!(
            margins(&gen4(1), TIME_TEST, 0),
            ["Timing(Gen4Both { left: LowerEye(Ok(0.11)), right: LowerEye(Ok(0.10)) })"]
        );
    }

    #[test]
    fn invalid() {
        let kind = |result: Result<Caps>| result.unwrap_err().kind();
        assert_eq!(
            kind(Caps::new([3 << 3, 0, 0], Speed::Gen3)),
            ErrorKind::InvalidData
        );
        assert_eq!(
            kind(Caps::new([0, 0, 2 << 16], Speed::Gen4)),
            ErrorKind::InvalidData
        );

        // No such lane, and no time margining.
        assert!(Results::new(&gen3(0), &Mode::Hardware, [5, LANES, 0, 0, 0]).is_err());
        let caps = Caps::new([1 | VOLTAGE, 0, 0], Speed::Gen3).unwrap();
        assert!(Results::new(&caps, &Mode::Hardware, [TIME_TEST, LANES, 0, 0, 0]).is_err());

        assert!("sideways".parse::<Margin>().is_err());
    }

    #[test]
    fn optional_voltage() {
        // Optional range is 74 + 2 * 38 = 150 mV in 50 steps so 3 mV each.
        let cap = 0x1 | VOLTAGE | 1 << 19 | 50 << 20;
        let caps = Caps::new([cap, 38, 0], Speed::Gen3).unwrap();
        assert_eq!(margins(&caps, 0, 0), ["Voltage(Minimum(Ok(20.00)))"]);
        assert_eq!(margins(&caps, 1 << 10, 0), ["Voltage(Minimum(Ok(30.00)))"]);
    }

    #[test]
    fn errors() {
        let errors = |cap: u32, values| {
            let caps = Caps::new([0x2 | VOLTAGE | cap, 0, 0], Speed::Gen3).unwrap();
            Results::new(&caps, &Mode::Software, values)
                .unwrap()
                .errors()
        };
        assert_eq!(errors(0, [ALL, 0x21, 0, 0, 0]), [Some(1), Some(2), None]);
        assert_eq!(errors(0, [1, 0x20, 0, 0, 0]), [None, Some(2), None]);
        assert_eq!(errors(0, [2, 0, 0, 0, 0]), [None, None, Some(0)]);
        assert_eq!(
            errors(1 << 28, [ALL, 0x21, 1, 0, 0]),
            [Some(0x11), Some(2), None]
        );
    }

    #[test]
    fn settings() {
        let dir = std::env::temp_dir().join(format!("tbtools-margining-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let set = |attr: &str, value: &str| std::fs::write(dir.join(attr), value).unwrap();
        // These are not truncated when written so only check the first line.
        let get = |attr: &str| {
            let value = read_attr(&dir, attr).unwrap();
            value.lines().next().unwrap_or_default().to_string()
        };

        // Both modes, and one side at a time.
        set(
            "caps",
            &format!(
                "0x{:08x}\n0x{:08x}\n0x0\n",
                0x3 | 1 << 3 | 1 << 5 | VOLTAGE,
                TIME | 1 << 9
            ),
        );
        set("mode", "[software] hardware\n");
        set("lanes", "[0] 1\n");
        set("test", "[voltage] time\n");
        set("margin", "[low] high\n");
        set("results", "0x0\n0x3\n");
        set("run", "");
        set("voltage_time_offset", "0\n");
        set("error_counter", "nop [clear] start stop\n");
        set("dwell_time", "100\n");
        set("ber_level_contour", "");

        let mut margining = Margining::with_path(dir.clone(), Speed::Gen3).unwrap();
        assert!(margining.is_software());
        assert_eq!(margining.ber_level_contour(), None);
        assert_eq!(margining.error_counter(), None);
        assert_eq!(margining.optional_voltage_offset(), None);
        assert_eq!(margining.eye(), None);

        margining.set_test(&Test::Time);
        margining.set_dwell_time(250);
        margining.set_voltage_time_offset(21);
        assert_eq!(margining.run().unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(get("run"), "");

        margining.set_voltage_time_offset(20);
        assert_eq!(margining.run().unwrap().errors(), [Some(3), None, None]);
        assert_eq!(get("mode"), "software");
        assert_eq!(get("test"), "time");
        assert_eq!(get("margin"), "left");
        assert_eq!(get("voltage_time_offset"), "20");
        assert_eq!(get("error_counter"), "start");
        assert_eq!(margining.dwell_time(), Some(250));
        assert_eq!(get("run"), "1");

        margining.set_error_counter(Some(ErrorCounter::Stop));
        margining.run().unwrap();
        assert_eq!(get("error_counter"), "stop");
        margining.set_error_counter(None);
        margining.run().unwrap();
        assert_eq!(get("error_counter"), "start");

        margining.set_mode(&Mode::Hardware);
        margining.set_ber_level_contour(4);
        margining.run().unwrap();
        assert_eq!(get("mode"), "hardware");
        assert_eq!(get("ber_level_contour"), "4");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn values() {
        let results = Results::new(
            &gen4(1),
            &Mode::Hardware,
            [ALL | RHU | TIME_TEST, LANES, 0, 0, 0],
        )
        .unwrap();
        let [_, Some(lane), None] = results.margins() else {
            panic!("wrong lanes");
        };
        assert_eq!(lane.unit(), "UI");
        let values: Vec<_> = lane
            .values()
            .iter()
            .map(|v| (v.name, v.eye, format!("{:.2}", v.value), v.exceeds))
            .collect();
        assert_eq!(
            values,
            [
                ("left", Some(Eye::Upper), "0.13".to_string(), true),
                ("right", Some(Eye::Upper), "0.12".to_string(), false)
            ]
        );
    }
}
