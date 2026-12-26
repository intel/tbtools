// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{not_found, variant};
use pyo3::{prelude::*, types::PyDict};
use tb::drom;

/// Entry in the DROM.
///
/// Fields depend on the kind of the entry: entry["adapter_num"]. If there is only one without a name
/// it is "value".
#[pyclass(frozen, module = "tbtools")]
pub struct DromEntry {
    /// Kind of the entry such as "ProductDescriptor".
    #[pyo3(get)]
    kind: String,
    /// Offset from the beginning of the DROM.
    #[pyo3(get)]
    offset: usize,
    #[pyo3(get)]
    is_adapter: bool,
    #[pyo3(get)]
    is_generic: bool,
    bytes: Vec<u8>,
    fields: Py<PyDict>,
}

#[pymethods]
impl DromEntry {
    /// Raw contents of the entry including its header.
    #[getter]
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns all the fields as a dictionary.
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.fields.bind(py).copy()
    }

    fn __getitem__<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        self.fields
            .bind(py)
            .get_item(name)?
            .ok_or_else(|| not_found("field", name))
    }

    // Completes names of the fields in IPython.
    fn _ipython_key_completions_(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        self.fields.bind(py).keys().extract()
    }

    fn __contains__(&self, py: Python<'_>, name: &str) -> PyResult<bool> {
        self.fields.bind(py).contains(name)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let fields = self.fields.bind(py).repr()?;
        Ok(format!("<DromEntry {} {fields}>", self.kind))
    }
}

/// Contents of the router DROM.
#[pyclass(frozen, module = "tbtools")]
pub struct Drom(pub drom::Drom);

#[pymethods]
impl Drom {
    /// Version of the DROM specification.
    #[getter]
    fn version(&self) -> u8 {
        self.0.version()
    }

    /// Size starting from the version field.
    #[getter]
    fn length(&self) -> usize {
        self.0.length()
    }

    #[getter]
    fn is_tb3_compatible(&self) -> bool {
        self.0.is_tb3_compatible()
    }

    /// UUID, or None if this is not Thunderbolt 3 compatible.
    #[getter]
    fn uuid(&self) -> Option<u64> {
        self.0.uuid()
    }

    /// CRC8 of the UUID, or None if this is not Thunderbolt 3 compatible.
    #[getter]
    fn crc8(&self) -> Option<u8> {
        self.0.crc8()
    }

    /// True if the CRC8 is correct. Always False if there is no CRC8.
    #[getter]
    fn is_crc8_valid(&self) -> bool {
        self.0.is_crc8_valid()
    }

    #[getter]
    fn crc32(&self) -> u32 {
        self.0.crc32()
    }

    /// True if the CRC32 is correct.
    #[getter]
    fn is_crc32_valid(&self) -> bool {
        self.0.is_crc32_valid()
    }

    /// Raw contents of the header.
    #[getter]
    fn header(&self) -> &[u8] {
        self.0.header()
    }

    /// Raw contents of the entries.
    #[getter]
    fn body(&self) -> &[u8] {
        self.0.body()
    }

    /// Raw contents of the whole DROM.
    #[getter]
    fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    /// Returns all the entries.
    ///
    /// The ones that are not valid are "Unknown". If this is because of the length, it has the rest
    /// of the DROM.
    fn entries(&self, py: Python<'_>) -> PyResult<Vec<DromEntry>> {
        let mut entries = self.0.entries();
        let mut list = Vec::new();
        while let Some(entry) = entries.next() {
            let (kind, fields) = variant(py, &entry)?;
            list.push(DromEntry {
                kind,
                offset: entries.start(),
                is_adapter: entry.is_adapter(),
                is_generic: entry.is_generic(),
                bytes: entries.bytes().to_vec(),
                fields: fields.unbind(),
            });
        }
        Ok(list)
    }

    fn __bytes__(&self) -> &[u8] {
        self.0.bytes()
    }

    fn __repr__(&self) -> String {
        format!(
            "<Drom version {} {} bytes>",
            self.0.version(),
            self.0.bytes().len()
        )
    }
}
