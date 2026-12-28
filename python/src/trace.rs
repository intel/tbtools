// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{
    device::Device,
    register::{field, field_names, fields_dict, value_name},
    to_py_err,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::io::Read;
use tb::{
    debugfs::{BitField, BitFields, Name},
    sideband::Completion,
    state::State,
    trace::{self, RouterOperationStatus, SidebandOperationStatus, SidebandTarget},
};

// The types of these depend on the system.
pub fn seconds(sec: impl Into<i64>, usec: impl Into<i64>) -> f64 {
    sec.into() as f64 + usec.into() as f64 / 1e6
}

/// Double word of a control packet, or register whose value is in the packet.
#[pyclass(frozen, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct Field {
    name: Option<String>,
    offset: u16,
    value: u32,
    bits: Option<Vec<BitField>>,
}

impl BitFields<u32> for Field {
    fn fields(&self) -> Option<&Vec<BitField>> {
        self.bits.as_ref()
    }

    fn field_value(&self, field: &BitField) -> u32 {
        let range = field.range();
        ((u64::from(self.value) >> range.start()) & ((1u64 << range.len()) - 1)) as u32
    }
}

#[pymethods]
impl Field {
    #[getter]
    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Double word offset inside the packet, or offset of the register in the config space.
    #[getter]
    fn offset(&self) -> u16 {
        self.offset
    }

    #[getter]
    fn value(&self) -> u32 {
        self.value
    }

    /// Returns values of all the bit fields as a dictionary.
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        fields_dict(py, self)
    }

    /// Returns spec name for the value of a bit field, or None if it does not have one.
    fn value_name(&self, name: &str) -> PyResult<Option<String>> {
        value_name(self, name)
    }

    fn __getitem__(&self, name: &str) -> PyResult<u32> {
        field(self, name)
    }

    // Completes names of the fields in IPython.
    fn _ipython_key_completions_(&self) -> Vec<&str> {
        field_names(self)
    }

    fn __contains__(&self, name: &str) -> bool {
        self.has_field(name)
    }

    // Makes int() and hex() work too.
    fn __index__(&self) -> u32 {
        self.value
    }

    fn __repr__(&self) -> String {
        format!(
            "<Field {} {:#010x}>",
            self.name.as_deref().unwrap_or("unknown"),
            self.value
        )
    }
}

/// Control packet in the trace.
#[pyclass(frozen, module = "tbtools")]
pub struct TraceEntry(trace::Entry);

#[pymethods]
impl TraceEntry {
    /// Seconds since the system was booted.
    #[getter]
    fn timestamp(&self) -> f64 {
        let time = self.0.timestamp();
        seconds(time.tv_sec(), time.tv_usec())
    }

    #[getter]
    fn task(&self) -> &str {
        self.0.task()
    }

    #[getter]
    fn pid(&self) -> u32 {
        self.0.pid()
    }

    #[getter]
    fn cpu(&self) -> u16 {
        self.0.cpu()
    }

    /// Name of the trace event such as "tb_tx".
    #[getter]
    fn function(&self) -> &str {
        self.0.function()
    }

    /// Type of the packet such as "Read Request".
    #[getter]
    fn pdf(&self) -> String {
        self.0.pdf().to_string()
    }

    /// True if the driver dropped the packet.
    #[getter]
    fn dropped(&self) -> bool {
        self.0.dropped()
    }

    #[getter]
    fn domain(&self) -> u32 {
        self.0.domain_index()
    }

    #[getter]
    fn route(&self) -> u64 {
        self.0.route()
    }

    /// Adapter number, or None if the packet does not have it.
    #[getter]
    fn adapter(&self) -> Option<u8> {
        self.0.adapter_num()
    }

    /// Config space such as "Router" or "Adapter".
    #[getter]
    fn config_space(&self) -> Option<String> {
        self.0.cs().map(|cs| cs.to_string())
    }

    /// Offset in the config space.
    #[getter]
    fn offset(&self) -> Option<u16> {
        self.0.offset()
    }

    /// Contents of the packet as double words.
    #[getter]
    fn data(&self) -> &[u32] {
        self.0.data()
    }

    /// Double words of the packet with names and bit fields.
    #[getter]
    fn fields(&self) -> Vec<Field> {
        self.0
            .packet()
            .map(|packet| {
                packet
                    .fields()
                    .iter()
                    .map(|f| Field {
                        name: f.name().map(String::from),
                        offset: f.offset(),
                        value: f.value(),
                        bits: f.fields().cloned(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns the registers that are read or written, with the values in the packet.
    ///
    /// Pass the router the packet is for to get names and fields of the registers. Without it only
    /// the ones that are always in the same place have them, unless the packet is from the output
    /// of "tbtrace dump -v". For the others the name is None.
    #[pyo3(signature = (router=None))]
    fn registers(
        &self,
        py: Python<'_>,
        router: Option<PyRefMut<'_, Device>>,
    ) -> PyResult<Vec<Field>> {
        let entry = &self.0;
        let Some(packet) = entry.packet() else {
            return Ok(Vec::new());
        };
        let (Some(start), Some(address), Some(data)) =
            (packet.data_start(), packet.data_address(), packet.data())
        else {
            return Ok(Vec::new());
        };

        let mut router = router;
        let router = match &mut router {
            Some(router) => {
                let devices = std::slice::from_mut(router.inner_mut());
                let router = py
                    .detach(|| trace::find_device(devices, entry))
                    .map_err(to_py_err)?
                    .ok_or_else(|| PyValueError::new_err("the packet is for another router"))?;
                Some(router)
            }
            None => None,
        };
        let known = trace::Registers::default();

        Ok((0..)
            .zip(data)
            .map(|(i, value)| {
                let offset = address.wrapping_add(i);
                let info = trace::register_info(entry, router, &known, start + i, offset, *value);
                Field {
                    name: info.as_ref().and_then(|r| r.name()).map(String::from),
                    offset,
                    value: *value,
                    bits: info.as_ref().and_then(|r| r.fields()).cloned(),
                }
            })
            .collect())
    }

    fn __repr__(&self) -> String {
        format!(
            "<TraceEntry {:.6} {} domain {} route {:x}>",
            self.timestamp(),
            self.0.pdf(),
            self.0.domain_index(),
            self.0.route()
        )
    }
}

/// Returns the control packets in the same way as tbtrace shows them.
pub fn entries<R: Read>(mut buffer: trace::Buffer<R>) -> Vec<TraceEntry> {
    trace::skip_duplicates(buffer.records())
        .filter_map(|record| match record {
            trace::Record::Control(entry) => Some(TraceEntry(entry)),
            _ => None,
        })
        .collect()
}

/// Port operation in the trace.
///
/// The status is "success", "failed", "not supported", "timed out" or "unknown". The last one means
/// that the trace does not have the end of the operation.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
pub struct PortOperation {
    /// Name such as "GET_NVM_SECTOR_SIZE", or the opcode if it is not known.
    name: String,
    domain: u32,
    route: u64,
    /// Lane adapter of the USB4 port that was used for the operation.
    adapter: u8,
    /// Who runs the operation: "port", "link partner" or "retimer".
    target: &'static str,
    /// Index of the retimer, or None if it is not for a retimer.
    retimer: Option<u8>,
    metadata: Option<u32>,
    /// Seconds since the system was booted.
    started: f64,
    /// When it was seen completed, or running if it never completed.
    ended: f64,
    /// How many times the completion was polled.
    polls: u32,
    status: &'static str,
}

#[pymethods]
impl PortOperation {
    fn __repr__(&self) -> String {
        format!(
            "<PortOperation {:.6} {} {}>",
            self.started, self.name, self.status
        )
    }
}

/// Router operation in the trace.
///
/// The status is "success", "failed", "not supported", "timed out" or "unknown". The last one means
/// that the trace does not have the end of the operation.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
pub struct RouterOperation {
    /// Name such as "NVM Read". If it is not known this has the opcode.
    name: String,
    opcode: u16,
    domain: u32,
    route: u64,
    metadata: Option<u32>,
    data: Vec<u32>,
    /// Seconds since the system was booted.
    started: f64,
    /// When it was seen completed, or running if it never completed.
    ended: f64,
    /// How many times the completion was polled.
    polls: u32,
    status: &'static str,
    /// Value of the Status field, or None if it did not complete.
    completion_status: Option<u8>,
    completion_metadata: Option<u32>,
    completion_data: Vec<u32>,
}

#[pymethods]
impl RouterOperation {
    fn __repr__(&self) -> String {
        format!(
            "<RouterOperation {:.6} {} {}>",
            self.started, self.name, self.status
        )
    }
}

/// Returns port and router operations in the trace, or `None` if there is no trace.
pub fn operations(state: &State) -> Option<(Vec<PortOperation>, Vec<RouterOperation>)> {
    let records: Vec<_> = state.trace()?.records().collect();
    let (port, router) = trace::find_operations(&records, state.devices());

    let port = port
        .iter()
        .map(|o| PortOperation {
            name: o.name(),
            domain: o.domain_index(),
            route: o.route(),
            adapter: o.adapter_num(),
            target: match o.target() {
                SidebandTarget::Port => "port",
                SidebandTarget::LinkPartner => "link partner",
                SidebandTarget::Retimer(_) => "retimer",
            },
            retimer: match o.target() {
                SidebandTarget::Retimer(index) => Some(index),
                _ => None,
            },
            metadata: o.operation().metadata(),
            started: seconds(
                o.operation().started().tv_sec(),
                o.operation().started().tv_usec(),
            ),
            ended: seconds(o.ended().tv_sec(), o.ended().tv_usec()),
            polls: o.operation().polls(),
            status: match o.status() {
                SidebandOperationStatus::Completed(Completion::Success) => "success",
                SidebandOperationStatus::Completed(Completion::Failed) => "failed",
                SidebandOperationStatus::Completed(Completion::NotSupported) => "not supported",
                SidebandOperationStatus::TimedOut => "timed out",
                SidebandOperationStatus::Unknown => "unknown",
            },
        })
        .collect();
    let router = router
        .iter()
        .map(|o| RouterOperation {
            name: o.describe().operation,
            opcode: o.opcode(),
            domain: o.domain_index(),
            route: o.route(),
            metadata: o.metadata(),
            data: o.data().to_vec(),
            started: seconds(o.started().tv_sec(), o.started().tv_usec()),
            ended: seconds(o.ended().tv_sec(), o.ended().tv_usec()),
            polls: o.polls(),
            status: match o.status() {
                RouterOperationStatus::Completed(0) => "success",
                RouterOperationStatus::Completed(_) => "failed",
                RouterOperationStatus::NotSupported => "not supported",
                RouterOperationStatus::TimedOut => "timed out",
                RouterOperationStatus::Unknown => "unknown",
            },
            completion_status: match o.status() {
                RouterOperationStatus::Completed(status) => Some(status),
                _ => None,
            },
            completion_metadata: o.completion_metadata(),
            completion_data: o.completion_data().to_vec(),
        })
        .collect();

    Some((port, router))
}

/// Access the trace of the control packets.
///
/// Everything else than read() needs root.
#[pymodule(name = "trace")]
pub mod trace_module {
    use super::{TraceEntry, entries, to_py_err, trace};
    use pyo3::prelude::*;
    use std::{io, path::PathBuf};

    /// Mounts tracefs if needed, and checks that the kernel supports this.
    fn prepare() -> io::Result<()> {
        trace::mount()?;
        if !trace::supported() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the kernel does not support tracing of the driver",
            ));
        }
        Ok(())
    }

    /// Reads control packets from a file.
    ///
    /// This is either contents of the kernel trace buffer or output of "tbtrace dump".
    #[pyfunction]
    fn read(py: Python<'_>, path: PathBuf) -> PyResult<Vec<TraceEntry>> {
        py.detach(|| trace::buffer(&path).map(entries))
            .map_err(to_py_err)
    }

    /// Returns control packets that are currently in the trace buffer.
    #[pyfunction]
    fn live(py: Python<'_>) -> PyResult<Vec<TraceEntry>> {
        py.detach(|| {
            prepare()?;
            trace::live_buffer().map(entries)
        })
        .map_err(to_py_err)
    }

    /// Starts tracing.
    #[pyfunction]
    fn enable() -> PyResult<()> {
        prepare().and_then(|()| trace::enable()).map_err(to_py_err)
    }

    /// Stops tracing. The trace buffer is not cleared.
    #[pyfunction]
    fn disable() -> PyResult<()> {
        prepare().and_then(|()| trace::disable()).map_err(to_py_err)
    }

    /// Returns True if tracing is enabled.
    #[pyfunction]
    fn is_enabled() -> PyResult<bool> {
        prepare().map_err(to_py_err)?;
        Ok(trace::enabled())
    }

    /// Clears the trace buffer.
    #[pyfunction]
    fn clear() -> PyResult<()> {
        prepare().and_then(|()| trace::clear()).map_err(to_py_err)
    }

    #[pymodule_init]
    fn init(module: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::register_submodule(module, "tbtools.trace")
    }
}
