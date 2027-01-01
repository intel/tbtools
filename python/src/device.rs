// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{
    drom::Drom,
    margining::Margining,
    not_found,
    register::{self, Key, NewValue, Register},
    sideband::Sideband,
    to_dict, to_py_err,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::{collections::BTreeMap, io, path::PathBuf, time::Duration};
use tb::{
    Address, debugfs,
    router::{self, Operation},
};

pub fn timeout(seconds: f64) -> PyResult<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Converts parameters of an operation to what the library expects.
pub fn to_params(params: BTreeMap<String, Bound<'_, PyAny>>) -> PyResult<Vec<(String, String)>> {
    params
        .into_iter()
        .map(|(name, value)| Ok((name, value.str()?.to_string())))
        .collect()
}

/// Returns names of the parameters and their values.
pub fn list_params<'py>(
    py: Python<'py>,
    fields: impl Iterator<Item = (String, Vec<(u32, String)>)>,
) -> PyResult<Bound<'py, PyDict>> {
    let params = PyDict::new(py);
    for (name, values) in fields {
        let values: Vec<_> = values.into_iter().map(|(_, name)| name).collect();
        params.set_item(name, values)?;
    }
    Ok(params)
}

/// Path that is enabled in the path config space of an adapter.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct PathEntry {
    in_adapter: u8,
    in_hop: u16,
    out_adapter: u8,
    out_hop: u16,
}

#[pymethods]
impl PathEntry {
    fn __repr__(&self) -> String {
        format!(
            "<PathEntry {}:{} -> {}:{}>",
            self.in_adapter, self.in_hop, self.out_adapter, self.out_hop
        )
    }
}

/// Credits of a lane adapter that are set aside for one purpose.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct CreditPool {
    name: String,
    /// Number of credits allocated from the pool.
    used: u32,
    /// Number of credits in the pool, including the used ones.
    total: u32,
}

#[pymethods]
impl CreditPool {
    fn __repr__(&self) -> String {
        format!("<CreditPool {} {}/{}>", self.name, self.used, self.total)
    }
}

/// Credits that are shared by several paths.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
#[derive(Clone)]
pub struct SharedCredits {
    /// Name of the pool the credits were allocated from, or None if there are not any.
    pool: Option<String>,
    /// Number of credits. These are part of the used credits of the pool too.
    credits: u32,
    /// Number of paths that have allocated the credits.
    users: u32,
    /// Number of paths through the adapter that use shared buffering.
    paths: u32,
}

#[pymethods]
impl SharedCredits {
    fn __repr__(&self) -> String {
        let pool = self.pool.as_deref().unwrap_or("-");
        format!(
            "<SharedCredits {pool} {} users={} paths={}>",
            self.credits, self.users, self.paths
        )
    }
}

/// How the kernel has divided credits of a lane adapter.
#[pyclass(frozen, get_all, module = "tbtools", skip_from_py_object)]
pub struct Credits {
    pools: Vec<CreditPool>,
    /// None if the adapter does not support shared buffering.
    shared: Option<SharedCredits>,
}

impl From<&debugfs::Credits> for Credits {
    fn from(credits: &debugfs::Credits) -> Self {
        Self {
            pools: credits
                .pools()
                .iter()
                .map(|pool| CreditPool {
                    name: pool.name().to_string(),
                    used: pool.used(),
                    total: pool.total(),
                })
                .collect(),
            shared: credits.shared().map(|shared| SharedCredits {
                pool: shared.pool().map(String::from),
                credits: shared.credits(),
                users: shared.users(),
                paths: shared.paths(),
            }),
        }
    }
}

#[pymethods]
impl Credits {
    fn __repr__(&self) -> String {
        let pools: Vec<_> = self
            .pools
            .iter()
            .map(|p| format!("{} {}/{}", p.name, p.used, p.total))
            .collect();
        format!("<Credits {}>", pools.join(", "))
    }
}

/// Adapter of a router.
///
/// Registers are read when they are needed the first time, and again after they are written. Use
/// the read functions to update them otherwise.
#[pyclass(module = "tbtools")]
pub struct Adapter {
    inner: debugfs::Adapter,
    is_usb4: bool,
    is_stale: bool,
}

impl Adapter {
    fn new(inner: debugfs::Adapter, is_usb4: bool) -> Self {
        Self {
            inner,
            is_usb4,
            is_stale: false,
        }
    }

    fn update(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.is_stale {
            self.read_registers(py)?;
        }
        Ok(())
    }

    /// Passes a copy to `write` so that a failed write does not leave anything behind.
    fn write_with(
        &mut self,
        py: Python<'_>,
        write: impl FnOnce(&mut debugfs::Adapter) -> PyResult<()>,
    ) -> PyResult<()> {
        let mut inner = self.inner.clone();
        write(&mut inner)?;
        py.detach(|| inner.write_changed()).map_err(to_py_err)?;
        self.inner = inner;
        self.is_stale = true;
        Ok(())
    }
}

#[pymethods]
impl Adapter {
    /// Adapter number.
    #[getter]
    pub fn number(&self) -> u8 {
        self.inner.adapter()
    }

    /// Type of the adapter such as "Lane" or "DisplayPort IN".
    #[getter]
    fn kind(&self) -> String {
        self.inner.kind().to_string()
    }

    /// State of the adapter such as "CL0" or "Enabled".
    #[getter]
    fn state(&mut self, py: Python<'_>) -> PyResult<String> {
        self.update(py)?;
        Ok(self.inner.state().to_string())
    }

    /// Generation of the link, or None if the link is not up.
    #[getter]
    fn link_generation(&mut self, py: Python<'_>) -> PyResult<Option<u8>> {
        self.update(py)?;
        Ok(match self.inner.link_speed() {
            debugfs::Speed::Unknown => None,
            debugfs::Speed::Gen2 => Some(2),
            debugfs::Speed::Gen3 => Some(3),
            debugfs::Speed::Gen4 => Some(4),
        })
    }

    #[getter]
    fn is_lane0(&self) -> bool {
        self.inner.is_lane0()
    }

    #[getter]
    fn is_lane1(&self) -> bool {
        self.inner.is_lane1()
    }

    #[getter]
    fn is_protocol(&self) -> bool {
        self.inner.is_protocol()
    }

    #[getter]
    fn is_upstream(&self) -> bool {
        self.inner.is_upstream()
    }

    /// True if this is the lane 0 adapter of a USB4 port, see sideband().
    #[getter]
    fn has_sideband(&self) -> bool {
        self.inner.has_sideband()
    }

    /// True if the kernel has receiver lane margining for this adapter, see margining().
    ///
    /// None if this comes from a saved state that does not tell it.
    #[getter]
    fn has_margining(&self) -> Option<bool> {
        self.inner.has_margining()
    }

    /// Smallest input HopID, or None if the adapter does not have paths.
    #[getter]
    fn min_hop(&self) -> Option<u16> {
        self.inner.min_hop()
    }

    /// Largest input HopID.
    #[getter]
    fn max_hop(&self) -> Option<u16> {
        self.inner.max_hop()
    }

    /// Route string of the router this upstream lane adapter is connected to.
    #[getter]
    fn upstream_route(&self) -> Option<u64> {
        self.inner.upstream_route()
    }

    /// Route string of what can be behind this downstream lane adapter.
    ///
    /// Use find_device() to get it. The devices are always behind the lane 0 adapter.
    #[getter]
    fn downstream_route(&self) -> Option<u64> {
        self.inner.downstream_route()
    }

    /// Reads the adapter config space again.
    fn read_registers(&mut self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.read_registers())
            .map_err(to_py_err)?;
        self.is_stale = false;
        Ok(())
    }

    /// Reads the path config space again.
    fn read_paths(&mut self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.read_paths()).map_err(to_py_err)
    }

    /// Reads the counters config space again.
    fn read_counters(&mut self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.read_counters()).map_err(to_py_err)
    }

    /// All registers in the adapter config space.
    #[getter]
    fn registers(&mut self, py: Python<'_>) -> PyResult<Vec<Register>> {
        self.update(py)?;
        Ok(register::wrap(self.inner.registers()))
    }

    /// Returns register by name or offset.
    ///
    /// Uses the values that were read last. Pass cached=False to call read_registers() first.
    #[pyo3(signature = (register, *, cached=true))]
    fn register(&mut self, py: Python<'_>, register: Key, cached: bool) -> PyResult<Register> {
        if cached {
            self.update(py)?;
        } else {
            self.read_registers(py)?;
        }
        register
            .find_from(self.inner.registers())
            .cloned()
            .map(Register)
    }

    /// Writes a register.
    ///
    /// The value is either a number, or a dictionary of field names and values. The other fields
    /// are kept as they are in the hardware.
    ///
    ///     adapter.write("PORT_CS_19", {"DPR": 1})
    fn write(&mut self, py: Python<'_>, register: Key, value: NewValue) -> PyResult<()> {
        self.read_registers(py)?;
        let is_usb4 = self.is_usb4;

        self.write_with(py, |adapter| {
            let offset = register.find_from(adapter.registers())?.offset();
            value.apply(py, adapter.register_by_offset_mut(offset).unwrap(), is_usb4)
        })
    }

    /// Paths that are enabled.
    #[getter]
    fn paths(&mut self, py: Python<'_>) -> PyResult<Vec<PathEntry>> {
        py.detach(|| self.inner.read_paths_cached())
            .map_err(to_py_err)?;
        Ok(self
            .inner
            .paths()
            .into_iter()
            .flatten()
            .map(|p| PathEntry {
                in_adapter: p.in_adapter(),
                in_hop: p.in_hop(),
                out_adapter: p.out_adapter(),
                out_hop: p.out_hop(),
            })
            .collect())
    }

    /// All registers in the path config space. There are two for each HopID.
    #[getter]
    fn path_registers(&mut self, py: Python<'_>) -> PyResult<Vec<Register>> {
        py.detach(|| self.inner.read_paths_cached())
            .map_err(to_py_err)?;
        Ok(register::wrap(self.inner.path_registers()))
    }

    /// Writes a register in the path config space. See write().
    fn write_path(&mut self, py: Python<'_>, offset: u16, value: NewValue) -> PyResult<()> {
        self.read_paths(py)?;
        let is_usb4 = self.is_usb4;

        self.write_with(py, |adapter| {
            let register = adapter
                .path_register_by_offset_mut(offset)
                .ok_or_else(|| not_found("register", format!("{offset:#x}")))?;
            value.apply(py, register, is_usb4)
        })?;
        self.read_paths(py)
    }

    /// All registers in the counters config space.
    #[getter]
    fn counter_registers(&mut self, py: Python<'_>) -> PyResult<Vec<Register>> {
        py.detach(|| self.inner.read_counters_cached())
            .map_err(to_py_err)?;
        Ok(register::wrap(self.inner.counter_registers()))
    }

    /// Clears all the counters.
    fn clear_counters(&mut self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.clear_counters())
            .map_err(to_py_err)?;
        self.read_counters(py)
    }

    /// Reads how credits of a lane adapter are used. This is not cached.
    ///
    /// Returns None if this is not a lane adapter or the kernel does not support this.
    fn read_credits(&mut self, py: Python<'_>) -> PyResult<Option<Credits>> {
        py.detach(|| self.inner.read_credits()).map_err(to_py_err)?;
        Ok(self.inner.credits().map(Credits::from))
    }

    /// Returns sideband registers of the USB4 port, or one of its retimers.
    ///
    /// This must be the lane 0 adapter.
    #[pyo3(signature = (retimer=None))]
    fn sideband(&self, py: Python<'_>, retimer: Option<u8>) -> PyResult<Sideband> {
        let inner = py
            .detach(|| match retimer {
                Some(index) => self.inner.retimer_sideband(index),
                None => self.inner.sideband(),
            })
            .map_err(to_py_err)?;
        Ok(Sideband::new(inner, self.inner.adapter()))
    }

    /// Returns what the USB4 port, or one of its retimers, can measure as a dictionary.
    ///
    /// This is the same as margining().caps, or None if it does not have margining. However, this does
    /// not access the hardware and works with the saved states too. Raises OSError if the saved state
    /// does not tell it.
    #[pyo3(signature = (retimer=None))]
    fn margining_caps<'py>(
        &self,
        py: Python<'py>,
        retimer: Option<u8>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.inner
            .margining_caps(retimer)
            .map_err(to_py_err)?
            .map(|caps| to_dict(py, &caps))
            .transpose()
    }

    /// Returns receiver lane margining of the USB4 port, or one of its retimers.
    ///
    /// This must be the lane 0 adapter. Needs a kernel with CONFIG_USB4_DEBUGFS_MARGINING=y.
    #[pyo3(signature = (retimer=None))]
    fn margining(&self, py: Python<'_>, retimer: Option<u8>) -> PyResult<Margining> {
        py.detach(|| self.inner.margining(retimer))
            .map(Margining::new)
            .map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        format!("<Adapter {} {}>", self.inner.adapter(), self.inner.kind())
    }
}

/// Result of a router operation.
#[pyclass(frozen, get_all, module = "tbtools")]
pub struct RouterCompletion {
    /// Status field. Success is 0, meaning of the others depends on the operation.
    status: u8,
    /// Completion metadata.
    metadata: u32,
    /// All the data registers. How many are valid depends on the operation.
    data: Vec<u32>,
    /// What the status means.
    status_name: String,
    /// Values of the fields in the metadata and data. Empty if these are not known.
    fields: Py<PyDict>,
}

#[pymethods]
impl RouterCompletion {
    fn __getitem__<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        self.fields
            .bind(py)
            .get_item(name)?
            .ok_or_else(|| not_found("field", name))
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(format!(
            "<RouterCompletion status={:#x} metadata={:#010x} fields={}>",
            self.status,
            self.metadata,
            self.fields.bind(py).repr()?
        ))
    }
}

/// Device on the Thunderbolt/USB4 bus.
///
/// Only routers have registers and adapters. These are read when they are needed the first time,
/// and again after they are written. Use the read functions to update them otherwise.
#[pyclass(module = "tbtools")]
pub struct Device {
    inner: tb::Device,
    adapters: Option<Vec<Py<Adapter>>>,
    is_stale: bool,
}

impl Device {
    pub fn new(inner: tb::Device) -> Self {
        Self {
            inner,
            adapters: None,
            is_stale: false,
        }
    }

    /// Same as `new()` but takes the adapters `inner` has instead of reading them again.
    pub fn with_adapters(py: Python<'_>, inner: tb::Device) -> PyResult<Self> {
        let mut device = Self::new(inner);
        device.wrap_adapters(py)?;
        Ok(device)
    }

    fn wrap_adapters(&mut self, py: Python<'_>) -> PyResult<()> {
        let is_usb4 = self.inner.usb4_version().is_some();
        self.adapters = Some(
            self.inner
                .adapters()
                .into_iter()
                .flatten()
                .map(|adapter| Py::new(py, Adapter::new(adapter.clone(), is_usb4)))
                .collect::<PyResult<_>>()?,
        );
        Ok(())
    }

    pub fn inner(&self) -> &tb::Device {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut tb::Device {
        &mut self.inner
    }

    fn check_router(&self) -> PyResult<()> {
        if !self.inner.is_router() {
            return Err(PyValueError::new_err(format!(
                "{} is not a router",
                self.inner.kernel_name()
            )));
        }
        Ok(())
    }

    fn update(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.is_stale || self.inner.registers().is_none() {
            self.read_registers(py)?;
        }
        Ok(())
    }
}

#[pymethods]
impl Device {
    /// Name in the kernel such as "0-1".
    #[getter]
    fn kernel_name(&self) -> String {
        self.inner.kernel_name()
    }

    /// Name that can be shown to the user.
    #[getter]
    fn name(&self) -> String {
        self.inner.name()
    }

    /// One of "domain", "router", "xdomain", "retimer", "service" or "unknown".
    #[getter]
    fn kind(&self) -> &str {
        match self.inner.kind() {
            tb::Kind::Domain => "domain",
            tb::Kind::Router => "router",
            tb::Kind::Xdomain => "xdomain",
            tb::Kind::Retimer => "retimer",
            tb::Kind::Service => "service",
            tb::Kind::Unknown => "unknown",
        }
    }

    #[getter]
    fn is_router(&self) -> bool {
        self.inner.is_router()
    }

    #[getter]
    fn is_host_router(&self) -> bool {
        self.inner.is_host_router()
    }

    #[getter]
    fn is_xdomain(&self) -> bool {
        self.inner.is_xdomain()
    }

    /// True if this is from a saved state.
    #[getter]
    fn is_saved(&self) -> bool {
        self.inner.is_saved()
    }

    /// Domain number.
    #[getter]
    fn domain(&self) -> u32 {
        self.inner.domain_index()
    }

    /// Route string.
    #[getter]
    fn route(&self) -> u64 {
        self.inner.route()
    }

    /// Number of routers between this and the host router, including the host router.
    #[getter]
    fn depth(&self) -> u32 {
        self.inner.depth()
    }

    /// Route string of the router this is connected to, or None if this is host router or domain.
    #[getter]
    fn parent_route(&self) -> Option<u64> {
        self.inner.parent_route()
    }

    /// Adapter number if this is a retimer.
    #[getter]
    fn adapter_number(&self) -> Option<u8> {
        (self.inner.kind() == tb::Kind::Retimer).then(|| self.inner.adapter_num())
    }

    /// Index if this is a retimer or a service.
    #[getter]
    fn index(&self) -> Option<u8> {
        matches!(self.inner.kind(), tb::Kind::Retimer | tb::Kind::Service)
            .then(|| self.inner.index())
    }

    #[getter]
    fn vendor(&self) -> u16 {
        self.inner.vendor()
    }

    #[getter]
    fn device(&self) -> u16 {
        self.inner.device()
    }

    #[getter]
    fn vendor_name(&self) -> Option<String> {
        self.inner.vendor_name()
    }

    #[getter]
    fn device_name(&self) -> Option<String> {
        self.inner.device_name()
    }

    #[getter]
    fn unique_id(&self) -> Option<String> {
        self.inner.unique_id()
    }

    /// Thunderbolt generation, 4 is USB4.
    #[getter]
    fn generation(&self) -> Option<u8> {
        self.inner.generation()
    }

    /// USB4 version, or None if the router is older than that.
    #[getter]
    fn usb4_version(&self) -> Option<String> {
        self.inner
            .usb4_version()
            .map(|v| format!("{}.{}", v.major, v.minor))
    }

    #[getter]
    fn nvm_version(&self) -> Option<String> {
        self.inner
            .nvm_version()
            .map(|v| format!("{:x}.{:x}", v.major, v.minor))
    }

    #[getter]
    fn authorized(&self) -> Option<bool> {
        self.inner.authorized()
    }

    /// Creates the PCIe tunnel to the router, or removes it.
    ///
    /// The routers before this are authorized too if they are not already. De-authorizing works only
    /// if deauthorization of the domain is True.
    ///
    /// If a key is set it is stored in the device. Next time set the same key and pass
    /// challenge=True to check that it is the same device.
    #[pyo3(signature = (authorized=true, *, challenge=false))]
    fn authorize(&mut self, py: Python<'_>, authorized: bool, challenge: bool) -> PyResult<()> {
        self.check_router()?;
        let authorized = match (authorized, challenge) {
            (true, true) => 2,
            (false, true) => {
                return Err(PyValueError::new_err("cannot de-authorize with challenge"));
            }
            (authorized, false) => authorized.into(),
        };
        py.detach(|| tb::authorize_device(&mut self.inner, authorized))
            .map_err(to_py_err)
    }

    /// Key for the challenge, or empty if it is not set.
    ///
    /// None if security level of the domain is not "secure". Reading it needs root.
    #[getter]
    fn key(&self) -> Option<String> {
        self.inner.key()
    }

    /// Sets the key for the challenge. This is 32 bytes in hexadecimal.
    ///
    /// The device must not be authorized yet.
    fn set_key(&mut self, key: &str) -> PyResult<()> {
        self.check_router()?;
        self.inner.set_key(key).map_err(to_py_err)
    }

    /// Security level of the domain such as "user". The names are the same as in the kernel.
    #[getter]
    fn security_level(&self) -> Option<String> {
        self.inner
            .security_level()
            .map(|level| format!("{level:?}").to_lowercase())
    }

    /// True if devices in the domain can be de-authorized.
    #[getter]
    fn deauthorization(&self) -> Option<bool> {
        self.inner.deauthorization()
    }

    /// True if the domain is protected by an IOMMU.
    #[getter]
    fn iommu_dma_protection(&self) -> Option<bool> {
        self.inner.iommu_dma_protection()
    }

    /// Either "usb4" or "thunderbolt", or None if there is no USB4 port towards the parent.
    #[getter]
    fn link_mode(&self) -> Option<String> {
        self.inner
            .link_mode()
            .map(|mode| format!("{mode:?}").to_lowercase())
    }

    /// Name of the service such as "network".
    #[getter]
    fn service_key(&self) -> Option<String> {
        self.inner.service_key()
    }

    #[getter]
    fn protocol_id(&self) -> Option<u32> {
        self.inner.protocol_id()
    }

    #[getter]
    fn protocol_version(&self) -> Option<u32> {
        self.inner.protocol_version()
    }

    #[getter]
    fn protocol_revision(&self) -> Option<u32> {
        self.inner.protocol_revision()
    }

    #[getter]
    fn protocol_settings(&self) -> Option<u32> {
        self.inner.protocol_settings()
    }

    /// Speed of a single lane in Gb/s.
    #[getter]
    fn rx_speed(&self) -> Option<u32> {
        self.inner.rx_speed()
    }

    /// Speed of a single lane in Gb/s.
    #[getter]
    fn tx_speed(&self) -> Option<u32> {
        self.inner.tx_speed()
    }

    #[getter]
    fn rx_lanes(&self) -> Option<u32> {
        self.inner.rx_lanes()
    }

    #[getter]
    fn tx_lanes(&self) -> Option<u32> {
        self.inner.tx_lanes()
    }

    #[getter]
    fn sysfs_path(&self) -> PathBuf {
        self.inner.sysfs_path()
    }

    /// Reads the router config space again.
    fn read_registers(&mut self, py: Python<'_>) -> PyResult<()> {
        self.check_router()?;
        py.detach(|| self.inner.read_registers())
            .map_err(to_py_err)?;
        self.is_stale = false;
        Ok(())
    }

    /// All registers in the router config space.
    #[getter]
    fn registers(&mut self, py: Python<'_>) -> PyResult<Vec<Register>> {
        self.update(py)?;
        Ok(register::wrap(self.inner.registers()))
    }

    /// Returns register by name or offset.
    ///
    /// Uses the values that were read last. Pass cached=False to call read_registers() first.
    #[pyo3(signature = (register, *, cached=true))]
    fn register(&mut self, py: Python<'_>, register: Key, cached: bool) -> PyResult<Register> {
        if cached {
            self.update(py)?;
        } else {
            self.read_registers(py)?;
        }
        register
            .find_from(self.inner.registers())
            .cloned()
            .map(Register)
    }

    /// Writes a register.
    ///
    /// The value is either a number, or a dictionary of field names and values. The other fields
    /// are kept as they are in the hardware.
    fn write(&mut self, py: Python<'_>, register: Key, value: NewValue) -> PyResult<()> {
        self.read_registers(py)?;

        // Use a copy so that a failed write does not leave anything behind.
        let mut inner = self.inner.clone();
        let offset = register.find_from(inner.registers())?.offset();
        let is_usb4 = inner.usb4_version().is_some();
        value.apply(py, inner.register_by_offset_mut(offset).unwrap(), is_usb4)?;

        py.detach(|| inner.write_changed()).map_err(to_py_err)?;
        self.inner = inner;
        self.is_stale = true;
        Ok(())
    }

    /// Runs a router operation and waits for it to complete. The timeout is in seconds.
    ///
    /// This is either name of the operation or its opcode, and the parameters are the fields of
    /// its metadata. The names are from the USB4 spec, see router_operations(). All the fields
    /// must be there unless raw metadata is given.
    ///
    /// Check status of the returned object to find out if it succeeded. Raises OSError if the
    /// router does not support the operation, and TimeoutError if it does not complete.
    ///
    ///     result = router.run_operation("NVM Read", {"NVM Offset": 0, "Length": 4})
    #[pyo3(signature = (operation, params=BTreeMap::new(), metadata=None, data=vec![], timeout=0.5))]
    fn run_operation(
        &mut self,
        py: Python<'_>,
        operation: Key,
        params: BTreeMap<String, Bound<'_, PyAny>>,
        metadata: Option<u32>,
        data: Vec<u32>,
        timeout: f64,
    ) -> PyResult<RouterCompletion> {
        self.check_router()?;
        let timeout = self::timeout(timeout)?;
        let (known, opcode) = match &operation {
            Key::Offset(opcode) => (Operation::find_by_opcode(*opcode), *opcode),
            Key::Name(name) => {
                let known = Operation::find(name).ok_or_else(|| not_found("operation", name))?;
                (Some(known), known.opcode())
            }
        };
        let metadata = match known {
            Some(known) => known
                .encode(metadata, &to_params(params)?)
                .map_err(to_py_err)?,
            None if params.is_empty() => metadata,
            None => return Err(not_found("operation", format!("{opcode:#x}"))),
        };

        // It is not known what was read last if this fails.
        self.is_stale = !self.inner.is_saved();
        let completion = py
            .detach(|| self.inner.run_operation(opcode, metadata, &data, timeout))
            .map_err(to_py_err)?;

        let fields = PyDict::new(py);
        for (field, value) in known.iter().flat_map(|o| o.completion(&completion)) {
            fields.set_item(field.name(), value)?;
        }
        Ok(RouterCompletion {
            status: completion.status(),
            metadata: completion.metadata(),
            data: completion.data().to_vec(),
            status_name: router::status_name(opcode, completion.status()),
            fields: fields.unbind(),
        })
    }

    /// Finds the adapters and reads their config spaces again.
    ///
    /// The adapters returned before this are not updated.
    fn read_adapters(&mut self, py: Python<'_>) -> PyResult<()> {
        self.check_router()?;
        py.detach(|| self.inner.read_adapters())
            .map_err(to_py_err)?;
        self.wrap_adapters(py)
    }

    /// All adapters of the router. This does not include adapter 0.
    #[getter]
    fn adapters(&mut self, py: Python<'_>) -> PyResult<Vec<Py<Adapter>>> {
        if self.adapters.is_none() {
            self.read_adapters(py)?;
        }
        Ok(self
            .adapters
            .iter()
            .flatten()
            .map(|adapter| adapter.clone_ref(py))
            .collect())
    }

    /// Returns adapter by number.
    pub fn adapter(&mut self, py: Python<'_>, number: u8) -> PyResult<Py<Adapter>> {
        self.adapters(py)?
            .into_iter()
            .find(|adapter| adapter.borrow(py).inner.adapter() == number)
            .ok_or_else(|| not_found("adapter", number))
    }

    /// Reads and returns the DROM.
    fn read_drom(&mut self, py: Python<'_>) -> PyResult<Drom> {
        self.check_router()?;
        py.detach(|| self.inner.read_drom()).map_err(to_py_err)?;
        self.inner
            .drom()
            .cloned()
            .map(Drom)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound).into())
    }

    fn __repr__(&self) -> String {
        format!(
            "<Device {} {}>",
            self.inner.kernel_name(),
            self.inner.name()
        )
    }
}

/// Returns name of the vendor with the given USB-IF vendor ID, or None if it is not known.
///
/// These are used in the DROM and by retimers and USB4 routers, but not by Thunderbolt 3 devices.
#[pyfunction]
pub fn vendor_name(id: u16) -> Option<&'static str> {
    tb::vendor::name(id)
}

/// Returns the operations that Device.run_operation() knows by name.
///
/// This has parameters of each operation, and names of their values if there are any.
///
///     router_operations()["NVM Read"]
#[pyfunction]
pub fn router_operations(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let operations = PyDict::new(py);
    for operation in Operation::all() {
        let fields = operation.metadata().iter();
        let params = list_params(py, fields.map(|f| (f.name().to_string(), f.values())))?;
        operations.set_item(operation.name(), params)?;
    }
    Ok(operations)
}

/// Mounts debugfs if it is not mounted already.
#[pyfunction]
pub fn mount_debugfs() -> PyResult<()> {
    debugfs::mount().map_err(to_py_err)
}

/// Returns all devices on the bus.
#[pyfunction]
pub fn find_devices(py: Python<'_>) -> PyResult<Vec<Device>> {
    Ok(py
        .detach(|| tb::find_devices(None))
        .map_err(to_py_err)?
        .into_iter()
        .map(Device::new)
        .collect())
}

/// Finds the device with `find`. See `find_device()` for the arguments.
pub fn find_with(
    route: Option<u64>,
    domain: u8,
    adapter: Option<u8>,
    index: Option<u8>,
    find: impl Fn(&Address) -> io::Result<Option<tb::Device>>,
) -> PyResult<Device> {
    let (name, addresses) = match (route, adapter, index) {
        (None, None, None) => (format!("domain{domain}"), vec![Address::Domain { domain }]),
        (Some(route), None, None) => (
            format!("{domain}-{route:x}"),
            vec![
                Address::Router { domain, route },
                Address::Xdomain { domain, route },
            ],
        ),
        (Some(route), Some(adapter), Some(index)) => (
            format!("{domain}-{route:x}:{adapter}.{index}"),
            vec![Address::Retimer {
                domain,
                route,
                adapter,
                index,
            }],
        ),
        _ => {
            return Err(PyValueError::new_err(
                "retimers need route, adapter and index",
            ));
        }
    };

    for address in &addresses {
        if let Some(device) = find(address).map_err(to_py_err)? {
            return Ok(Device::new(device));
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("no device {name}")).into())
}

/// Returns router or XDomain with the given route string.
///
/// Pass adapter and index too to get a retimer, or only domain to get the domain.
#[pyfunction]
#[pyo3(signature = (route=None, domain=0, *, adapter=None, index=None))]
pub fn find_device(
    py: Python<'_>,
    route: Option<u64>,
    domain: u8,
    adapter: Option<u8>,
    index: Option<u8>,
) -> PyResult<Device> {
    find_with(route, domain, adapter, index, |address| {
        py.detach(|| tb::find_device(address))
    })
}
