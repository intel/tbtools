// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2026, Mika Westerberg <westeri@kernel.org>

//! Descriptions of the port operations that can be run through the [sideband].
//!
//! These know the fields in the metadata and data of the operations in the USB4 and USB4 Re-timer
//! specifications. Vendor specific operations can be added.

use crate::{
    debugfs::{BitField, DATA_DIR, State},
    sideband::{self, Completion, Opcode, Sideband, extract_bits, invalid_input},
    util,
};
use serde_json::Value;
use std::{
    fs,
    io::{Error, Result},
    ops::RangeInclusive,
    path::Path,
    time::Duration,
};

/// How long to wait for the completion if the operation does not need more.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const START_BER_TEST: Opcode = Opcode(u32::from_le_bytes(*b"SBER"));

/// Which sideband registers the operation is run through.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    /// USB4 port of a router with the number of its lane 0 adapter.
    Port(u8),
    /// Retimer.
    Retimer,
}

impl Target {
    fn matches(&self, name: Option<&str>) -> bool {
        match name {
            None => true,
            Some("port") => matches!(self, Self::Port(_)),
            Some(_) => *self == Self::Retimer,
        }
    }
}

/// Field in the metadata or data of an operation.
#[derive(Clone, Debug)]
pub struct Field {
    bits: BitField,
    target: Option<String>,
    required: bool,
    is_adapter: bool,
    is_hex: bool,
    implies: Option<String>,
}

impl Field {
    pub(crate) fn parse(value: &Value) -> Option<Self> {
        let string = |key| value.get(key).and_then(Value::as_str).map(String::from);

        Some(Self {
            bits: BitField::parse_one(value)?,
            target: parse_target(value)?,
            required: value.get("required").and_then(Value::as_bool) == Some(true),
            is_adapter: value.get("default").and_then(Value::as_str) == Some("adapter"),
            is_hex: value.get("hex").and_then(Value::as_bool) == Some(true),
            implies: string("implies"),
        })
    }

    /// Returns name of the field in the spec.
    pub fn name(&self) -> &str {
        self.bits.name()
    }

    /// Returns name of the field in a form that is easy to type.
    pub fn key(&self) -> String {
        key(self.name(), '-')
    }

    /// Returns name of the field that can be used as CSV column.
    pub fn column(&self) -> String {
        key(self.name(), '_')
    }

    /// Returns `true` if there is no default value for the field.
    pub fn is_required(&self) -> bool {
        self.required
    }

    /// Returns `true` if the value should be shown in hex.
    pub fn is_hex(&self) -> bool {
        self.is_hex
    }

    pub(crate) fn range(&self) -> &RangeInclusive<u8> {
        self.bits.range()
    }

    /// Returns `"port"` or `"retimer"` if the field only applies to it.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// Returns known values of the field in a form that is easy to type.
    pub fn values(&self) -> Vec<(u32, String)> {
        let mut values: Vec<_> = self
            .bits
            .value_names()
            .into_iter()
            .flatten()
            .map(|(value, name)| (*value, key(name, '-')))
            .collect();
        values.sort();
        values
    }

    /// Returns spec name of the `value` if there is one.
    pub fn value_name(&self, value: u64) -> Option<&str> {
        self.bits.value_name(value.try_into().ok()?)
    }

    fn parse_value(&self, s: &str) -> Result<u32> {
        if let Some((value, _)) = self
            .values()
            .into_iter()
            .find(|(_, name)| normalize(name) == normalize(s))
        {
            return Ok(value);
        }

        let value = parse_number(s).ok_or_else(|| {
            let names: Vec<_> = self.values().into_iter().map(|(_, name)| name).collect();
            invalid_input(if names.is_empty() {
                format!("invalid value {s} for {}", self.key())
            } else {
                format!(
                    "invalid value {s} for {}, expected one of: {}",
                    self.key(),
                    names.join(" ")
                )
            })
        })?;

        if u64::from(value) >> self.bits.range().len() != 0 {
            return Err(invalid_input(format!(
                "value {s} does not fit into {}",
                self.key()
            )));
        }

        Ok(value)
    }

    fn set(&self, dword: &mut u32, value: u32) {
        let range = self.bits.range();
        let mask = (((1u64 << range.len()) - 1) << range.start()) as u32;

        *dword = *dword & !mask | value << range.start();
    }
}

/// Description of a port operation.
#[derive(Clone, Debug)]
pub struct Operation {
    name: String,
    opcode: Opcode,
    target: Option<String>,
    vendor_ids: Vec<u16>,
    timeout: Option<Duration>,
    exclusive: bool,
    metadata: Vec<Field>,
    completion_metadata: Option<Vec<Field>>,
    completion_data: Option<Vec<Field>>,
}

impl Operation {
    fn parse(value: &Value) -> std::result::Result<Self, String> {
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .ok_or("operation without a name")?;
        let error = |what: &str| format!("{name}: {what}");

        let fields = |key, bits: u32| {
            value
                .get(key)
                .map(|fields| {
                    fields
                        .as_array()
                        .and_then(|f| f.iter().map(Field::parse).collect::<Option<Vec<_>>>())
                        .filter(|f| {
                            f.iter().all(|f| {
                                f.bits.range().len() <= 64
                                    && u32::from(*f.bits.range().end()) < bits
                            })
                        })
                        .ok_or_else(|| error(&format!("invalid {key}")))
                })
                .transpose()
        };

        let metadata = fields("metadata", 32)?.unwrap_or_default();
        for field in &metadata {
            if let Some(implies) = &field.implies
                && !metadata.iter().any(|f| f.name() == implies)
            {
                return Err(error(&format!("{} implies unknown field", field.name())));
            }
        }

        let vendor_ids = match value.get("vendor_id") {
            None => Vec::new(),
            Some(ids) => ids
                .as_array()
                .and_then(|ids| {
                    ids.iter()
                        .map(|id| id.as_u64()?.try_into().ok())
                        .collect::<Option<Vec<u16>>>()
                })
                .filter(|ids| !ids.is_empty())
                .ok_or_else(|| error("invalid vendor_id"))?,
        };

        Ok(Self {
            name: name.to_string(),
            opcode: value
                .get("opcode")
                .and_then(Value::as_str)
                .and_then(|o| o.parse().ok())
                .ok_or_else(|| error("invalid opcode"))?,
            target: parse_target(value).ok_or_else(|| error("invalid target"))?,
            vendor_ids,
            timeout: value
                .get("timeout")
                .map(|t| t.as_u64().ok_or_else(|| error("invalid timeout")))
                .transpose()?
                .map(Duration::from_millis),
            exclusive: match value.get("exclusive") {
                None => false,
                Some(e) => e.as_bool().ok_or_else(|| error("invalid exclusive"))?,
            },
            metadata,
            completion_metadata: fields("completion_metadata", 32)?,
            completion_data: fields("completion_data", 256)?,
        })
    }

    /// Returns name of the operation.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns opcode of the operation.
    pub fn opcode(&self) -> Opcode {
        self.opcode
    }

    /// Returns `"port"` or `"retimer"` if the operation can only be run on it.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// Returns vendors that support this operation, or empty if it is in the spec.
    pub fn vendor_ids(&self) -> &[u16] {
        &self.vendor_ids
    }

    /// Returns how long to wait for the completion if something else than the default is needed.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Returns `true` if nothing else should use the port once the operation is started.
    ///
    /// This lasts until all the testing is done, not just until the operation completes.
    pub fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    /// Returns fields of the operation metadata.
    pub fn metadata(&self) -> &[Field] {
        &self.metadata
    }

    /// Returns `true` if contents of the completion are known.
    pub fn is_completion_known(&self) -> bool {
        self.completion_metadata.is_some() || self.completion_data.is_some()
    }

    /// Returns values for all fields in the completion.
    pub fn completion<'a>(
        &'a self,
        target: Target,
        metadata: &[u8],
        data: &[u8],
    ) -> Vec<(&'a Field, u64)> {
        let mut values = self.decode_completion_metadata(target, metadata);
        values.extend(self.decode_completion_data(target, data));
        values
    }

    /// Returns values for all fields in the completion metadata.
    pub fn decode_completion_metadata(&self, target: Target, bytes: &[u8]) -> Vec<(&Field, u64)> {
        decode(self.completion_metadata.iter().flatten(), target, bytes)
    }

    /// Returns values for all fields in the completion data.
    pub fn decode_completion_data(&self, target: Target, bytes: &[u8]) -> Vec<(&Field, u64)> {
        decode(self.completion_data.iter().flatten(), target, bytes)
    }

    /// Returns values for all fields in the operation metadata. This is opposite of
    /// [`encode()`](Self::encode).
    pub fn decode_metadata(&self, target: Target, metadata: u32) -> Vec<(&Field, u64)> {
        decode(self.metadata.iter(), target, &metadata.to_le_bytes())
    }

    /// Converts `params` to operation metadata.
    ///
    /// These are name and value pairs. If `raw` metadata is given, the parameters are applied on
    /// top of it. Otherwise all the required fields must be there.
    pub fn encode(
        &self,
        target: Target,
        raw: Option<u32>,
        params: &[(String, String)],
    ) -> Result<u32> {
        let fields: Vec<_> = self
            .metadata
            .iter()
            .filter(|f| target.matches(f.target()))
            .collect();
        let mut metadata = raw.unwrap_or(0);

        if raw.is_none()
            && let Target::Port(adapter) = target
        {
            for field in fields.iter().filter(|f| f.is_adapter) {
                field.set(&mut metadata, adapter.into());
            }
        }

        let given = set_fields(&self.name, &fields, &mut metadata, params)?;

        if raw.is_none()
            && let Some(field) = fields
                .iter()
                .find(|f| f.required && !given.contains(&f.name()))
        {
            return Err(invalid_input(format!(
                "{} needs parameter {}",
                self.name,
                field.key()
            )));
        }

        // Some fields are ignored if another one is not set.
        for field in &fields {
            if given.contains(&field.name())
                && let Some(implies) = &field.implies
                && !given.contains(&implies.as_str())
                && let Some(implied) = fields.iter().find(|f| f.name() == implies)
            {
                implied.set(&mut metadata, 1);
            }
        }

        Ok(metadata)
    }
}

/// What is passed to an operation.
#[derive(Clone, Debug, Default)]
pub struct Params {
    /// Raw metadata. The fields are applied on top of it.
    pub metadata: Option<u32>,
    /// Raw data.
    pub data: Vec<u32>,
    /// Names and values of the metadata fields, see [`Operation::encode()`].
    pub fields: Vec<(String, String)>,
}

/// Port operation with everything that is needed to run it.
///
/// Use [`Operations::prepare()`] to create one.
#[derive(Clone, Debug)]
pub struct Request<'a> {
    operation: Option<&'a Operation>,
    target: Target,
    opcode: Opcode,
    metadata: u32,
    data: Vec<u32>,
    timeout: Duration,
}

impl<'a> Request<'a> {
    /// Returns the operation if it is known.
    pub fn operation(&self) -> Option<&'a Operation> {
        self.operation
    }

    /// Returns name of the operation, or the opcode if it is not known.
    pub fn name(&self) -> String {
        self.operation
            .map_or_else(|| self.opcode.to_string(), |o| o.name.clone())
    }

    /// Returns opcode of the operation.
    pub fn opcode(&self) -> Opcode {
        self.opcode
    }

    /// Returns metadata of the operation.
    pub fn metadata(&self) -> u32 {
        self.metadata
    }

    /// Returns data of the operation. The rest of it is zeroes.
    pub fn data(&self) -> &[u32] {
        &self.data
    }

    /// Changes how long to wait for the completion.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Returns what in this is against the USB4 spec.
    pub fn problem(&self) -> Option<String> {
        (self.operation.is_none() && !self.opcode.is_vendor_specific())
            .then(|| format!("opcode {} is reserved in the USB4 spec", self.opcode))
    }

    /// Returns `true` if [`run()`](Self::run) reserves the USB4 port first.
    ///
    /// This is the case if the operation is [exclusive](Operation::is_exclusive), and the kernel
    /// uses the port.
    pub fn needs_reserve(&self, sideband: &Sideband) -> bool {
        self.operation.is_some_and(|o| o.exclusive) && sideband.is_managed() == Some(true)
    }

    /// Runs the operation and waits for it to complete.
    ///
    /// Returns error if the operation did not succeed. The `sideband` must be the one this was
    /// prepared for.
    ///
    /// If the port is [reserved](Self::needs_reserve) and this fails it is returned back to the
    /// kernel. Otherwise call [`Sideband::set_managed()`] when all the testing is done.
    pub fn run(&self, sideband: &mut Sideband) -> Result<Response<'a>> {
        sideband.check_writable()?;

        if !self.needs_reserve(sideband) {
            return self.execute(sideband);
        }

        let link_up = sideband.reserve()?;

        // The result is not valid if nothing is received. For the others it is fine because test
        // equipment does not necessarily bring the link up.
        let result = if self.opcode == START_BER_TEST && !link_up {
            Err(Error::other("link is not up"))
        } else {
            self.execute(sideband)
        };
        if result.is_err() {
            sideband.set_managed(true)?;
        }
        result
    }

    fn execute(&self, sideband: &mut Sideband) -> Result<Response<'a>> {
        // If nothing is received the sideband can get stuck until the router is power cycled.
        if let Some(lane) = self.receiver_lane()
            && sideband.lane_state(lane)? == State::Cld
        {
            return Err(Error::other("link is not up"));
        }

        match sideband.run(self.opcode, self.metadata, &self.data, self.timeout)? {
            Completion::Success => self.response(sideband),
            Completion::Failed => Err(Error::other(format!("{} failed", self.name()))),
            Completion::NotSupported => {
                Err(Error::other(format!("{} is not supported", self.name())))
            }
        }
    }

    /// Returns lane that needs to be up when a BER test is started.
    fn receiver_lane(&self) -> Option<u8> {
        // Adapter field. There are more receivers than lanes if the link is asymmetric.
        (self.opcode == START_BER_TEST).then(|| u8::from(self.metadata >> 6 & 0x7 == 1))
    }

    fn response(&self, sideband: &Sideband) -> Result<Response<'a>> {
        let register = |offset| {
            sideband
                .register_by_offset(offset)
                .ok_or_else(|| Error::other("completion is not accessible"))
        };
        let metadata = register(sideband::METADATA)?;
        let data = register(sideband::DATA)?;

        Ok(Response {
            fields: self
                .operation
                .map(|o| o.completion(self.target, metadata.bytes(), data.bytes()))
                .unwrap_or_default(),
            metadata: metadata.dwords()[0],
            data: data.dwords(),
        })
    }
}

/// Completion of a successful operation.
#[derive(Clone, Debug)]
pub struct Response<'a> {
    /// Raw metadata.
    pub metadata: u32,
    /// Raw data.
    pub data: Vec<u32>,
    /// Values of all the fields if contents of the completion are known.
    pub fields: Vec<(&'a Field, u64)>,
}

/// All known port operations.
///
/// # Examples
/// ```
/// use tbtools::operation::{Operations, Target};
///
/// let operations = Operations::new().unwrap();
/// let target = Target::Port(1);
/// let operation = operations.find("START_BER_TEST", target, 0x8087).unwrap().unwrap();
///
/// let params = [("adapter", "rx0"), ("pattern", "prbs15")].map(|(n, v)| (n.into(), v.into()));
/// assert_eq!(operation.encode(target, None, &params).unwrap(), 0x201);
/// ```
#[derive(Clone, Debug)]
pub struct Operations(Vec<Operation>);

impl Operations {
    /// Returns the operations in the spec, and the vendor specific ones that are built in.
    pub fn new() -> Result<Self> {
        let contents = |name| DATA_DIR.get_file(name)?.contents_utf8();
        let mut operations = Self(
            parse_operations(contents("operations.json").unwrap())
                .map_err(|e| invalid_input(format!("operations.json: {e}")))?,
        );

        for entry in DATA_DIR.find("*-operations.json").unwrap() {
            if let Some(contents) = entry.as_file().and_then(|f| f.contents_utf8()) {
                operations.add(contents, entry.path())?;
            }
        }

        Ok(operations)
    }

    /// Adds vendor specific operations from a file.
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let contents = fs::read_to_string(path)
            .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        self.add(&contents, path)
    }

    fn add(&mut self, contents: &str, path: &Path) -> Result<()> {
        let error = |e: String| invalid_input(format!("{}: {e}", path.display()));
        let operations = parse_operations(contents).map_err(error)?;

        for operation in operations {
            let name = &operation.name;

            if operation.vendor_ids.is_empty() {
                return Err(error(format!("{name}: vendor_id is missing")));
            }
            if !operation.opcode.is_vendor_specific() {
                return Err(error(format!(
                    "{name}: second character of the opcode must be lower case letter"
                )));
            }
            if self.0.iter().any(|o| {
                (normalize(&o.name) == normalize(name) || o.opcode == operation.opcode)
                    && (o.vendor_ids.is_empty()
                        || o.vendor_ids
                            .iter()
                            .any(|v| operation.vendor_ids.contains(v)))
            }) {
                return Err(error(format!("{name}: already exists")));
            }

            self.0.push(operation);
        }

        Ok(())
    }

    /// Returns all the operations.
    pub fn all(&self) -> &[Operation] {
        &self.0
    }

    /// Finds operation by name or opcode that can be run on `target` made by `vendor`.
    ///
    /// Returns `None` if there is no such operation, and error if it is known but cannot be used
    /// here.
    pub fn find(&self, name: &str, target: Target, vendor: u16) -> Result<Option<&Operation>> {
        let opcode = name.parse::<Opcode>().ok();
        let by_name = |o: &&Operation| normalize(&o.name) == normalize(name);
        let by_vendor = |o: &&Operation| o.vendor_ids.is_empty() || o.vendor_ids.contains(&vendor);

        let Some(operation) = self
            .0
            .iter()
            .filter(by_vendor)
            .find(|o| by_name(o) || Some(o.opcode) == opcode)
        else {
            // The same opcode can be something else for other vendors so that is not an error.
            if self.0.iter().any(|o| by_name(&o)) {
                return Err(invalid_input(format!(
                    "{name} is not for devices of vendor {vendor:#06x}"
                )));
            }
            return Ok(None);
        };

        if !target.matches(operation.target()) {
            return Err(invalid_input(format!(
                "{} is only for {}s",
                operation.name,
                operation.target().unwrap_or_default()
            )));
        }

        Ok(Some(operation))
    }

    /// Prepares operation to be run through `sideband` of the given `target`.
    ///
    /// The `name` can be opcode as well. If the operation is not known only raw metadata and data
    /// can be passed to it.
    pub fn prepare(
        &self,
        name: &str,
        sideband: &Sideband,
        target: Target,
        params: Params,
    ) -> Result<Request<'_>> {
        let vendor = sideband
            .register_by_name("Vendor ID")
            .map(|r| r.dwords()[0] as u16)
            .unwrap_or_default();
        let operation = self.find(name, target, vendor)?;

        let (opcode, metadata) = match operation {
            Some(operation) => (
                operation.opcode,
                operation.encode(target, params.metadata, &params.fields)?,
            ),
            None => {
                let opcode: Opcode = name
                    .parse()
                    .map_err(|_| invalid_input(format!("unknown operation {name}")))?;

                if let Some((field, _)) = params.fields.first() {
                    return Err(invalid_input(format!(
                        "{opcode} is not known, use metadata and data instead of {field}"
                    )));
                }

                (opcode, params.metadata.unwrap_or(0))
            }
        };

        Ok(Request {
            operation,
            target,
            opcode,
            metadata,
            data: params.data,
            timeout: operation.and_then(|o| o.timeout).unwrap_or(DEFAULT_TIMEOUT),
        })
    }
}

/// Parses number that is decimal, or hexadecimal if it starts with `0x`.
pub fn parse_number(s: &str) -> Option<u32> {
    if s.starts_with("0x") {
        util::parse_hex(s)
    } else {
        s.parse().ok()
    }
}

fn parse_operations(contents: &str) -> std::result::Result<Vec<Operation>, String> {
    serde_json::from_str::<Value>(contents)
        .map_err(|e| e.to_string())?
        .as_array()
        .ok_or("array of operations expected")?
        .iter()
        .map(Operation::parse)
        .collect()
}

/// Sets values of the fields in the metadata of an operation. Returns names of the fields set.
pub(crate) fn set_fields<'a>(
    operation: &str,
    fields: &[&'a Field],
    metadata: &mut u32,
    params: &[(String, String)],
) -> Result<Vec<&'a str>> {
    let mut given = Vec::new();

    for (name, value) in params {
        let field = fields
            .iter()
            .find(|f| normalize(f.name()) == normalize(name))
            .ok_or_else(|| invalid_input(format!("{operation} does not have parameter {name}")))?;

        if given.contains(&field.name()) {
            return Err(invalid_input(format!("{} is given twice", field.key())));
        }

        field.set(metadata, field.parse_value(value)?);
        given.push(field.name());
    }

    Ok(given)
}

fn decode<'a>(
    fields: impl Iterator<Item = &'a Field>,
    target: Target,
    bytes: &[u8],
) -> Vec<(&'a Field, u64)> {
    fields
        .filter(|f| target.matches(f.target()))
        .map(|f| (f, extract_bits(bytes, f.bits.range())))
        .collect()
}

/// Returns `None` if the target is not valid.
fn parse_target(value: &Value) -> Option<Option<String>> {
    match value.get("target") {
        None => Some(None),
        Some(target) => match target.as_str()? {
            target @ ("port" | "retimer") => Some(Some(target.to_string())),
            _ => None,
        },
    }
}

pub(crate) fn normalize(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn key(name: &str, separator: char) -> String {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(&separator.to_string())
}

#[cfg(test)]
mod test {
    use super::*;

    const PORT: Target = Target::Port(3);
    const VENDOR: &str = r#"[
        {"name": "FOO_TEST", "opcode": "FoOT", "vendor_id": [4660], "timeout": 100,
         "metadata": [{"start_bit": 4, "end_bit": 7, "name": "Level"}],
         "completion_data": [{"start_bit": 8, "end_bit": 15, "name": "Result"}]}
    ]"#;

    fn encode(name: &str, target: Target, raw: Option<u32>, params: &[&str]) -> Result<u32> {
        let params: Vec<_> = params
            .iter()
            .map(|p| p.split_once('=').unwrap())
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect();
        Operations::new()?
            .find(name, target, 0x8087)?
            .unwrap()
            .encode(target, raw, &params)
    }

    #[test]
    fn spec_operations() {
        let operations = Operations::new().unwrap();

        for (i, a) in operations.all().iter().enumerate() {
            assert!(!a.opcode().is_vendor_specific(), "{}", a.name());
            for b in &operations.all()[i + 1..] {
                assert!(a.opcode() != b.opcode() && a.name() != b.name());
            }
        }
        let opcode = |name| operations.find(name, PORT, 0).unwrap().unwrap().opcode().0;
        assert_eq!(opcode("SET_TX_COMPLIANCE"), 0x4d435854);
        assert_eq!(opcode("END_BURST_TEST"), 0x52454242);
        assert_eq!(opcode("set-link-type"), 0x544b4e4c);
        assert_eq!(opcode("LSEN"), 0x4e45534c);
        assert_eq!(opcode("0x53524546"), 0x53524546);
    }

    #[test]
    fn metadata() {
        let tx = "SET_TX_COMPLIANCE";

        assert_eq!(
            encode(tx, PORT, None, &["adapter=all", "pattern=PRBS7", "ssc=1"]).unwrap(),
            3 | 7 << 6 | 3 << 9 | 1 << 28
        );
        // Preset is ignored by the hardware without Set Modifications.
        assert_eq!(
            encode(
                tx,
                Target::Retimer,
                None,
                &["adapter=tx1", "pattern=0", "preset=5"]
            )
            .unwrap(),
            1 << 6 | 5 << 13 | 1 << 17
        );
        assert_eq!(
            encode(
                tx,
                Target::Retimer,
                None,
                &[
                    "port=remote",
                    "adapter=0",
                    "pattern=wake1.0",
                    "preset=5",
                    "set-modifications=0"
                ]
            )
            .unwrap(),
            1 | 15 << 9 | 5 << 13
        );
        // Raw is the base for the others and nothing is required.
        assert_eq!(
            encode(tx, PORT, Some(0xffffffff), &["adapter=0"]).unwrap(),
            0xfffffe3f
        );
        assert_eq!(
            encode("LSEN", PORT, None, &["offline-mode=exit"]).unwrap(),
            1
        );
    }

    #[test]
    fn invalid_params() {
        let tx = "SET_TX_COMPLIANCE";

        for (target, params) in [
            (PORT, vec!["adapter=0"]),
            (PORT, vec!["pattern=0"]),
            (PORT, vec!["adapter=0", "pattern=nope"]),
            (PORT, vec!["adapter=0", "pattern=16"]),
            (PORT, vec!["adapter=0", "pattern=0", "forward=1"]),
            (PORT, vec!["adapter=0", "pattern=0", "adapter=1"]),
            (Target::Retimer, vec!["adapter=0", "pattern=0", "ssc=1"]),
        ] {
            assert!(encode(tx, target, None, &params).is_err(), "{params:?}");
        }
        assert!(encode("LSEN", PORT, None, &[]).is_err());
        assert!(encode("LAST", PORT, None, &[]).is_err());
    }

    #[test]
    fn completion() {
        let operations = Operations::new().unwrap();
        let operation = operations.find("EBER", PORT, 0).unwrap().unwrap();
        let data: Vec<_> = [0x9abcdef0u32, 0x56781234, 0x0001]
            .iter()
            .flat_map(|d| d.to_le_bytes())
            .collect();
        let values: Vec<_> = operation
            .completion(PORT, &[0; 4], &data)
            .iter()
            .map(|(f, v)| (f.column(), *v))
            .collect();

        assert_eq!(
            values,
            [
                ("dw_symbol_count".to_string(), 0x12349abcdef0),
                ("bit_trit_error_count".to_string(), 0x15678),
            ]
        );
    }

    #[test]
    fn vendor() {
        let mut operations = Operations::new().unwrap();
        let path = Path::new("test.json");

        operations.add(VENDOR, path).unwrap();

        let foo = operations.find("foo_test", PORT, 0x1234).unwrap().unwrap();
        assert_eq!(foo.timeout(), Some(Duration::from_millis(100)));
        let params = [("level".to_string(), "9".to_string())];
        assert_eq!(foo.encode(PORT, None, &params).unwrap(), 0x90);
        assert_eq!(foo.completion(PORT, &[], &[0, 0x42])[0].1, 0x42);

        // Not for this vendor. The opcode still can be used but the meaning is not known.
        assert!(operations.find("FOO_TEST", PORT, 0x8087).is_err());
        assert!(operations.find("FoOT", PORT, 0x8087).unwrap().is_none());

        // Same again, and then for another vendor.
        assert!(operations.add(VENDOR, path).is_err());
        operations
            .add(&VENDOR.replace("4660", "4661"), path)
            .unwrap();

        for (from, to) in [
            ("FoOT", "SBER"),
            ("FoOT", "FOOT"),
            ("FOO_TEST", "START_BER_TEST"),
            ("[4660]", "[]"),
            ("\"vendor_id\": [4660],", ""),
            ("\"end_bit\": 7", "\"end_bit\": 32"),
            ("\"timeout\"", "\"target\": \"cable\", \"timeout\""),
        ] {
            let mut operations = Operations::new().unwrap();
            assert!(
                operations.add(&VENDOR.replace(from, to), path).is_err(),
                "{to}"
            );
        }
    }

    #[test]
    fn prepare() {
        let operations = Operations::new().unwrap();
        let sideband = Sideband::from_saved(false, vec![(0, vec![0x87, 0x80, 0, 0])]);
        let target = Target::Port(1);
        let prepare = |name, params| operations.prepare(name, &sideband, target, params);
        let fields = |fields: &[(&str, &str)]| Params {
            fields: fields
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };

        let params = fields(&[("adapter", "rx0"), ("pattern", "prbs15")]);
        let request = prepare("SBER", params).unwrap();
        assert_eq!(request.name(), "START_BER_TEST");
        assert_eq!(request.metadata(), 0x201);
        assert_eq!(request.problem(), None);
        assert_eq!(request.receiver_lane(), Some(0));
        let params = fields(&[("adapter", "rx1"), ("pattern", "prbs15")]);
        let request = prepare("SBER", params).unwrap();
        assert_eq!(request.receiver_lane(), Some(1));
        let request = prepare("END_BER_TEST", fields(&[("adapter", "rx1")])).unwrap();
        assert_eq!(request.receiver_lane(), None);

        // Not known.
        let params = Params {
            metadata: Some(1),
            data: vec![2],
            ..Default::default()
        };
        let request = prepare("ZZZZ", params).unwrap();
        assert!(request.operation().is_none());
        assert_eq!(request.name(), "ZZZZ");
        assert_eq!((request.metadata(), request.data()), (1, &[2][..]));
        assert!(request.problem().unwrap().contains("ZZZZ"));
        assert_eq!(prepare("ZzZZ", Params::default()).unwrap().problem(), None);
        assert!(prepare("ZZZZ", fields(&[("adapter", "rx0")])).is_err());
        assert!(prepare("NOT_KNOWN", Params::default()).is_err());

        // No access to the hardware.
        assert!(request.run(&mut sideband.clone()).is_err());
    }

    #[test]
    fn exclusive() {
        let operations = Operations::new().unwrap();
        let exclusive: Vec<_> = operations
            .all()
            .iter()
            .filter(|o| o.is_exclusive() && o.vendor_ids().is_empty())
            .map(|o| o.opcode().to_string())
            .collect();
        assert_eq!(exclusive, ["TXCM", "RXCM", "SBER", "EEIT", "LFPT"]);

        let invalid = r#"[{"name": "A", "opcode": "AaAA", "exclusive": 1}]"#;
        assert!(parse_operations(invalid).is_err());
    }
}
