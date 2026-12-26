// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

//! Descriptions of the router operations in the USB4 specification.
//!
//! These know the fields in the metadata and data of the operations. Use
//! [`Device::run_operation()`](crate::Device::run_operation) to run them.

use crate::{
    debugfs::{DATA_DIR, RouterCompletion},
    operation::{Field, normalize, set_fields},
    sideband::{extract_bits, invalid_input},
};
use serde_json::Value;
use std::{collections::HashMap, io::Result, sync::LazyLock};

static OPERATIONS: LazyLock<Vec<Operation>> = LazyLock::new(|| {
    let contents = DATA_DIR
        .get_file("router_operations.json")
        .and_then(|f| f.contents_utf8())
        .unwrap();
    serde_json::from_str::<Value>(contents)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|value| Operation::parse(value).expect("invalid router operation"))
        .collect()
});

#[derive(Clone, Debug)]
pub(crate) struct Status {
    pub(crate) name: String,
    /// Not an error even if it is not zero.
    pub(crate) is_expected: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DataType {
    Dwords,
    Capabilities,
    Buffers,
}

/// Description of a router operation.
///
/// # Examples
/// Read the first 4 double words of the NVM.
/// ```no_run
/// # use std::{io, time::Duration};
/// # use tbtools::Address;
/// use tbtools::router::Operation;
///
/// # fn main() -> io::Result<()> {
/// # if let Some(mut device) = tbtools::find_device(&Address::Router { domain: 0, route: 0 })? {
/// let operation = Operation::find("NVM Read").unwrap();
/// let params = [("NVM Offset", "0"), ("Length", "4")].map(|(n, v)| (n.into(), v.into()));
/// let metadata = operation.encode(None, &params)?;
///
/// let timeout = Duration::from_millis(500);
/// let result = device.run_operation(operation.opcode(), metadata, &[], timeout)?;
/// if result.status() == 0 {
///     println!("{:x?}", &result.data()[..4]);
/// }
/// # }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Operation {
    name: String,
    opcode: u16,
    metadata: Vec<Field>,
    pub(crate) completion_metadata: Option<Vec<Field>>,
    pub(crate) completion_data: Option<Vec<Field>>,
    pub(crate) data_type: Option<DataType>,
    statuses: HashMap<u8, Status>,
}

impl Operation {
    fn parse(value: &Value) -> Option<Self> {
        let fields = |key| match value.get(key) {
            None => Some(None),
            Some(fields) => fields
                .as_array()?
                .iter()
                .map(Field::parse)
                .collect::<Option<Vec<_>>>()
                .map(Some),
        };
        let statuses = value
            .get("status")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|status| {
                Some((
                    status.get("value")?.as_u64()?.try_into().ok()?,
                    Status {
                        name: status.get("name")?.as_str()?.to_string(),
                        is_expected: status.get("expected").and_then(Value::as_bool) == Some(true),
                    },
                ))
            })
            .collect::<Option<_>>()?;

        Some(Self {
            name: value.get("name")?.as_str()?.to_string(),
            opcode: value.get("opcode")?.as_u64()?.try_into().ok()?,
            metadata: fields("metadata")?.unwrap_or_default(),
            completion_metadata: fields("completion_metadata")?,
            completion_data: fields("completion_data")?,
            data_type: match value.get("completion_data_type") {
                None => None,
                Some(data_type) => Some(match data_type.as_str()? {
                    "dwords" => DataType::Dwords,
                    "capabilities" => DataType::Capabilities,
                    "buffers" => DataType::Buffers,
                    _ => return None,
                }),
            },
            statuses,
        })
    }

    /// Returns all the known operations.
    pub fn all() -> &'static [Self] {
        &OPERATIONS
    }

    /// Finds operation by its name in the spec. The case does not matter.
    pub fn find(name: &str) -> Option<&'static Self> {
        let name = normalize(name);
        OPERATIONS.iter().find(|o| normalize(&o.name) == name)
    }

    /// Finds operation by its opcode.
    pub fn find_by_opcode(opcode: u16) -> Option<&'static Self> {
        OPERATIONS.iter().find(|o| o.opcode == opcode)
    }

    /// Returns name of the operation.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns opcode of the operation.
    pub fn opcode(&self) -> u16 {
        self.opcode
    }

    /// Returns fields of the operation metadata.
    pub fn metadata(&self) -> &[Field] {
        &self.metadata
    }

    pub(crate) fn status(&self, status: u8) -> Option<&Status> {
        self.statuses.get(&status)
    }

    /// Converts `params` to operation metadata. Returns `None` if there is none.
    ///
    /// These are name and value pairs. If `raw` metadata is given, the parameters are applied on
    /// top of it. Otherwise all the fields must be there.
    pub fn encode(&self, raw: Option<u32>, params: &[(String, String)]) -> Result<Option<u32>> {
        let fields: Vec<_> = self.metadata.iter().collect();
        let mut metadata = raw.unwrap_or(0);
        let given = set_fields(&self.name, &fields, &mut metadata, params)?;

        if raw.is_some() {
            return Ok(Some(metadata));
        }
        if let Some(field) = fields.iter().find(|f| !given.contains(&f.name())) {
            return Err(invalid_input(format!(
                "{} needs parameter {}",
                self.name,
                field.name()
            )));
        }

        Ok((!fields.is_empty()).then_some(metadata))
    }

    /// Returns values for all the known fields in the completion. This is empty if the operation
    /// failed.
    pub fn completion(&self, completion: &RouterCompletion) -> Vec<(&Field, u64)> {
        if completion.status() != 0 {
            return Vec::new();
        }

        let metadata = [completion.metadata()];
        let mut values = decode(self.completion_metadata.iter().flatten(), &metadata);
        values.extend(decode(
            self.completion_data.iter().flatten(),
            completion.data(),
        ));
        values
    }
}

pub(crate) fn decode<'a>(
    fields: impl IntoIterator<Item = &'a Field>,
    dwords: &[u32],
) -> Vec<(&'a Field, u64)> {
    let bytes: Vec<_> = dwords.iter().flat_map(|d| d.to_le_bytes()).collect();

    fields
        .into_iter()
        .map(|f| (f, extract_bits(&bytes, f.range())))
        .collect()
}

/// Describes the `Status` field of an operation. The operation does not have to be a known one.
pub fn status_name(opcode: u16, status: u8) -> String {
    let known = Operation::find_by_opcode(opcode).and_then(|o| o.status(status));

    match (known, status) {
        (Some(known), _) => known.name.clone(),
        (None, 0) => String::from("completed"),
        (None, 1) => String::from("failed"),
        (None, status) => format!("failed with status {status:#x}"),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::debugfs::BitField;

    fn encode(name: &str, raw: Option<u32>, params: &[(&str, &str)]) -> Result<Option<u32>> {
        let params: Vec<_> = params
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Operation::find(name).unwrap().encode(raw, &params)
    }

    #[test]
    fn operations_match_registers() {
        let registers: Value = serde_json::from_str(
            DATA_DIR
                .get_file("registers.json")
                .unwrap()
                .contents_utf8()
                .unwrap(),
        )
        .unwrap();
        let register = registers["router"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "ROUTER_CS_26")
            .unwrap();
        let opcodes = BitField::parse(register).unwrap();
        let opcodes = opcodes[0].value_names().unwrap();

        assert_eq!(opcodes.len(), Operation::all().len());
        for operation in Operation::all() {
            assert_eq!(opcodes[&operation.opcode().into()], operation.name());
        }
    }

    #[test]
    fn find() {
        assert_eq!(Operation::find("nvm read").unwrap().opcode(), 0x22);
        assert_eq!(Operation::find("GET_CONTAINER_ID").unwrap().opcode(), 0x36);
        assert_eq!(Operation::find_by_opcode(0x24).unwrap().name(), "DROM Read");
        assert!(Operation::find("NVM").is_none());
        assert!(Operation::find_by_opcode(0).is_none());

        for operation in Operation::all() {
            let found = Operation::find(operation.name()).unwrap();
            assert_eq!(found.opcode(), operation.opcode());
        }
    }

    #[test]
    fn metadata() {
        let nvm_read = |raw, params: &[_]| encode("NVM Read", raw, params);

        let params = [("NVM Offset", "2"), ("Length", "1")];
        assert_eq!(nvm_read(None, &params).unwrap(), Some(1 << 24 | 2 << 2));
        let params = [("nvm-offset", "0x10"), ("length", "16")];
        assert_eq!(nvm_read(None, &params).unwrap(), Some(0x10 << 2));
        let params = [("Length", "3")];
        assert_eq!(nvm_read(Some(0x40), &params).unwrap(), Some(0x0300_0040));
        assert_eq!(nvm_read(Some(0), &[]).unwrap(), Some(0));
        assert_eq!(encode("Get NVM Sector Size", None, &[]).unwrap(), None);

        let error = |params: &[_]| nvm_read(None, params).unwrap_err().to_string();
        assert_eq!(
            error(&[("Length", "1")]),
            "NVM Read needs parameter NVM Offset"
        );
        assert!(error(&[("Size", "1")]).contains("does not have parameter"));
        assert!(error(&[("NVM Offset", "0"), ("Length", "17")]).contains("does not fit"));
    }

    #[test]
    fn completion() {
        let operation = Operation::find("Get PCIe Downstream Entry Mapping").unwrap();
        let values = |status| -> Vec<_> {
            let mut data = vec![0; 16];
            data[..2].copy_from_slice(&[9 << 1, 0x0208_0100]);
            operation
                .completion(&RouterCompletion::new(status, 0x0103, data))
                .into_iter()
                .map(|(field, value)| (field.name(), value))
                .collect()
        };

        assert_eq!(
            values(0),
            [
                ("Total Number of Entries", 3),
                ("Entry Index", 1),
                ("Native PCIe Link", 0),
                ("PCIe Adapter Number", 9),
                ("PCIe Segment ID Valid", 0),
                ("PCIe Segment ID", 0),
                ("Non-FPB Routing ID", 0x0100),
                ("FPB Routing ID", 0x0208),
            ]
        );
        assert!(values(1).is_empty());
    }

    #[test]
    fn statuses() {
        assert_eq!(status_name(0x25, 2), "NVM is not implemented");
        assert_eq!(status_name(0x25, 0), "completed");
        assert_eq!(status_name(0x22, 1), "failed");
        assert_eq!(status_name(0x1234, 5), "failed with status 0x5");
    }
}
