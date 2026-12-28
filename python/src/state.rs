// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{
    device::{Device, find_with},
    kmsg::{self, LogMessage},
    to_py_err,
    trace::{PortOperation, RouterOperation, TraceEntry, entries, operations},
    tunnel::{self, Tunnel},
};
use pyo3::prelude::*;
use std::{fs::File, io, path::PathBuf};
use tb::state::{self, CaptureOptions};

/// State of a system saved with write(), "tbdump --export" or tbman.
///
/// The devices work in the same way as the live ones, but writing fails.
#[pyclass(frozen, module = "tbtools")]
pub struct State(state::State);

#[pymethods]
impl State {
    /// Reads saved state from a file.
    #[staticmethod]
    fn read(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        py.detach(|| state::State::read(&path))
            .map(Self)
            .map_err(to_py_err)
    }

    /// Parses saved state that is already in memory, see to_json().
    #[staticmethod]
    fn parse(py: Python<'_>, contents: &str) -> PyResult<Self> {
        py.detach(|| state::State::parse(contents))
            .map(Self)
            .map_err(to_py_err)
    }

    /// Reads state of all the devices of this system.
    ///
    /// Needs root and debugfs, see mount_debugfs(). This may take several seconds. The rest are left
    /// out by default: sideband registers, contents of the trace buffer and the kernel log. See
    /// errors for what could not be read.
    #[staticmethod]
    #[pyo3(signature = (*, sideband=false, trace=false, dmesg=false))]
    fn capture(py: Python<'_>, sideband: bool, trace: bool, dmesg: bool) -> PyResult<Self> {
        py.detach(|| {
            if trace {
                tb::trace::mount()?;
            }
            state::State::capture_with(&CaptureOptions {
                sideband,
                trace,
                dmesg,
            })
        })
        .map(Self)
        .map_err(to_py_err)
    }

    /// Writes the state to a file. If the file exists it is overwritten.
    ///
    /// The file may include sensitive data so check it before sharing.
    fn write(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        py.detach(|| self.0.write(File::create(path)?))
            .map_err(to_py_err)
    }

    /// Returns what write() writes to the file.
    ///
    /// This may include sensitive data so check it before sharing.
    fn to_json(&self, py: Python<'_>) -> PyResult<String> {
        py.detach(|| {
            let mut contents = Vec::new();
            self.0.write(&mut contents)?;
            String::from_utf8(contents).map_err(io::Error::other)
        })
        .map_err(to_py_err)
    }

    /// Release of the kernel.
    #[getter]
    fn kernel(&self) -> &str {
        self.0.kernel()
    }

    /// Seconds since the Unix epoch when the state was saved.
    #[getter]
    fn time(&self) -> i64 {
        self.0.time()
    }

    /// Seconds since the Unix epoch when the system was booted.
    #[getter]
    fn boot_time(&self) -> Option<i64> {
        self.0.boot_time()
    }

    /// Descriptions of what could not be read when the state was saved.
    #[getter]
    fn errors(&self) -> Vec<String> {
        self.0.errors().to_vec()
    }

    /// Returns all devices, see tbtools.find_devices().
    fn find_devices(&self) -> Vec<Device> {
        self.0.devices().iter().cloned().map(Device::new).collect()
    }

    /// Returns router, XDomain, retimer or domain, see tbtools.find_device().
    #[pyo3(signature = (route=None, domain=0, *, adapter=None, index=None))]
    fn find_device(
        &self,
        route: Option<u64>,
        domain: u8,
        adapter: Option<u8>,
        index: Option<u8>,
    ) -> PyResult<Device> {
        find_with(route, domain, adapter, index, |address| {
            Ok(self.0.find_device(address).cloned())
        })
    }

    /// Returns all tunnels, see tbtools.find_tunnels().
    #[pyo3(signature = (domain=None))]
    fn find_tunnels(&self, py: Python<'_>, domain: Option<u32>) -> PyResult<Vec<Tunnel>> {
        tunnel::discover(py, self.0.devices().to_vec(), domain)
    }

    /// Returns control packets in the trace, or None if the trace was not saved.
    fn trace(&self, py: Python<'_>) -> Option<Vec<TraceEntry>> {
        py.detach(|| self.0.trace().map(entries))
    }

    /// Returns port operations in the trace, or None if the trace was not saved.
    ///
    /// These are in the order they were started. See tbtools.port_operations() for the known ones.
    fn port_operations(&self, py: Python<'_>) -> Option<Vec<PortOperation>> {
        py.detach(|| operations(&self.0)).map(|(port, _)| port)
    }

    /// Returns router operations in the trace, or None if the trace was not saved.
    ///
    /// These are in the order they were started. See tbtools.router_operations() for the known ones.
    fn router_operations(&self, py: Python<'_>) -> Option<Vec<RouterOperation>> {
        py.detach(|| operations(&self.0)).map(|(_, router)| router)
    }

    /// Returns the kernel log, or None if it was not saved.
    fn dmesg(&self) -> Option<Vec<LogMessage>> {
        self.0.dmesg().map(kmsg::wrap)
    }

    fn __repr__(&self) -> String {
        format!("<State kernel {}>", self.0.kernel())
    }
}
