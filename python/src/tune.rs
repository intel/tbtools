// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::to_py_err;
use pyo3::{exceptions::PyValueError, prelude::*};
use std::io;
use tb::tune;

/// Keeps the changes active until close() is called.
///
/// Can be used with the "with" statement too. They are also removed when there are no more
/// references to this, so it needs to be kept in a variable.
#[pyclass(module = "tbtools")]
pub struct Tuning(Option<tune::Tuning>);

#[pymethods]
impl Tuning {
    /// True until close() is called.
    #[getter]
    fn active(&self) -> bool {
        self.0.is_some()
    }

    /// Detaches the BPF program from the driver.
    fn close(&mut self) {
        self.0 = None;
    }

    fn __enter__(this: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        if this.0.is_none() {
            return Err(PyValueError::new_err("already closed"));
        }
        Ok(this)
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&mut self, _args: &Bound<'_, PyAny>) {
        self.close();
    }

    fn __repr__(&self) -> &'static str {
        match self.0 {
            Some(_) => "<Tuning active>",
            None => "<Tuning closed>",
        }
    }
}

fn attach(
    py: Python<'_>,
    load: impl FnOnce() -> io::Result<tune::Tuning> + Send,
) -> PyResult<Tuning> {
    py.detach(load)
        .map(|tuning| Tuning(Some(tuning)))
        .map_err(to_py_err)
}

/// Tune the driver through its BPF hooks.
///
/// Needs root and a kernel with CONFIG_USB4_BPF=y. All functions return Tuning that keeps the
/// changes active, and several of them can be active at the same time:
///
///     with tbtools.tune.clx(cl0s=True):
///         ...
///
/// CL states, tunnels and counters the driver should use apply only when it enables CL states or
/// creates tunnels. The ones there are now are not changed. What credits(), data_path(), fixup() and
/// quirks() change in the driver stays after the Tuning is closed.
#[pymodule(name = "tune")]
pub mod tune_module {
    #[pymodule_export]
    use super::Tuning;

    use super::{attach, to_py_err, tune};
    use pyo3::prelude::*;
    use tb::tune::{AdapterFixup, AdapterPair, Credits, DataPath, PathFilter, PathKind};

    /// Changes how many credits the driver allocates in the given router.
    ///
    /// The ones that are None are not changed. The dma applies only to host routers.
    #[pyfunction]
    #[pyo3(signature = (vendor, device, *, usb3_gx=None, usb3_gt=None, dp_aux=None, dp_main=None, pcie=None, dma=None))]
    #[allow(clippy::too_many_arguments)]
    fn credits(
        py: Python<'_>,
        vendor: u16,
        device: u16,
        usb3_gx: Option<u8>,
        usb3_gt: Option<u8>,
        dp_aux: Option<u8>,
        dp_main: Option<u8>,
        pcie: Option<u8>,
        dma: Option<u8>,
    ) -> PyResult<Tuning> {
        let credits = Credits {
            usb3_gx,
            usb3_gt,
            dp_aux,
            dp_main,
            pcie,
            dma,
        };
        attach(py, || tune::credits(vendor, device, &credits))
    }

    /// Selects the CL states the driver enables, none by default.
    ///
    /// Applies to all routers of the domain if there is no route. The cl1 enables CL0s too.
    #[pyfunction]
    #[pyo3(signature = (route=None, *, cl0s=false, cl1=false, cl2=false, domain=0))]
    fn clx(
        py: Python<'_>,
        route: Option<u64>,
        cl0s: bool,
        cl1: bool,
        cl2: bool,
        domain: u8,
    ) -> PyResult<Tuning> {
        attach(py, || tune::clx(domain, route, cl0s, cl1, cl2))
    }

    /// Counts packets of the paths that are created after this.
    ///
    /// The kind is one of "pcie", "usb3", "dp" and "dma". The route, adapter and hopid can be the
    /// source or the destination of the path. By default all paths are counted, but some adapters
    /// have only a few counters. See Adapter.counter_registers for reading them.
    #[pyfunction]
    #[pyo3(signature = (kind=None, *, route=None, adapter=None, hopid=None, domain=0))]
    fn counters(
        py: Python<'_>,
        kind: Option<&str>,
        route: Option<u64>,
        adapter: Option<u8>,
        hopid: Option<u16>,
        domain: u8,
    ) -> PyResult<Tuning> {
        let kind: Option<PathKind> = kind.map(str::parse).transpose().map_err(to_py_err)?;
        let filter = PathFilter {
            domain,
            kind,
            route,
            adapter,
            hopid,
        };
        attach(py, || tune::counters(&filter))
    }

    /// Selects the data path of a router that only supports a single one.
    ///
    /// It is one of "any", "pcie" and "usb3-gt".
    #[pyfunction]
    fn data_path(py: Python<'_>, vendor: u16, device: u16, data_path: &str) -> PyResult<Tuning> {
        let data_path: DataPath = data_path.parse().map_err(to_py_err)?;
        attach(py, || tune::data_path(vendor, device, data_path))
    }

    /// Uses the source adapter only for tunnels to the given destination adapter.
    ///
    /// For DP the source is DP IN and the destination is DP OUT. For USB3 Gen T these are the
    /// downstream and the upstream adapter.
    #[pyfunction]
    #[pyo3(signature = (src_route, src_adapter, dst_route, dst_adapter, *, domain=0))]
    fn force_tunnel(
        py: Python<'_>,
        src_route: u64,
        src_adapter: u8,
        dst_route: u64,
        dst_adapter: u8,
        domain: u8,
    ) -> PyResult<Tuning> {
        let pair = AdapterPair {
            domain,
            src_route,
            src_adapter,
            dst_route,
            dst_adapter,
        };
        attach(py, || tune::force_tunnels(&[pair]))
    }

    /// Keeps the DP tunnels there are now when they are created again.
    #[pyfunction]
    #[pyo3(signature = (domain=0))]
    fn keep_dp(py: Python<'_>, domain: u8) -> PyResult<Tuning> {
        attach(py, || tune::force_tunnels(&tune::dp_tunnels(domain)?))
    }

    /// Allows DP tunnels only to the given DP OUT adapters of a router.
    #[pyfunction]
    fn limit_dp(
        py: Python<'_>,
        vendor: u16,
        device: u16,
        out_adapters: Vec<u8>,
    ) -> PyResult<Tuning> {
        attach(py, || tune::limit_dp(vendor, device, &out_adapters))
    }

    /// Changes settings of one adapter of a router, the ones that are None are not changed.
    ///
    /// The order and the ranks are for DP IN adapters, the rest are for lane adapters.
    #[pyfunction]
    #[pyo3(signature = (vendor, device, adapter, *, order=None, power_rank=None, performance_rank=None, embedded=None, shared_buffering=None))]
    #[allow(clippy::too_many_arguments)]
    fn fixup(
        py: Python<'_>,
        vendor: u16,
        device: u16,
        adapter: u8,
        order: Option<u8>,
        power_rank: Option<u8>,
        performance_rank: Option<u8>,
        embedded: Option<bool>,
        shared_buffering: Option<bool>,
    ) -> PyResult<Tuning> {
        let fixup = AdapterFixup {
            adapter,
            order,
            power_rank,
            performance_rank,
            embedded,
            shared_buffering,
        };
        attach(py, || tune::fixup(vendor, device, &fixup))
    }

    /// Replaces quirks of a router with the given bitmask.
    #[pyfunction]
    fn quirks(py: Python<'_>, vendor: u16, device: u16, quirks: u32) -> PyResult<Tuning> {
        attach(py, || tune::quirks(vendor, device, quirks))
    }

    #[pymodule_init]
    fn init(module: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::register_submodule(module, "tbtools.tune")
    }
}
