// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Python bindings for the library.

use pyo3::{
    exceptions::{PyKeyError, PyUserWarning, PyValueError},
    prelude::*,
    types::{IntoPyDict, PyDict},
};
use std::{ffi::CString, io};

mod device;
mod drom;
mod kmsg;
mod margining;
mod monitor;
mod register;
mod sideband;
mod state;
mod trace;
#[cfg(feature = "bpf")]
mod tune;
mod tunnel;

/// Converts errors about the arguments to what Python users expect.
///
/// The rest become `OSError`, or one of its subclasses.
fn to_py_err(err: io::Error) -> PyErr {
    match err.kind() {
        io::ErrorKind::InvalidInput => PyValueError::new_err(err.to_string()),
        _ => err.into(),
    }
}

fn not_found(what: &str, name: impl std::fmt::Display) -> PyErr {
    PyKeyError::new_err(format!("no such {what}: {name}"))
}

fn warn(py: Python<'_>, message: &str) -> PyResult<()> {
    let category = py.get_type::<PyUserWarning>();
    PyErr::warn(py, &category, &CString::new(message)?, 1)
}

/// Makes "from <name> import" work for a submodule.
fn register_submodule(module: &Bound<'_, PyModule>, name: &str) -> PyResult<()> {
    module
        .py()
        .import("sys")?
        .getattr("modules")?
        .set_item(name, module)
}

/// Converts a structure in the library to a dictionary.
fn to_dict<'py>(py: Python<'py>, value: &impl serde::Serialize) -> PyResult<Bound<'py, PyDict>> {
    let json = serde_json::to_string(value).map_err(io::Error::from)?;
    let object = py.import("json")?.call_method1("loads", (json,))?;
    Ok(object.cast_into()?)
}

/// Returns name and fields of an enum in the library.
///
/// If the variant has a value instead of fields it is "value".
fn variant<'py>(
    py: Python<'py>,
    value: &impl serde::Serialize,
) -> PyResult<(String, Bound<'py, PyDict>)> {
    let (name, fields) = to_dict(py, value)?.items().get_item(0)?.extract()?;

    let fields: Bound<'py, PyAny> = fields;
    let fields = match fields.cast_into::<PyDict>() {
        Ok(fields) => fields,
        Err(err) => [("value", err.into_inner())].into_py_dict(py)?,
    };
    Ok((name, fields))
}

/// Access Thunderbolt/USB4 devices.
///
/// Accessing registers needs root and debugfs, see mount_debugfs(). Writing them needs a kernel
/// with CONFIG_USB4_DEBUGFS_WRITE=y too.
#[pymodule]
mod tbtools {
    #[pymodule_export]
    use crate::{
        device::{
            Adapter, CreditPool, Credits, Device, PathEntry, RouterCompletion, SharedCredits,
            find_device, find_devices, mount_debugfs, router_operations, vendor_name,
        },
        drom::{Drom, DromEntry},
        kmsg::{LogMessage, kmsg_module},
        margining::{LaneMargin, Margining, MarginingResults},
        monitor::{Event, Monitor},
        register::Register,
        sideband::{Sideband, SidebandCompletion, SidebandRegister, port_operations},
        state::State,
        trace::{Field, PortOperation, RouterOperation, TraceEntry, trace_module},
        tunnel::{Hop, Path, Tunnel, find_tunnels},
    };

    #[cfg(feature = "bpf")]
    #[pymodule_export]
    use crate::tune::tune_module;

    #[pymodule_export]
    #[allow(non_upper_case_globals)]
    const __version__: &str = env!("CARGO_PKG_VERSION");
}
