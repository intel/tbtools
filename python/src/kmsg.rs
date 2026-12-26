// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{to_py_err, trace::seconds};
use pyo3::prelude::*;
use tb::kmsg::{self, Message};

/// Kernel log message.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct LogMessage {
    /// Seconds since the system was booted.
    timestamp: f64,
    /// Log level from 0 (emergency) to 7 (debug) if known.
    level: Option<u8>,
    text: String,
}

#[pymethods]
impl LogMessage {
    fn __repr__(&self) -> String {
        format!("<LogMessage [{:.6}] {}>", self.timestamp, self.text)
    }
}

pub fn wrap(messages: &[Message]) -> Vec<LogMessage> {
    messages
        .iter()
        .map(|message| LogMessage {
            timestamp: seconds(message.timestamp().tv_sec(), message.timestamp().tv_usec()),
            level: message.level(),
            text: message.text().to_string(),
        })
        .collect()
}

/// Access the kernel log.
///
/// Everything else than read() needs root.
#[pymodule(name = "kmsg")]
pub mod kmsg_module {
    use super::{LogMessage, kmsg, to_py_err, wrap};
    use pyo3::prelude::*;
    use std::path::PathBuf;

    /// Reads messages from a file that has output of dmesg.
    #[pyfunction]
    fn read(path: PathBuf) -> PyResult<Vec<LogMessage>> {
        kmsg::read(&path).map(|m| wrap(&m)).map_err(to_py_err)
    }

    /// Returns all the messages that are currently in the kernel log.
    #[pyfunction]
    fn live(py: Python<'_>) -> PyResult<Vec<LogMessage>> {
        py.detach(|| kmsg::live().map(|m| wrap(&m)))
            .map_err(to_py_err)
    }

    /// Returns True if debug messages of the Thunderbolt/USB4 driver are enabled.
    #[pyfunction]
    fn debug_enabled() -> PyResult<bool> {
        kmsg::debug_enabled().map_err(to_py_err)
    }

    /// Enables or disables debug messages of the Thunderbolt/USB4 driver.
    #[pyfunction]
    #[pyo3(signature = (enable=true))]
    fn enable_debug(enable: bool) -> PyResult<()> {
        kmsg::enable_debug(enable).map_err(to_py_err)
    }

    #[pymodule_init]
    fn init(module: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::register_submodule(module, "tbtools.kmsg")
    }
}
