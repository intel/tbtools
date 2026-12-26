// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{not_found, to_py_err, warn};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList},
};
use std::collections::BTreeMap;
use tb::debugfs::{self, BitFields, Name};

/// Register or field in the arguments.
#[derive(FromPyObject)]
pub enum Key {
    Offset(u16),
    Name(String),
}

impl Key {
    pub fn find<'a, T: Name>(
        &self,
        registers: impl IntoIterator<Item = &'a T>,
        offset_of: impl Fn(&T) -> u16,
    ) -> PyResult<&'a T> {
        let mut registers = registers.into_iter();
        match self {
            Self::Offset(offset) => registers
                .find(|r| offset_of(r) == *offset)
                .ok_or_else(|| not_found("register", format!("{offset:#x}"))),
            Self::Name(name) => registers
                .find(|r| r.name().is_some_and(|n| n.eq_ignore_ascii_case(name)))
                .ok_or_else(|| not_found("register", name)),
        }
    }

    /// Finds the register from config space of a router or an adapter.
    pub fn find_from<'a>(
        &self,
        registers: Option<&'a Vec<debugfs::Register>>,
    ) -> PyResult<&'a debugfs::Register> {
        self.find(registers.into_iter().flatten(), debugfs::Register::offset)
    }
}

/// New contents of a register, or values of its fields.
pub enum NewValue {
    Dwords(Vec<u32>),
    Fields(BTreeMap<String, u32>),
}

impl<'py> FromPyObject<'_, 'py> for NewValue {
    type Error = PyErr;

    fn extract(value: Borrowed<'_, 'py, PyAny>) -> PyResult<Self> {
        // The error is easier to understand if the type is checked first.
        if value.is_instance_of::<PyDict>() {
            value.extract().map(Self::Fields)
        } else if value.is_instance_of::<PyList>() {
            value.extract().map(Self::Dwords)
        } else {
            value.extract().map(|value| Self::Dwords(vec![value]))
        }
    }
}

impl NewValue {
    /// Applies this to `register`. Warns if the USB4 spec does not allow it.
    pub fn apply(
        &self,
        py: Python<'_>,
        register: &mut debugfs::Register,
        is_usb4: bool,
    ) -> PyResult<()> {
        let old = register.value();

        match self {
            Self::Dwords(dwords) => match dwords[..] {
                [value] => register.set_value(value),
                _ => return Err(PyValueError::new_err("the register has one double word")),
            },
            Self::Fields(fields) => {
                for (name, value) in fields {
                    if !register.has_field(name) {
                        return Err(not_found("field", name));
                    }
                    register.set_field(name, *value).map_err(to_py_err)?;
                }
            }
        }

        // The access types are not valid for Thunderbolt 3 routers.
        if is_usb4 {
            for problem in register.write_problems(old) {
                warn(py, &problem)?;
            }
        }
        Ok(())
    }
}

pub fn field(fields: &impl BitFields<u32>, name: &str) -> PyResult<u32> {
    fields
        .field_by_name(name)
        .map(|f| fields.field_value(f))
        .ok_or_else(|| not_found("field", name))
}

pub fn field_names(fields: &impl BitFields<u32>) -> Vec<&str> {
    fields
        .fields()
        .into_iter()
        .flatten()
        .map(|f| f.name())
        .collect()
}

pub fn value_name(fields: &impl BitFields<u32>, name: &str) -> PyResult<Option<String>> {
    let field = fields
        .field_by_name(name)
        .ok_or_else(|| not_found("field", name))?;
    Ok(field
        .value_name(fields.field_value(field))
        .map(String::from))
}

pub fn fields_dict<'py>(
    py: Python<'py>,
    fields: &impl BitFields<u32>,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for field in fields.fields().into_iter().flatten() {
        dict.set_item(field.name(), fields.field_value(field))?;
    }
    Ok(dict)
}

/// Register of a router or an adapter.
///
/// This has the value at the time it was read. Use write() of the router or adapter to change it.
///
/// Fields can be accessed by name or short name: register["Lane Disable"].
#[pyclass(frozen, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct Register(pub debugfs::Register);

#[pymethods]
impl Register {
    /// Name of the register, or None if it is not known.
    #[getter]
    fn name(&self) -> Option<&str> {
        self.0.name()
    }

    /// Offset in the config space.
    #[getter]
    fn offset(&self) -> u16 {
        self.0.offset()
    }

    /// Offset inside the capability.
    #[getter]
    fn relative_offset(&self) -> u16 {
        self.0.relative_offset()
    }

    /// Capability ID.
    #[getter]
    fn cap_id(&self) -> u16 {
        self.0.cap_id()
    }

    /// Vendor specific capability ID.
    #[getter]
    fn vs_cap_id(&self) -> u16 {
        self.0.vs_cap_id()
    }

    /// Value of the whole register.
    #[getter]
    fn value(&self) -> u32 {
        self.0.value()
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

    // Makes int() and hex() work too.
    fn __index__(&self) -> u32 {
        self.0.value()
    }

    fn __repr__(&self) -> String {
        let name = match self.0.name() {
            Some(name) => name.to_string(),
            None => format!("{:#06x}", self.0.offset()),
        };
        format!("<Register {name} {:#010x}>", self.0.value())
    }
}

pub fn wrap(registers: Option<&Vec<debugfs::Register>>) -> Vec<Register> {
    registers
        .into_iter()
        .flatten()
        .cloned()
        .map(Register)
        .collect()
}
