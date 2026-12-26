// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{
    device::{Adapter, Device},
    to_py_err, variant,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use tb::tunnel::{self, Details, Direction};

/// Routers of the tunnels.
///
/// All the tunnels share the same objects.
struct Devices(Vec<Py<Device>>);

impl Devices {
    fn find(&self, py: Python<'_>, device: &tb::Device) -> PyResult<Py<Device>> {
        self.0
            .iter()
            .find(|d| {
                let d = d.borrow(py);
                let d = d.inner();
                d.is_router()
                    && d.domain_index() == device.domain_index()
                    && d.route() == device.route()
            })
            .map(|d| d.clone_ref(py))
            .ok_or_else(|| PyValueError::new_err(format!("no such device: {}", device.name())))
    }

    fn hop(&self, py: Python<'_>, hop: &tunnel::Hop<'_>) -> PyResult<Py<Hop>> {
        let device = self.find(py, hop.device())?;
        let entry = hop.entry();
        let (in_adapter, out_adapter) = {
            let mut device = device.borrow_mut(py);
            (
                device.adapter(py, entry.in_adapter())?,
                device.adapter(py, entry.out_adapter())?,
            )
        };

        Py::new(
            py,
            Hop {
                device,
                in_adapter,
                in_hop: entry.in_hop(),
                out_adapter,
                out_hop: entry.out_hop(),
            },
        )
    }

    fn path(&self, py: Python<'_>, path: &tunnel::Path<'_>) -> PyResult<Py<Path>> {
        let hops = path
            .hops()
            .iter()
            .map(|hop| self.hop(py, hop))
            .collect::<PyResult<_>>()?;

        Py::new(
            py,
            Path {
                name: path.name().to_string(),
                hops,
            },
        )
    }

    fn tunnel(&self, py: Python<'_>, tunnel: &tunnel::Tunnel<'_>) -> PyResult<Tunnel> {
        Ok(Tunnel {
            kind: tunnel.kind().to_string(),
            direction: match tunnel.direction() {
                Direction::Downstream => "downstream",
                Direction::Upstream => "upstream",
            },
            bidirectional: tunnel.bidirectional(),
            paths: tunnel
                .paths()
                .iter()
                .map(|path| self.path(py, path))
                .collect::<PyResult<_>>()?,
            details: tunnel.details().map_err(|err| err.to_string()),
        })
    }
}

/// Discovers tunnels going through `devices`. These need to have their paths read.
pub fn discover(
    py: Python<'_>,
    mut devices: Vec<tb::Device>,
    domain: Option<u32>,
) -> PyResult<Vec<Tunnel>> {
    devices.retain(|d| domain.is_none_or(|domain| d.domain_index() == domain));

    let shared = Devices(
        devices
            .iter()
            .filter(|d| d.is_router())
            .map(|d| Py::new(py, Device::with_adapters(py, d.clone())?))
            .collect::<PyResult<_>>()?,
    );

    tunnel::Tunnel::discover_all(&devices)
        .iter()
        .map(|tunnel| shared.tunnel(py, tunnel))
        .collect()
}

/// Returns all tunnels, or the ones in the given domain.
///
/// This reads all the adapters and their paths so it may take several seconds.
#[pyfunction]
#[pyo3(signature = (domain=None))]
pub fn find_tunnels(py: Python<'_>, domain: Option<u32>) -> PyResult<Vec<Tunnel>> {
    let devices = py
        .detach(|| tunnel::read_devices(domain))
        .map_err(to_py_err)?;
    discover(py, devices, domain)
}

/// Single segment of a path, inside one router.
#[pyclass(frozen, get_all, module = "tbtools")]
pub struct Hop {
    /// Router this goes through.
    device: Py<Device>,
    /// Adapter where the packets come in.
    in_adapter: Py<Adapter>,
    /// Input HopID.
    in_hop: u16,
    /// Adapter where the packets are routed to.
    out_adapter: Py<Adapter>,
    /// Output HopID.
    out_hop: u16,
}

#[pymethods]
impl Hop {
    fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "<Hop {} {}:{} -> {}:{}>",
            self.device.borrow(py).inner().kernel_name(),
            self.in_adapter.borrow(py).number(),
            self.in_hop,
            self.out_adapter.borrow(py).number(),
            self.out_hop
        )
    }
}

/// One direction of a tunnel, from the source adapter to the destination adapter.
#[pyclass(frozen, module = "tbtools")]
pub struct Path {
    /// Name of the path such as "AUX TX".
    #[pyo3(get)]
    name: String,
    // There is always at least one.
    hops: Vec<Py<Hop>>,
}

impl Path {
    fn first(&self) -> &Hop {
        self.hops[0].get()
    }

    fn last(&self) -> &Hop {
        self.hops[self.hops.len() - 1].get()
    }

    fn ends(&self, py: Python<'_>) -> String {
        let end = |device: &Py<Device>, adapter: &Py<Adapter>| {
            format!(
                "{}:{}",
                device.borrow(py).inner().kernel_name(),
                adapter.borrow(py).number()
            )
        };
        format!(
            "{} -> {}",
            end(&self.first().device, &self.first().in_adapter),
            end(&self.last().device, &self.last().out_adapter)
        )
    }
}

#[pymethods]
impl Path {
    /// Router where this starts.
    #[getter]
    fn src_device(&self, py: Python<'_>) -> Py<Device> {
        self.first().device.clone_ref(py)
    }

    /// Adapter where this starts.
    #[getter]
    fn src_adapter(&self, py: Python<'_>) -> Py<Adapter> {
        self.first().in_adapter.clone_ref(py)
    }

    /// Router where this ends.
    #[getter]
    fn dst_device(&self, py: Python<'_>) -> Py<Device> {
        self.last().device.clone_ref(py)
    }

    /// Adapter where this ends.
    #[getter]
    fn dst_adapter(&self, py: Python<'_>) -> Py<Adapter> {
        self.last().out_adapter.clone_ref(py)
    }

    /// All the segments from the source to the destination.
    #[getter]
    fn hops(&self, py: Python<'_>) -> Vec<Py<Hop>> {
        self.hops.iter().map(|hop| hop.clone_ref(py)).collect()
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        format!("<Path {} {}>", self.name, self.ends(py))
    }
}

/// Tunnel through one or more routers.
///
/// This is how it was when find_tunnels() was called.
#[pyclass(frozen, module = "tbtools")]
pub struct Tunnel {
    /// Type of the tunnel such as "PCIe" or "DisplayPort".
    #[pyo3(get)]
    kind: String,
    /// Either "downstream" or "upstream", as seen from the host router.
    #[pyo3(get)]
    direction: &'static str,
    /// False if there is only one path. This is possible only with "DMA".
    #[pyo3(get)]
    bidirectional: bool,
    // There is always at least one.
    paths: Vec<Py<Path>>,
    details: Result<Option<Details>, String>,
}

impl Tunnel {
    fn first(&self) -> &Path {
        self.paths[0].get()
    }
}

#[pymethods]
impl Tunnel {
    /// Router where the tunnel starts.
    #[getter]
    fn src_device(&self, py: Python<'_>) -> Py<Device> {
        self.first().src_device(py)
    }

    /// Adapter where the tunnel starts.
    #[getter]
    fn src_adapter(&self, py: Python<'_>) -> Py<Adapter> {
        self.first().src_adapter(py)
    }

    /// Router where the tunnel ends.
    #[getter]
    fn dst_device(&self, py: Python<'_>) -> Py<Device> {
        self.first().dst_device(py)
    }

    /// Adapter where the tunnel ends.
    #[getter]
    fn dst_adapter(&self, py: Python<'_>) -> Py<Adapter> {
        self.first().dst_adapter(py)
    }

    /// Paths of the tunnel. The first one goes from the source to the destination.
    #[getter]
    fn paths(&self, py: Python<'_>) -> Vec<Py<Path>> {
        self.paths.iter().map(|path| path.clone_ref(py)).collect()
    }

    /// Returns protocol specific details as a dictionary, or None if there are not any.
    ///
    /// All the bandwidths and the link rate are in Mb/s.
    fn details<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        let details = self
            .details
            .as_ref()
            .map_err(|err| PyValueError::new_err(err.clone()))?;
        let Some(details) = details else {
            return Ok(None);
        };

        Ok(Some(variant(py, details)?.1))
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        format!("<Tunnel {} {}>", self.kind, self.first().ends(py))
    }
}
