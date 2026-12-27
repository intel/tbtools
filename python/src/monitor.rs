// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

use crate::{device::Device, to_py_err};
use pyo3::{exceptions::PyValueError, prelude::*};
use std::os::fd::{AsFd, AsRawFd};
use tb::{Kind, monitor};

/// Something that happened on the bus.
#[pyclass(frozen, get_all, module = "tbtools")]
pub struct Event {
    /// One of "add", "remove" or "change".
    action: String,
    /// The device. If it was removed only the address is known.
    device: Py<Device>,
    /// New authorization of a router if this is the reason of the change.
    authorized: Option<u8>,
    /// What happened to a tunnel, such as "activated". The device is the domain.
    tunnel_event: Option<String>,
    /// Details of the tunnel from the kernel, if available.
    tunnel_details: Option<String>,
}

impl Event {
    fn new(py: Python<'_>, event: monitor::Event) -> PyResult<Self> {
        let action = event.to_string();
        let (device, change) = match event {
            monitor::Event::Add(device) | monitor::Event::Remove(device) => (device, None),
            monitor::Event::Change(device, change) => (device, change),
        };
        let mut event = Self {
            action,
            device: Py::new(py, Device::new(device))?,
            authorized: None,
            tunnel_event: None,
            tunnel_details: None,
        };
        match change {
            Some(monitor::ChangeEvent::Router { authorized }) => {
                event.authorized = Some(authorized);
            }
            Some(monitor::ChangeEvent::Tunnel {
                event: tunnel_event,
                details,
            }) => {
                event.tunnel_event = Some(tunnel_event.to_string());
                event.tunnel_details = details;
            }
            None => (),
        }
        Ok(event)
    }
}

#[pymethods]
impl Event {
    fn __repr__(&self, py: Python<'_>) -> String {
        let name = self.device.borrow(py).inner().kernel_name();
        match &self.tunnel_event {
            Some(event) => format!("<Event {} {name} tunnel {event}>", self.action),
            None => format!("<Event {} {name}>", self.action),
        }
    }
}

/// Monitors changes on the bus.
///
/// Does not need root. Events are kept from the time this is created, until there are too many of
/// them. This can only be used in the thread that created it.
///
///     for event in tbtools.Monitor():
///         print(event.action, event.device.name)
#[pyclass(unsendable, module = "tbtools")]
pub struct Monitor(monitor::Monitor);

#[pymethods]
impl Monitor {
    /// Pass kind to get events of one type of devices only, see Device.kind.
    #[new]
    #[pyo3(signature = (kind=None))]
    fn new(kind: Option<&str>) -> PyResult<Self> {
        let mut builder = monitor::Builder::new().map_err(to_py_err)?;
        if let Some(kind) = kind {
            let kind = match kind {
                "domain" => Kind::Domain,
                "router" => Kind::Router,
                "xdomain" => Kind::Xdomain,
                "retimer" => Kind::Retimer,
                "service" => Kind::Service,
                _ => return Err(PyValueError::new_err(format!("invalid kind: {kind}"))),
            };
            builder = builder.kind(kind).map_err(to_py_err)?;
        }
        builder.build().map(Self).map_err(to_py_err)
    }

    /// File descriptor that is readable when there are events. Use read(0) to get them.
    fn fileno(&self) -> i32 {
        self.0.as_fd().as_raw_fd()
    }

    /// Waits for events and returns them.
    ///
    /// Returns an empty list if there are none in timeout seconds. Without it waits forever.
    #[pyo3(signature = (timeout=None))]
    fn read(&mut self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Vec<Event>> {
        self.wait(py, timeout)?;
        self.0
            .iter_mut()
            .map(|event| Event::new(py, event))
            .collect()
    }

    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    fn __next__(&mut self, py: Python<'_>) -> PyResult<Event> {
        loop {
            if let Some(event) = self.0.next() {
                return Event::new(py, event);
            }
            self.wait(py, None)?;
        }
    }
}

impl Monitor {
    /// This one from Python handles signals such as Ctrl-C, and lets the other threads to run.
    fn wait(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<()> {
        let none: [i32; 0] = [];
        py.import("select")?
            .call_method1("select", ([self.fileno()], none, none, timeout))?;
        Ok(())
    }
}
