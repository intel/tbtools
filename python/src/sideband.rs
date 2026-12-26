// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{
    device, not_found,
    register::{Key, NewValue, field, field_names, fields_dict, value_name},
    to_py_err, warn,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::BTreeMap;
use tb::{
    debugfs::{BitFields, Name},
    operation::{Operations, Params, Target},
    sideband,
};

/// Sideband register of a USB4 port or a retimer.
///
/// This has the contents at the time it was read. Use write() of the sideband to change it.
#[pyclass(frozen, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct SidebandRegister(sideband::SidebandRegister);

#[pymethods]
impl SidebandRegister {
    /// Name of the register, or None if it is not known.
    #[getter]
    fn name(&self) -> Option<&str> {
        self.0.name()
    }

    #[getter]
    fn offset(&self) -> u8 {
        self.0.offset()
    }

    /// Contents as bytes.
    #[getter]
    fn data(&self) -> &[u8] {
        self.0.bytes()
    }

    /// Contents as double words.
    #[getter]
    fn dwords(&self) -> Vec<u32> {
        self.0.dwords()
    }

    /// Returns values of all the fields as a dictionary.
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        fields_dict(py, &self.0)
    }

    /// Returns spec name for the value of a field, or None if it does not have one.
    fn value_name(&self, name: &str) -> PyResult<Option<String>> {
        value_name(&self.0, name)
    }

    fn __getitem__(&self, name: &str) -> PyResult<u32> {
        field(&self.0, name)
    }

    // Completes names of the fields in IPython.
    fn _ipython_key_completions_(&self) -> Vec<&str> {
        field_names(&self.0)
    }

    fn __contains__(&self, name: &str) -> bool {
        self.0.has_field(name)
    }

    fn __repr__(&self) -> String {
        let dwords: Vec<_> = self
            .0
            .dwords()
            .iter()
            .map(|d| format!("{d:#010x}"))
            .collect();
        format!("<SidebandRegister {} {}>", self.0, dwords.join(" "))
    }
}

/// Completion of a port operation.
#[pyclass(frozen, get_all, module = "tbtools")]
pub struct SidebandCompletion {
    /// Completion metadata.
    metadata: u32,
    /// Completion data as double words.
    data: Vec<u32>,
    /// Values of the fields in the metadata and data. Empty if these are not known.
    fields: Py<PyDict>,
}

#[pymethods]
impl SidebandCompletion {
    fn __getitem__<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        self.fields
            .bind(py)
            .get_item(name)?
            .ok_or_else(|| not_found("field", name))
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(format!(
            "<SidebandCompletion metadata={:#010x} fields={}>",
            self.metadata,
            self.fields.bind(py).repr()?
        ))
    }
}

/// Sideband registers of a USB4 port or a retimer.
#[pyclass(module = "tbtools")]
pub struct Sideband {
    inner: sideband::Sideband,
    adapter: u8,
}

impl Sideband {
    pub fn new(inner: sideband::Sideband, adapter: u8) -> Self {
        Self { inner, adapter }
    }

    fn find(&self, register: &Key) -> PyResult<&sideband::SidebandRegister> {
        register.find(self.inner.registers(), |r| r.offset().into())
    }
}

#[pymethods]
impl Sideband {
    #[getter]
    fn is_retimer(&self) -> bool {
        self.inner.is_retimer()
    }

    /// True if the kernel uses the USB4 port, False if it was told not to.
    ///
    /// None if the kernel does not support this, or it does not apply to the port.
    #[getter]
    fn managed(&self) -> Option<bool> {
        self.inner.is_managed()
    }

    /// Tells the kernel if it can use the USB4 port.
    ///
    /// This resets the port, and disconnects everything behind it. Retimers must be opened again
    /// after this.
    fn set_managed(&self, py: Python<'_>, managed: bool) -> PyResult<()> {
        py.detach(|| self.inner.set_managed(managed))
            .map_err(to_py_err)
    }

    /// Tells the kernel to leave the USB4 port alone, and waits for the link to come back up.
    ///
    /// Returns False if the link did not come up. This is expected with some test equipment.
    /// Everything behind the port is disconnected. Call set_managed(True) once done.
    fn reserve(&mut self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.inner.reserve()).map_err(to_py_err)
    }

    /// Reads all the registers again.
    fn read(&mut self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.read()).map_err(to_py_err)
    }

    /// All registers that are accessible.
    #[getter]
    fn registers(&self) -> Vec<SidebandRegister> {
        self.inner
            .registers()
            .iter()
            .cloned()
            .map(SidebandRegister)
            .collect()
    }

    /// Returns register by name or offset.
    ///
    /// Uses the values that were read last. Pass cached=False to call read() first.
    #[pyo3(signature = (register, *, cached=true))]
    fn register(
        &mut self,
        py: Python<'_>,
        register: Key,
        cached: bool,
    ) -> PyResult<SidebandRegister> {
        if !cached {
            self.read(py)?;
        }
        self.find(&register).cloned().map(SidebandRegister)
    }

    /// Writes a register.
    ///
    /// The value is either a number, list of double words, or a dictionary of field names and
    /// values. The other fields are kept as they are in the hardware.
    fn write(&mut self, py: Python<'_>, register: Key, value: NewValue) -> PyResult<()> {
        self.read(py)?;

        let mut new = self.find(&register)?.clone();
        let len = match value {
            NewValue::Dwords(dwords) => {
                if dwords.is_empty() {
                    return Err(PyValueError::new_err("nothing to write"));
                }
                for (i, dword) in dwords.iter().enumerate() {
                    new.set_dword(i, *dword).map_err(to_py_err)?;
                }
                dwords.len() * 4
            }
            NewValue::Fields(fields) => {
                for (name, value) in &fields {
                    if !new.has_field(name) {
                        return Err(not_found("field", name));
                    }
                    new.set_field(name, *value).map_err(to_py_err)?;
                }
                new.bytes().len()
            }
        };

        let bytes = new.bytes()[..len.min(new.bytes().len())].to_vec();
        let write = [(new.offset(), bytes)];
        for problem in self.inner.write_problems(&write) {
            warn(py, &problem)?;
        }
        py.detach(|| self.inner.write(&write)).map_err(to_py_err)?;
        self.read(py)
    }

    /// Runs a port operation and waits for it to complete. The timeout is in seconds.
    ///
    /// This is either name of the operation or its FourCC. The parameters are the same as in the
    /// tbsb tool, see port_operations(). Raises OSError if the operation fails.
    ///
    /// The compliance operations reserve the port first if the kernel supports it, see reserve().
    /// If the operation fails the port is returned back to the kernel, otherwise call
    /// set_managed(True) when all the testing is done.
    ///
    ///     sideband.run("START_BER_TEST", {"adapter": "rx0", "pattern": "prbs31"})
    #[pyo3(signature = (operation, params=BTreeMap::new(), metadata=None, data=vec![], timeout=None))]
    fn run(
        &mut self,
        py: Python<'_>,
        operation: &str,
        params: BTreeMap<String, Bound<'_, PyAny>>,
        metadata: Option<u32>,
        data: Vec<u32>,
        timeout: Option<f64>,
    ) -> PyResult<SidebandCompletion> {
        let target = if self.inner.is_retimer() {
            Target::Retimer
        } else {
            Target::Port(self.adapter)
        };
        let params = Params {
            metadata,
            data,
            fields: device::to_params(params)?,
        };

        let operations = Operations::new().map_err(to_py_err)?;
        let mut request = operations
            .prepare(operation, &self.inner, target, params)
            .map_err(to_py_err)?;
        if let Some(problem) = request.problem() {
            warn(py, &problem)?;
        }
        if let Some(seconds) = timeout {
            request.set_timeout(device::timeout(seconds)?);
        }

        let response = py
            .detach(|| request.run(&mut self.inner))
            .map_err(to_py_err)?;

        let fields = PyDict::new(py);
        for (field, value) in response.fields {
            fields.set_item(field.name(), value)?;
        }
        Ok(SidebandCompletion {
            metadata: response.metadata,
            data: response.data,
            fields: fields.unbind(),
        })
    }

    fn __repr__(&self) -> String {
        let kind = if self.inner.is_retimer() {
            "retimer"
        } else {
            "port"
        };
        format!("<Sideband {kind} of adapter {}>", self.adapter)
    }
}

/// Returns the operations that Sideband.run() knows by name.
///
/// This has parameters of each operation, and names of their values if there are any. The
/// operations and parameters are not all the same for USB4 ports and retimers.
///
///     port_operations()["START_BER_TEST"]
#[pyfunction]
#[pyo3(signature = (retimer=false))]
pub fn port_operations(py: Python<'_>, retimer: bool) -> PyResult<Bound<'_, PyDict>> {
    let target = if retimer { "retimer" } else { "port" };
    let matches = |t: Option<&str>| t.is_none_or(|t| t == target);

    let operations = PyDict::new(py);
    for operation in Operations::new().map_err(to_py_err)?.all() {
        if matches(operation.target()) {
            let fields = operation.metadata().iter().filter(|f| matches(f.target()));
            let params = device::list_params(py, fields.map(|f| (f.key(), f.values())))?;
            operations.set_item(operation.name(), params)?;
        }
    }
    Ok(operations)
}
