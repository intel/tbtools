// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Replaces the parts of `udev` crate we use on systems other than Linux.
//!
//! There are no devices on these systems so everything that would return one fails.

use std::{
    convert::Infallible,
    ffi::OsStr,
    io::{Error, ErrorKind, Result},
    os::fd::{AsFd, BorrowedFd},
    path::Path,
    vec::IntoIter,
};

fn unsupported<T>() -> Result<T> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "accessing devices is only supported on Linux",
    ))
}

pub struct Device(Infallible);

impl Device {
    pub fn from_syspath(_: &Path) -> Result<Self> {
        unsupported()
    }

    pub fn devtype(&self) -> Option<&OsStr> {
        match self.0 {}
    }

    pub fn sysname(&self) -> &OsStr {
        match self.0 {}
    }

    pub fn syspath(&self) -> &Path {
        match self.0 {}
    }

    pub fn parent(&self) -> Option<Self> {
        match self.0 {}
    }

    pub fn attribute_value(&self, _: &str) -> Option<&OsStr> {
        match self.0 {}
    }

    pub fn set_attribute_value(&mut self, _: &str, _: impl AsRef<OsStr>) -> Result<()> {
        match self.0 {}
    }

    pub fn property_value(&self, _: &str) -> Option<&OsStr> {
        match self.0 {}
    }
}

pub struct Enumerator(Infallible);

impl Enumerator {
    pub fn new() -> Result<Self> {
        unsupported()
    }

    pub fn match_subsystem(&mut self, _: &str) -> Result<()> {
        match self.0 {}
    }

    pub fn match_sysname(&mut self, _: impl AsRef<OsStr>) -> Result<()> {
        match self.0 {}
    }

    pub fn match_property(&mut self, _: &str, _: impl AsRef<OsStr>) -> Result<()> {
        match self.0 {}
    }

    pub fn scan_devices(&mut self) -> Result<IntoIter<Device>> {
        match self.0 {}
    }
}

#[allow(dead_code)]
pub enum EventType {
    Add,
    Remove,
    Change,
    Unknown,
}

pub struct Event(Infallible);

impl Event {
    pub fn event_type(&self) -> EventType {
        match self.0 {}
    }

    pub fn device(&self) -> Device {
        match self.0 {}
    }
}

pub struct MonitorSocket(Infallible);

impl MonitorSocket {
    pub fn iter(&self) -> IntoIter<Event> {
        match self.0 {}
    }
}

impl AsFd for MonitorSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self.0 {}
    }
}

pub struct MonitorBuilder(Infallible);

impl MonitorBuilder {
    pub fn new() -> Result<Self> {
        unsupported()
    }

    pub fn match_subsystem_devtype(self, _: &str, _: impl AsRef<OsStr>) -> Result<Self> {
        match self.0 {}
    }

    pub fn listen(self) -> Result<MonitorSocket> {
        match self.0 {}
    }
}
