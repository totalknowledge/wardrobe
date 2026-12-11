use napi::bindgen_prelude::ValidateNapiValue;
use napi::{
    Env, JsArrayBuffer, JsBuffer, JsObject, JsTypedArray, JsTypedArrayValue, JsUnknown, NapiRaw,
    TypedArrayType, ValueType,
};
use wardrobe_embedded::{AccessMode, Command, DocumentMap, DocumentValue, WardrobeClient};

pub const NPM_PACKAGE_NAMES: &[&str] = &["@wardrobe/client", "@wardrobe/embedded"];
pub const CRATE_NAME: &str = "wardrobe-js-ts";
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_NETWORK_PORT: u16 = 24842;
pub const SUPPORTED_OPERATIONS: &[&str] = &[
    "read", "upsert", "delete", "inspect", "count", "compact", "create", "alter", "drop", "backup",
    "restore", "grant", "revoke", "status",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingDriverMode {
    Embedded,
    Network,
    UnixSocket,
}

impl BindingDriverMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::Network => "network",
            Self::UnixSocket => "unix-socket",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingTarget {
    pub mode: BindingDriverMode,
    pub requires_embedded_engine: bool,
    pub uses_socket_transport: bool,
}

impl BindingTarget {
    pub const fn new(mode: BindingDriverMode) -> Self {
        Self {
            mode,
            requires_embedded_engine: matches!(mode, BindingDriverMode::Embedded),
            uses_socket_transport: matches!(
                mode,
                BindingDriverMode::Network | BindingDriverMode::UnixSocket
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingPackageMetadata {
    pub crate_name: &'static str,
    pub npm_package_names: &'static [&'static str],
    pub version: &'static str,
    pub default_network_port: u16,
    pub operations: &'static [&'static str],
}

pub const fn package_metadata() -> BindingPackageMetadata {
    BindingPackageMetadata {
        crate_name: CRATE_NAME,
        npm_package_names: NPM_PACKAGE_NAMES,
        version: PACKAGE_VERSION,
        default_network_port: DEFAULT_NETWORK_PORT,
        operations: SUPPORTED_OPERATIONS,
    }
}

pub fn classify_connection_target(connection_string: &str) -> Result<BindingTarget, String> {
    let connection_string = connection_string.trim();
    if connection_string.is_empty() {
        return Err(String::from("Wardrobe connection string cannot be empty"));
    }

    let mode = if let Some(path) = connection_string.strip_prefix("wardrobe://local/") {
        embedded_mode(path)?
    } else if let Some(path) = connection_string.strip_prefix("wardrobe+file://") {
        embedded_mode(path)?
    } else if let Some(path) = connection_string.strip_prefix("file://") {
        embedded_mode(path)?
    } else if let Some(path) = connection_string.strip_prefix("wardrobe+unix://") {
        unix_socket_mode(path)?
    } else if let Some(path) = connection_string.strip_prefix("wardrobe://unix/") {
        unix_socket_mode(path)?
    } else if let Some(authority) = connection_string.strip_prefix("wardrobe://") {
        network_mode(authority)?
    } else if connection_string.contains("://") {
        return Err(format!(
            "Unsupported Wardrobe connection scheme: {connection_string}"
        ));
    } else {
        BindingDriverMode::Embedded
    };

    Ok(BindingTarget::new(mode))
}

fn embedded_mode(path: &str) -> Result<BindingDriverMode, String> {
    if path.is_empty() {
        return Err(String::from(
            "Embedded Wardrobe connection URI requires a file-system path",
        ));
    }

    Ok(BindingDriverMode::Embedded)
}

fn unix_socket_mode(path: &str) -> Result<BindingDriverMode, String> {
    if path.is_empty() {
        return Err(String::from(
            "Unix socket Wardrobe connection URI requires a socket path",
        ));
    }

    Ok(BindingDriverMode::UnixSocket)
}

fn network_mode(authority: &str) -> Result<BindingDriverMode, String> {
    let authority = authority.trim_matches('/');
    if authority.is_empty() {
        return Err(String::from(
            "Network Wardrobe connection URI requires a host",
        ));
    }

    if authority.contains('/') {
        return Err(String::from(
            "Network Wardrobe connection URI should not contain a path",
        ));
    }

    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(String::from(
                "Network Wardrobe connection URI requires a host before the port",
            ));
        }

        port.parse::<u16>()
            .map_err(|error| format!("Invalid Wardrobe network port '{port}': {error}"))?;
    }

    Ok(BindingDriverMode::Network)
}

#[napi_derive::napi]
pub struct NativeClient {
    client: Option<WardrobeClient>,
}

#[napi_derive::napi]
impl NativeClient {
    #[napi(factory)]
    pub fn open(target: String, access_mode: String) -> napi::Result<Self> {
        let mode = access_mode.parse::<AccessMode>().map_err(native_error)?;
        let client = WardrobeClient::open_with_mode(target, mode).map_err(native_error)?;
        Ok(Self {
            client: Some(client),
        })
    }

    #[napi]
    pub fn execute(&self, command_json: String) -> napi::Result<String> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("Wardrobe client is closed"))?;
        execute(client, parse_command(&command_json)?)
    }

    #[napi]
    pub fn execute_value(&self, env: Env, command: JsUnknown) -> napi::Result<JsUnknown> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("Wardrobe client is closed"))?;
        let parsed = if command.get_type()? == ValueType::String {
            let text = command.coerce_to_string()?.into_utf8()?.into_owned()?;
            Command::from_bytes(text.as_bytes()).map_err(native_error)?
        } else if command.get_type()? == ValueType::Object
            && (command.is_buffer()?
                || command.is_typedarray()?
                || is_js_arraybuffer(&env, &command))
        {
            let bytes = extract_js_binary(&env, command)?;
            Command::from_bytes(&bytes).map_err(native_error)?
        } else {
            let doc_value = js_to_document_value(&env, command)?
                .normalize_extended_json()
                .map_err(native_error)?;
            Command::from_document_value(doc_value).map_err(native_error)?
        };
        let result = client.execute_command(parsed).map_err(native_error)?;
        let result_value = result.to_document_value().map_err(native_error)?;
        document_value_to_js(&env, result_value)
    }

    #[napi]
    pub fn execute_bson(&self, env: Env, command_bson: JsUnknown) -> napi::Result<JsTypedArray> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("Wardrobe client is closed"))?;
        let bytes = if command_bson.get_type()? == ValueType::String {
            command_bson
                .coerce_to_string()?
                .into_utf8()?
                .into_owned()?
                .into_bytes()
        } else {
            extract_js_binary(&env, command_bson)?
        };
        let result = client.execute_bson(&bytes).map_err(native_error)?;
        bytes_to_js_uint8array(&env, result)
    }

    #[napi]
    pub fn close(&mut self) {
        self.client = None;
    }
}

fn native_error(error: impl ToString) -> napi::Error {
    napi::Error::from_reason(error.to_string())
}

fn is_js_arraybuffer(env: &Env, value: &JsUnknown) -> bool {
    match unsafe { JsArrayBuffer::validate(env.raw(), value.raw()) } {
        Ok(_) => true,
        Err(_) => false,
    }
}

fn extract_js_binary(env: &Env, value: JsUnknown) -> napi::Result<Vec<u8>> {
    if value.is_buffer()? {
        let buffer = JsBuffer::try_from(value)?;
        return Ok(buffer.into_value()?.as_ref().to_vec());
    }
    if value.is_typedarray()? {
        let typed = JsTypedArray::try_from(value)?;
        let view = typed.into_value()?;
        if view.typedarray_type != TypedArrayType::Uint8 {
            return Err(napi::Error::from_reason(
                "Expected Uint8Array, Buffer, or ArrayBuffer for binary value",
            ));
        }
        return Ok(<JsTypedArrayValue as AsRef<[u8]>>::as_ref(&view).to_vec());
    }
    if is_js_arraybuffer(env, &value) {
        let buffer = JsArrayBuffer::try_from(value)?;
        return Ok(buffer.into_value()?.as_ref().to_vec());
    }
    Err(napi::Error::from_reason(
        "Expected Uint8Array, Buffer, or ArrayBuffer for binary value",
    ))
}

fn bytes_to_js_uint8array(env: &Env, bytes: Vec<u8>) -> napi::Result<JsTypedArray> {
    let length = bytes.len();
    let buffer = env.create_arraybuffer_with_data(bytes)?;
    buffer
        .into_raw()
        .into_typedarray(TypedArrayType::Uint8, length, 0)
}

fn js_to_document_value(env: &Env, value: JsUnknown) -> napi::Result<DocumentValue> {
    match value.get_type()? {
        ValueType::Null | ValueType::Undefined => Ok(DocumentValue::Null),
        ValueType::Boolean => Ok(DocumentValue::Bool(value.coerce_to_bool()?.get_value()?)),
        ValueType::Number => {
            let number = value.coerce_to_number()?.get_double()?;
            if !number.is_finite() {
                return Err(napi::Error::from_reason(
                    "Non-finite floating-point value is not supported",
                ));
            }
            if number.fract() == 0.0
                && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&number)
            {
                Ok(DocumentValue::Int64(number as i64))
            } else {
                Ok(DocumentValue::Double(number))
            }
        }
        ValueType::String => Ok(DocumentValue::String(
            value.coerce_to_string()?.into_utf8()?.into_owned()?,
        )),
        ValueType::Object => {
            if value.is_buffer()? || value.is_typedarray()? || is_js_arraybuffer(env, &value) {
                return Ok(DocumentValue::binary(extract_js_binary(env, value)?));
            }
            if value.is_array()? {
                let array = value.coerce_to_object()?;
                let length = array.get_array_length()?;
                let mut items = Vec::with_capacity(length as usize);
                for index in 0..length {
                    let element: JsUnknown = array.get_element(index)?;
                    items.push(js_to_document_value(env, element)?);
                }
                return Ok(DocumentValue::Array(items));
            }
            let object = value.coerce_to_object()?;
            let keys = JsObject::keys(&object)?;
            let mut map = DocumentMap::new();
            for key in keys {
                let property: JsUnknown = object.get_named_property(&key)?;
                if property.get_type()? == ValueType::Undefined {
                    continue;
                }
                map.insert(key, js_to_document_value(env, property)?);
            }
            Ok(DocumentValue::Object(map))
        }
        other => Err(napi::Error::from_reason(format!(
            "Unsupported JavaScript value type for Wardrobe document: {other:?}"
        ))),
    }
}

fn document_value_to_js(env: &Env, value: DocumentValue) -> napi::Result<JsUnknown> {
    match value {
        DocumentValue::Null => Ok(env.get_null()?.into_unknown()),
        DocumentValue::Bool(b) => Ok(env.get_boolean(b)?.into_unknown()),
        DocumentValue::Int64(i) => Ok(env.create_int64(i)?.into_unknown()),
        DocumentValue::UInt64(u) => {
            if let Ok(signed) = i64::try_from(u) {
                Ok(env.create_int64(signed)?.into_unknown())
            } else {
                Ok(env.create_double(u as f64)?.into_unknown())
            }
        }
        DocumentValue::Double(f) => Ok(env.create_double(f)?.into_unknown()),
        DocumentValue::String(s) => Ok(env.create_string(&s)?.into_unknown()),
        DocumentValue::Binary(bin) => Ok(bytes_to_js_uint8array(env, bin.bytes)?.into_unknown()),
        DocumentValue::Array(items) => {
            let mut array = env.create_array_with_length(items.len())?;
            for (index, item) in items.into_iter().enumerate() {
                let index_u32 = u32::try_from(index)
                    .map_err(|_| napi::Error::from_reason("Array length exceeds u32"))?;
                array.set_element(index_u32, document_value_to_js(env, item)?)?;
            }
            Ok(array.into_unknown())
        }
        DocumentValue::Object(map) => {
            let mut object = env.create_object()?;
            for (key, item) in map {
                object.set_named_property(&key, document_value_to_js(env, item)?)?;
            }
            Ok(object.into_unknown())
        }
    }
}

fn parse_command(command_json: &str) -> napi::Result<Command> {
    Command::from_bytes(command_json.as_bytes()).map_err(native_error)
}

fn execute(client: &WardrobeClient, command: Command) -> napi::Result<String> {
    let result = client.execute_command(command).map_err(native_error)?;
    serde_json::to_string(&result).map_err(native_error)
}

#[napi_derive::napi]
pub fn execute_command(target: String, command_json: String) -> napi::Result<String> {
    let command = parse_command(&command_json)?;
    let client = WardrobeClient::open(target).map_err(native_error)?;
    execute(&client, command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_metadata_matches_npm_publish_readiness_values() {
        let metadata = package_metadata();

        assert_eq!(metadata.crate_name, "wardrobe-js-ts");
        assert_eq!(
            metadata.npm_package_names,
            &["@wardrobe/client", "@wardrobe/embedded"]
        );
        assert_eq!(metadata.version, "0.26.1211");
        assert_eq!(metadata.default_network_port, 24842);
        assert_eq!(
            metadata.operations,
            &[
                "read", "upsert", "delete", "inspect", "count", "compact", "create", "alter",
                "drop", "backup", "restore", "grant", "revoke", "status",
            ]
        );
    }

    #[test]
    fn classifies_connection_targets_with_core_rules() {
        assert_eq!(
            classify_connection_target("./data").unwrap(),
            BindingTarget::new(BindingDriverMode::Embedded)
        );
        assert_eq!(
            classify_connection_target("wardrobe://localhost").unwrap(),
            BindingTarget::new(BindingDriverMode::Network)
        );
        assert_eq!(
            classify_connection_target("wardrobe+unix:///tmp/wardrobe.sock").unwrap(),
            BindingTarget::new(BindingDriverMode::UnixSocket)
        );
    }

    #[test]
    fn rejects_invalid_connection_targets() {
        let error = classify_connection_target("https://example.com").unwrap_err();

        assert!(error.contains("Unsupported Wardrobe connection scheme"));
    }

    #[test]
    fn parse_command_supports_bom_extjson_and_123_byte_bson() {
        use wardrobe_embedded::bson::doc;

        let mut cmd_doc = doc! {
            "upsert": {
                "payload": {
                    "_id": "js-1",
                    "pad": "",
                },
                "filter": { "Drawer": "docs" },
                "options": {},
            }
        };
        let mut base = Vec::new();
        cmd_doc.to_writer(&mut base).unwrap();
        let pad = "j".repeat(123 - base.len());
        cmd_doc
            .get_document_mut("upsert")
            .unwrap()
            .get_document_mut("payload")
            .unwrap()
            .insert("pad", pad.clone());
        let mut bson_123 = Vec::new();
        cmd_doc.to_writer(&mut bson_123).unwrap();
        assert_eq!(bson_123.len(), 123);
        assert_eq!(bson_123[0], 0x7B);

        let from_bson = Command::from_bytes(&bson_123).expect("123-byte BSON command");
        let bom_extjson = format!(
            "\u{FEFF} {{\"upsert\":{{\"payload\":{{\"_id\":\"js-1\",\"pad\":\"{pad}\"}},\"filter\":{{\"Drawer\":\"docs\"}},\"options\":{{}}}}}}"
        );
        let from_json = parse_command(&bom_extjson).expect("BOM JSON command");
        assert_eq!(from_bson, from_json);
    }

    #[test]
    fn issue_2_js_ts_command_parser_uses_wardrobe_and_bay_terminology() {
        assert!(parse_command(r#"{"create":{"Wardrobe":{"wardrobe_name":"catalog"}}}"#).is_ok());
        assert!(
            parse_command(r#"{"create":{"Bay":{"wardrobe_name":"catalog","bay_name":"public"}}}"#)
                .is_ok()
        );
        assert!(parse_command(r#"{"status":"Wardrobes"}"#).is_ok());
        assert!(parse_command(r#"{"status":{"Bays":{"wardrobe_name":"catalog"}}}"#).is_ok());
        assert!(
            parse_command(r#"{"status":{"Drawers":{"wardrobe_name":"catalog","bay_name":"public"}}}"#)
                .is_ok()
        );

        assert!(parse_command(r#"{"create":{"Database":{"database_name":"catalog"}}}"#).is_err());
        assert!(parse_command(r#"{"status":"Databases"}"#).is_err());
        assert!(parse_command(r#"{"status":{"Schemas":{"database_name":"catalog"}}}"#).is_err());
    }

    #[test]
    fn null_bay_identifies_a_drawer_without_a_bay() {
        assert_eq!(
            parse_command(
                r#"{"create":{"Drawer":{"wardrobe_name":"garden","bay_name":null,"drawer_name":"flowers"}}}"#
            )
            .unwrap(),
            Command::Create(wardrobe_embedded::CreateRequest::drawer("garden", "", "flowers"))
        );
        assert_eq!(
            parse_command(r#"{"status":{"Drawers":{"wardrobe_name":"garden","bay_name":null}}}"#)
                .unwrap(),
            Command::Status(wardrobe_embedded::StatusRequest::drawers("garden", "").into_request())
        );
    }
}
