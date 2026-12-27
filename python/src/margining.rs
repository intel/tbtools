// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{to_dict, to_py_err};
use pyo3::{prelude::*, types::PyDict};
use std::collections::BTreeMap;
use tb::margining;

/// One margin of a lane.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct LaneMargin {
    /// Lane number.
    lane: usize,
    /// One of "low", "high", "left", "right" or "minimum" if this is minimum of the both sides.
    margin: &'static str,
    /// Either "lower" or "upper". None if this is not a Gen 4 link, or if it is minimum of these.
    eye: Option<String>,
    value: f64,
    /// Either "mV" or "UI".
    unit: &'static str,
    /// True if the margin is larger than what can be tested.
    exceeds: bool,
}

#[pymethods]
impl LaneMargin {
    fn __repr__(&self) -> String {
        let eye = self.eye.as_ref().map(|eye| format!("{eye} eye "));
        format!(
            "<LaneMargin lane {} {}{} {:.2} {}{}>",
            self.lane,
            eye.unwrap_or_default(),
            self.margin,
            self.value,
            self.unit,
            if self.exceeds { " exceeds" } else { "" }
        )
    }
}

/// Results of receiver lane margining.
#[pyclass(frozen, get_all, module = "tbtools")]
pub struct MarginingResults {
    /// Margins found by hardware margining. Empty with software margining.
    margins: Vec<LaneMargin>,
    /// Number of errors of each lane with software margining. Empty with hardware margining.
    errors: BTreeMap<usize, u32>,
}

impl From<margining::Results> for MarginingResults {
    fn from(results: margining::Results) -> Self {
        let mut margins = Vec::new();
        for (lane, result) in results.margins().iter().enumerate() {
            let Some(result) = result else { continue };
            margins.extend(result.values().into_iter().map(|margin| LaneMargin {
                lane,
                margin: margin.name,
                eye: margin.eye.map(|eye| eye.to_string()),
                value: margin.value,
                unit: result.unit(),
                exceeds: margin.exceeds,
            }));
        }

        let errors = results.errors().into_iter().enumerate();
        Self {
            margins,
            errors: errors.filter_map(|(lane, n)| Some((lane, n?))).collect(),
        }
    }
}

#[pymethods]
impl MarginingResults {
    fn __repr__(&self) -> String {
        if self.margins.is_empty() {
            format!("<MarginingResults errors={:?}>", self.errors)
        } else {
            format!("<MarginingResults {} margins>", self.margins.len())
        }
    }
}

/// Receiver lane margining of a USB4 port or a retimer.
///
/// Changed settings are used when run() is called the next time. The kernel shares them with the
/// other users of the same port.
///
///     margining = adapter.margining()
///     margining.mode = "hardware"
///     margining.test = "voltage"
///     for margin in margining.run().margins:
///         print(margin.lane, margin.margin, margin.value, margin.unit)
#[pyclass(module = "tbtools")]
pub struct Margining(margining::Margining);

impl Margining {
    pub fn new(inner: margining::Margining) -> Self {
        Self(inner)
    }
}

fn parse<T: std::str::FromStr<Err = std::io::Error>>(value: &str) -> PyResult<T> {
    value.parse().map_err(to_py_err)
}

#[pymethods]
impl Margining {
    /// What the port or retimer supports, as a dictionary.
    #[getter]
    fn caps<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        to_dict(py, &self.0.caps())
    }

    /// Either "hardware" or "software".
    #[getter]
    fn mode(&self) -> String {
        self.0.mode().to_string()
    }

    #[setter]
    fn set_mode(&mut self, mode: &str) -> PyResult<()> {
        self.0.set_mode(&parse(mode)?);
        Ok(())
    }

    /// Either "voltage" or "time".
    #[getter]
    fn test(&self) -> String {
        self.0.test().to_string()
    }

    #[setter]
    fn set_test(&mut self, test: &str) -> PyResult<()> {
        self.0.set_test(&parse(test)?);
        Ok(())
    }

    /// One of "0", "1", "2" or "all".
    #[getter]
    fn lanes(&self) -> String {
        self.0.lanes().to_string()
    }

    #[setter]
    fn set_lanes(&mut self, lanes: &str) -> PyResult<()> {
        self.0.set_lanes(parse(lanes)?);
        Ok(())
    }

    /// Side that is tested, "low" or "high" for voltage and "left" or "right" for time.
    ///
    /// None if all of them are tested at the same time.
    #[getter]
    fn margin(&self) -> Option<String> {
        self.0.margin().map(|margin| margin.to_string())
    }

    #[setter]
    fn set_margin(&mut self, margin: &str) -> PyResult<()> {
        self.0.set_margin(&parse(margin)?);
        Ok(())
    }

    /// Either "lower" or "upper". None if the link is not Gen 4.
    #[getter]
    fn eye(&self) -> Option<String> {
        self.0.eye().map(|eye| eye.to_string())
    }

    #[setter]
    fn set_eye(&mut self, eye: &str) -> PyResult<()> {
        self.0.set_eye(parse(eye)?);
        Ok(())
    }

    /// BER level contour of hardware margining, see the limits in caps.
    ///
    /// None if the kernel was using the other mode. This applies to the settings of software
    /// margining too. The kernel uses its current value then, unless a new one is set.
    #[getter]
    fn ber_level_contour(&self) -> Option<u32> {
        self.0.ber_level_contour()
    }

    #[setter]
    fn set_ber_level_contour(&mut self, level: u32) {
        self.0.set_ber_level_contour(level);
    }

    /// Offset in steps for software margining, see the limits in caps.
    #[getter]
    fn voltage_time_offset(&self) -> Option<u32> {
        self.0.voltage_time_offset()
    }

    #[setter]
    fn set_voltage_time_offset(&mut self, offset: u32) {
        self.0.set_voltage_time_offset(offset);
    }

    /// One of "nop", "clear", "start" or "stop" to do only that in software margining.
    ///
    /// None, the default, clears the counters and runs the whole test. "clear" can leave the
    /// counters running.
    #[getter]
    fn error_counter(&self) -> Option<String> {
        self.0.error_counter().map(|counter| counter.to_string())
    }

    #[setter]
    fn set_error_counter(&mut self, error_counter: Option<&str>) -> PyResult<()> {
        self.0
            .set_error_counter(error_counter.map(parse).transpose()?);
        Ok(())
    }

    /// How long software margining is run in milliseconds. The kernel limits this.
    #[getter]
    fn dwell_time(&self) -> Option<u32> {
        self.0.dwell_time()
    }

    #[setter]
    fn set_dwell_time(&mut self, dwell_time: u32) {
        self.0.set_dwell_time(dwell_time);
    }

    /// True if the optional voltage range is used. None if it is not supported.
    #[getter]
    fn optional_voltage_offset(&self) -> Option<bool> {
        self.0.optional_voltage_offset()
    }

    #[setter]
    fn set_optional_voltage_offset(&mut self, enable: bool) {
        self.0.set_optional_voltage_offset(enable);
    }

    /// Runs margining with the current settings.
    ///
    /// Time margining can cause errors on the link if it is destructive, see caps.
    fn run(&mut self, py: Python<'_>) -> PyResult<MarginingResults> {
        py.detach(|| self.0.run())
            .map(MarginingResults::from)
            .map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        format!("<Margining {} {}>", self.0.mode(), self.0.test())
    }
}
