//! Shared request identity, strict JSON key checks, and typed terminal control actions.

use crate::terminal::backend::DispatchEvidence;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fmt;

pub const MAX_REQUEST_ID_BYTES: usize = 128;
pub const MAX_UPLOAD_NAME_BYTES: usize = 255;

/// Validated opaque UHP request or stream identifier.
///
/// Allowed alphabet: 1..=128 ASCII letters, digits, `.`, `_`, `:`, or `-`.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct RequestId(String);

impl RequestId {
    pub fn is_valid(raw: &str) -> bool {
        !raw.is_empty()
            && raw.len() <= MAX_REQUEST_ID_BYTES
            && raw.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-')
            })
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::is_valid(raw).then(|| Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for RequestId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Reject duplicate JSON object keys before deserializing into `Value`, which
/// would otherwise silently keep the last value and make validation ambiguous.
pub fn reject_duplicate_keys(bytes: &[u8]) -> Result<(), serde_json::Error> {
    struct Unique;
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(UniqueVisitor)
        }
    }
    struct UniqueVisitor;
    impl<'de> Visitor<'de> for UniqueVisitor {
        type Value = Unique;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("valid JSON without duplicate object keys")
        }
        fn visit_map<A>(self, mut map: A) -> Result<Unique, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut keys = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !keys.insert(key.clone()) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate object key: {key}"
                    )));
                }
                map.next_value::<Unique>()?;
            }
            Ok(Unique)
        }
        fn visit_seq<A>(self, mut sequence: A) -> Result<Unique, A::Error>
        where
            A: SeqAccess<'de>,
        {
            while sequence.next_element::<Unique>()?.is_some() {}
            Ok(Unique)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_string<E>(self, _: String) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_none<E>(self) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_unit<E>(self) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_some<D>(self, deserializer: D) -> Result<Unique, D::Error>
        where
            D: Deserializer<'de>,
        {
            Unique::deserialize(deserializer)
        }
        fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Unique, D::Error>
        where
            D: Deserializer<'de>,
        {
            Unique::deserialize(deserializer)
        }
        fn visit_bytes<E>(self, _: &[u8]) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_byte_buf<E>(self, _: Vec<u8>) -> Result<Unique, E> {
            Ok(Unique)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    Unique::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(())
}

/// Canonical tag for every control-stream terminal action.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TerminalControlActionKind {
    TypeLiteral,
    PasteText,
    SubmitText,
    PasteImage,
    UploadStart,
    UploadChunk,
    UploadFinish,
    UploadCancel,
    SetViewport,
    SendKey,
}

impl TerminalControlActionKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "type_literal" => Some(Self::TypeLiteral),
            "paste_text" => Some(Self::PasteText),
            "submit_text" => Some(Self::SubmitText),
            "paste_image" => Some(Self::PasteImage),
            "upload_start" => Some(Self::UploadStart),
            "upload_chunk" => Some(Self::UploadChunk),
            "upload_finish" => Some(Self::UploadFinish),
            "upload_cancel" => Some(Self::UploadCancel),
            "set_viewport" => Some(Self::SetViewport),
            "send_key" => Some(Self::SendKey),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TypeLiteral => "type_literal",
            Self::PasteText => "paste_text",
            Self::SubmitText => "submit_text",
            Self::PasteImage => "paste_image",
            Self::UploadStart => "upload_start",
            Self::UploadChunk => "upload_chunk",
            Self::UploadFinish => "upload_finish",
            Self::UploadCancel => "upload_cancel",
            Self::SetViewport => "set_viewport",
            Self::SendKey => "send_key",
        }
    }
}

/// Validated terminal control-stream action with bounded typed parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalControlAction {
    TypeLiteral {
        text: String,
    },
    PasteText {
        text: String,
    },
    SubmitText {
        text: String,
    },
    PasteImage {
        png_base64: String,
    },
    UploadStart {
        name: String,
        size: usize,
    },
    UploadChunk {
        upload_id: String,
        offset: usize,
        data_base64: String,
    },
    UploadFinish {
        upload_id: String,
    },
    UploadCancel {
        upload_id: String,
    },
    SetViewport {
        cols: u16,
        rows: u16,
    },
    SendKey {
        key: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlActionError {
    pub code: &'static str,
    pub message: &'static str,
    pub dispatch: Option<DispatchEvidence>,
}

impl ControlActionError {
    const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            dispatch: None,
        }
    }

    const fn invalid_params(message: &'static str) -> Self {
        Self::new("invalid_params", message)
    }

    const fn rejected(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            dispatch: Some(DispatchEvidence::Rejected),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalControlError {
    pub id: Option<RequestId>,
    pub code: &'static str,
    pub message: &'static str,
    pub dispatch: Option<DispatchEvidence>,
}

impl TerminalControlError {
    pub fn id_str(&self) -> &str {
        self.id.as_ref().map_or("0", RequestId::as_str)
    }

    pub fn to_response_json(&self) -> Value {
        let mut error = Map::new();
        error.insert("code".into(), json!(self.code));
        error.insert("message".into(), json!(self.message));
        if let Some(dispatch) = self.dispatch {
            error.insert("dispatch".into(), json!(dispatch.as_str()));
        }
        json!({
            "id": self.id_str(),
            "error": Value::Object(error),
        })
    }
}

impl TerminalControlAction {
    #[cfg(test)]
    pub const fn kind(&self) -> TerminalControlActionKind {
        match self {
            Self::TypeLiteral { .. } => TerminalControlActionKind::TypeLiteral,
            Self::PasteText { .. } => TerminalControlActionKind::PasteText,
            Self::SubmitText { .. } => TerminalControlActionKind::SubmitText,
            Self::PasteImage { .. } => TerminalControlActionKind::PasteImage,
            Self::UploadStart { .. } => TerminalControlActionKind::UploadStart,
            Self::UploadChunk { .. } => TerminalControlActionKind::UploadChunk,
            Self::UploadFinish { .. } => TerminalControlActionKind::UploadFinish,
            Self::UploadCancel { .. } => TerminalControlActionKind::UploadCancel,
            Self::SetViewport { .. } => TerminalControlActionKind::SetViewport,
            Self::SendKey { .. } => TerminalControlActionKind::SendKey,
        }
    }

    #[cfg(test)]
    pub const fn as_str(&self) -> &'static str {
        self.kind().as_str()
    }

    /// Validate one action name and its exact parameter object against all
    /// shared UHP terminal limits.
    pub fn parse(action: &str, params: &Map<String, Value>) -> Result<Self, ControlActionError> {
        let Some(kind) = TerminalControlActionKind::parse(action) else {
            return Err(ControlActionError::invalid_params(
                "unknown terminal control action",
            ));
        };
        match kind {
            TerminalControlActionKind::TypeLiteral => {
                let text = bounded_input_text(params)?;
                Ok(Self::TypeLiteral { text })
            }
            TerminalControlActionKind::PasteText => {
                let text = bounded_input_text(params)?;
                Ok(Self::PasteText { text })
            }
            TerminalControlActionKind::SubmitText => {
                let text = bounded_input_text(params)?;
                Ok(Self::SubmitText { text })
            }
            TerminalControlActionKind::PasteImage => {
                if params.len() != 1 {
                    return Err(ControlActionError::invalid_params(
                        "paste_image requires only png_base64",
                    ));
                }
                let encoded = params
                    .get("png_base64")
                    .and_then(Value::as_str)
                    .filter(|encoded| {
                        valid_base64_envelope(
                            encoded,
                            crate::clipboard_image::MAX_WEB_PNG_BASE64_BYTES,
                        )
                    })
                    .ok_or_else(|| {
                        ControlActionError::invalid_params(
                            "png_base64 must be a bounded PNG encoding",
                        )
                    })?;
                Ok(Self::PasteImage {
                    png_base64: encoded.to_owned(),
                })
            }
            TerminalControlActionKind::UploadStart => {
                if params.len() != 2 || !params.contains_key("name") || !params.contains_key("size")
                {
                    return Err(ControlActionError::invalid_params(
                        "upload_start requires only name and size",
                    ));
                }
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| {
                        !name.is_empty()
                            && name.len() <= MAX_UPLOAD_NAME_BYTES
                            && !name.chars().any(char::is_control)
                    })
                    .ok_or_else(|| {
                        ControlActionError::invalid_params(
                            "upload name must be a non-empty bounded string without control characters",
                        )
                    })?;
                let raw_size = params.get("size").and_then(Value::as_u64).ok_or_else(|| {
                    ControlActionError::invalid_params("upload size must be an integer")
                })?;
                if raw_size == 0 || raw_size > crate::terminal::upload::MAX_UPLOAD_BYTES as u64 {
                    return Err(ControlActionError::new(
                        "upload_failed",
                        "terminal upload could not be started",
                    ));
                }
                let size = usize::try_from(raw_size).expect("bounded upload size fits in usize");
                Ok(Self::UploadStart {
                    name: name.to_owned(),
                    size,
                })
            }
            TerminalControlActionKind::UploadChunk => {
                if params.len() != 3 {
                    return Err(ControlActionError::invalid_params(
                        "upload_chunk requires only upload_id, offset, and data_base64",
                    ));
                }
                let upload_id = required_upload_id(params)?;
                let offset = params
                    .get("offset")
                    .and_then(Value::as_u64)
                    .and_then(|offset| usize::try_from(offset).ok())
                    .filter(|&offset| offset <= crate::terminal::upload::MAX_UPLOAD_BYTES)
                    .ok_or_else(|| {
                        ControlActionError::invalid_params(
                            "upload offset must be a bounded non-negative integer",
                        )
                    })?;
                let data_base64 = params
                    .get("data_base64")
                    .and_then(Value::as_str)
                    .filter(|encoded| {
                        valid_base64_envelope(
                            encoded,
                            crate::terminal::upload::MAX_CHUNK_BASE64_BYTES,
                        )
                    })
                    .ok_or_else(|| {
                        ControlActionError::invalid_params(
                            "data_base64 must be a bounded base64 chunk",
                        )
                    })?;
                Ok(Self::UploadChunk {
                    upload_id,
                    offset,
                    data_base64: data_base64.to_owned(),
                })
            }
            TerminalControlActionKind::UploadFinish => {
                if params.len() != 1 {
                    return Err(ControlActionError::invalid_params(
                        "upload_finish requires only upload_id",
                    ));
                }
                Ok(Self::UploadFinish {
                    upload_id: required_upload_id(params)?,
                })
            }
            TerminalControlActionKind::UploadCancel => {
                if params.len() != 1 {
                    return Err(ControlActionError::invalid_params(
                        "upload_cancel requires only upload_id",
                    ));
                }
                Ok(Self::UploadCancel {
                    upload_id: required_upload_id(params)?,
                })
            }
            TerminalControlActionKind::SetViewport => {
                if params.len() != 2 {
                    return Err(ControlActionError::invalid_params(
                        "set_viewport requires only bounded cols and rows",
                    ));
                }
                let cols = crate::terminal::backend::viewport_dimension(
                    params.get("cols"),
                    crate::terminal::backend::MAX_VIEWPORT_COLS,
                );
                let rows = crate::terminal::backend::viewport_dimension(
                    params.get("rows"),
                    crate::terminal::backend::MAX_VIEWPORT_ROWS,
                );
                let (Some(cols), Some(rows)) = (cols, rows) else {
                    return Err(ControlActionError::invalid_params(
                        "set_viewport requires only bounded cols and rows",
                    ));
                };
                Ok(Self::SetViewport { cols, rows })
            }
            TerminalControlActionKind::SendKey => {
                if params.keys().any(|key| key != "key") {
                    return Err(ControlActionError::invalid_params(
                        "control action contains an unknown parameter",
                    ));
                }
                let Some(key) = params.get("key").and_then(Value::as_str) else {
                    return Err(ControlActionError::rejected(
                        "invalid_params",
                        "required key field is missing",
                    ));
                };
                if crate::terminal::backend::control_key(key).is_none() {
                    return Err(ControlActionError::rejected(
                        "invalid_params",
                        "unsupported logical key",
                    ));
                }
                Ok(Self::SendKey {
                    key: key.to_owned(),
                })
            }
        }
    }

    #[cfg(test)]
    pub fn to_params_json(&self) -> Map<String, Value> {
        let mut params = Map::new();
        match self {
            Self::TypeLiteral { text } | Self::PasteText { text } | Self::SubmitText { text } => {
                params.insert("text".into(), Value::String(text.clone()));
            }
            Self::PasteImage { png_base64 } => {
                params.insert("png_base64".into(), Value::String(png_base64.clone()));
            }
            Self::UploadStart { name, size } => {
                params.insert("name".into(), Value::String(name.clone()));
                params.insert("size".into(), json!(*size));
            }
            Self::UploadChunk {
                upload_id,
                offset,
                data_base64,
            } => {
                params.insert("upload_id".into(), Value::String(upload_id.clone()));
                params.insert("offset".into(), json!(*offset));
                params.insert("data_base64".into(), Value::String(data_base64.clone()));
            }
            Self::UploadFinish { upload_id } | Self::UploadCancel { upload_id } => {
                params.insert("upload_id".into(), Value::String(upload_id.clone()));
            }
            Self::SetViewport { cols, rows } => {
                params.insert("cols".into(), json!(*cols));
                params.insert("rows".into(), json!(*rows));
            }
            Self::SendKey { key } => {
                params.insert("key".into(), Value::String(key.clone()));
            }
        }
        params
    }

    #[cfg(test)]
    pub fn to_frame_json(&self, id: &RequestId) -> Value {
        json!({
            "id": id.as_str(),
            "action": self.as_str(),
            "params": self.to_params_json(),
        })
    }
}

/// Validated `{id, action, params}` frame sent over a terminal control stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalControlFrame {
    pub id: RequestId,
    pub action: TerminalControlAction,
}

impl TerminalControlFrame {
    pub fn parse_str(frame: &str) -> Result<Self, TerminalControlError> {
        Self::parse_bytes(frame.as_bytes())
    }

    pub fn parse_bytes(frame: &[u8]) -> Result<Self, TerminalControlError> {
        if reject_duplicate_keys(frame).is_err() {
            return Err(TerminalControlError {
                id: None,
                code: "invalid_request",
                message: "bad json",
                dispatch: None,
            });
        }
        let value: Value = serde_json::from_slice(frame).map_err(|_| TerminalControlError {
            id: None,
            code: "invalid_request",
            message: "bad json",
            dispatch: None,
        })?;
        let raw_id = value.get("id").and_then(Value::as_str);
        let id = raw_id.and_then(RequestId::parse);
        let valid_envelope = value.as_object().is_some_and(|object| {
            object
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "action" | "params"))
                && id.is_some()
                && value.get("action").is_some_and(Value::is_string)
                && value.get("params").is_some_and(Value::is_object)
        });
        if !valid_envelope {
            return Err(TerminalControlError {
                id,
                code: "invalid_request",
                message: "invalid terminal control frame",
                dispatch: None,
            });
        }
        let id = id.expect("envelope validated id");
        let action_name = value["action"]
            .as_str()
            .expect("envelope validated action string");
        let params = value["params"]
            .as_object()
            .expect("envelope validated params object");
        let action = TerminalControlAction::parse(action_name, params).map_err(|err| {
            TerminalControlError {
                id: Some(id.clone()),
                code: err.code,
                message: err.message,
                dispatch: err.dispatch,
            }
        })?;
        Ok(Self { id, action })
    }
}

fn bounded_input_text(params: &Map<String, Value>) -> Result<String, ControlActionError> {
    if params.keys().any(|key| key != "text") {
        return Err(ControlActionError::invalid_params(
            "control action contains an unknown parameter",
        ));
    }
    let Some(text) = params.get("text").and_then(Value::as_str) else {
        return Err(ControlActionError::rejected(
            "invalid_params",
            "required text field is missing",
        ));
    };
    if text.is_empty() {
        return Err(ControlActionError::rejected(
            "invalid_params",
            "text must be a non-empty bounded string",
        ));
    }
    if text.len() > crate::terminal::backend::MAX_INPUT_BYTES {
        return Err(ControlActionError::rejected(
            "input_too_large",
            "text field exceeds the protocol limit",
        ));
    }
    Ok(text.to_owned())
}

fn required_upload_id(params: &Map<String, Value>) -> Result<String, ControlActionError> {
    params
        .get("upload_id")
        .and_then(Value::as_str)
        .filter(|upload_id| crate::terminal::backend::valid_id(upload_id))
        .map(str::to_owned)
        .ok_or_else(|| {
            ControlActionError::invalid_params("upload_id must be a valid upload identifier")
        })
}

fn valid_base64_envelope(encoded: &str, max_bytes: usize) -> bool {
    !encoded.is_empty() && encoded.len() <= max_bytes && encoded.len().is_multiple_of(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_UPLOAD_ID: &str = "11111111111111111111111111111111";

    #[test]
    fn request_id_enforces_exact_ascii_alphabet_and_bounds() {
        for valid in [
            "1",
            "stream-a:1",
            "req_0.a-Z:9",
            &"a".repeat(MAX_REQUEST_ID_BYTES),
        ] {
            let parsed =
                RequestId::parse(valid).unwrap_or_else(|| panic!("expected valid: {valid}"));
            assert_eq!(parsed.as_str(), valid);
            assert!(RequestId::is_valid(valid));
        }
        for invalid in [
            "",
            "stream/a",
            "unicode-é",
            "has space",
            "bad\nid",
            &"a".repeat(MAX_REQUEST_ID_BYTES + 1),
        ] {
            assert!(
                RequestId::parse(invalid).is_none(),
                "expected invalid: {invalid:?}"
            );
            assert!(!RequestId::is_valid(invalid));
        }
    }

    #[test]
    fn duplicate_json_keys_are_rejected_at_any_depth() {
        assert!(reject_duplicate_keys(
            br#"{"id":"1","action":"send_key","params":{"key":"enter"}}"#
        )
        .is_ok());
        assert!(reject_duplicate_keys(br#"{"id":"1","id":"2"}"#).is_err());
        assert!(reject_duplicate_keys(br#"{"id":"1","params":{"key":"a","key":"b"}}"#).is_err());
        assert!(reject_duplicate_keys(br#"{"id":"1","list":[{"a":1,"a":2}]}"#).is_err());
    }

    #[test]
    fn terminal_control_frames_parse_and_round_trip_every_variant() {
        let valid_frames = [
            json!({"id":"type-1","action":"type_literal","params":{"text":"safe text"}}),
            json!({"id":"input-1","action":"submit_text","params":{"text":"echo ok"}}),
            json!({"id":"paste-1","action":"paste_text","params":{"text":"first\nsecond"}}),
            json!({"id":"image-1","action":"paste_image","params":{"png_base64":"aGVsbA=="}}),
            json!({"id":"upload-1","action":"upload_start","params":{"name":"notes.txt","size":5}}),
            json!({"id":"upload-2","action":"upload_chunk","params":{"upload_id":TEST_UPLOAD_ID,"offset":0,"data_base64":"aGVsbG8="}}),
            json!({"id":"upload-3","action":"upload_finish","params":{"upload_id":TEST_UPLOAD_ID}}),
            json!({"id":"upload-4","action":"upload_cancel","params":{"upload_id":TEST_UPLOAD_ID}}),
            json!({"id":"size-1","action":"set_viewport","params":{"cols":40,"rows":18}}),
            json!({"id":"key-1","action":"send_key","params":{"key":"ctrl-c"}}),
            json!({"id":"key-2","action":"send_key","params":{"key":"ctrl-k"}}),
            json!({"id":"key-3","action":"send_key","params":{"key":"alt-d"}}),
            json!({"id":"key-4","action":"send_key","params":{"key":"ctrl-r"}}),
            json!({"id":"key-5","action":"send_key","params":{"key":"ctrl-a"}}),
            json!({"id":"key-6","action":"send_key","params":{"key":"ctrl-z"}}),
            json!({"id":"key-7","action":"send_key","params":{"key":"shift-enter"}}),
            json!({"id":"key-8","action":"send_key","params":{"key":"ctrl-shift-left"}}),
            json!({"id":"key-9","action":"send_key","params":{"key":"ctrl-space"}}),
        ];
        for frame in valid_frames {
            let parsed = TerminalControlFrame::parse_str(&frame.to_string())
                .unwrap_or_else(|err| panic!("expected valid frame {frame}: {err:?}"));
            assert_eq!(parsed.action.to_frame_json(&parsed.id), frame);
            assert_eq!(
                TerminalControlActionKind::parse(parsed.action.as_str()),
                Some(parsed.action.kind())
            );
        }
    }

    #[test]
    fn terminal_control_frames_reject_malformed_extra_and_overlimit_inputs() {
        let too_long_text = "x".repeat(crate::terminal::backend::MAX_INPUT_BYTES + 1);
        let too_long_png = "A".repeat(crate::clipboard_image::MAX_WEB_PNG_BASE64_BYTES + 4);
        let too_long_chunk = "A".repeat(crate::terminal::upload::MAX_CHUNK_BASE64_BYTES + 4);
        let cases: &[(&str, &str)] = &[
            ("{", "invalid_request"),
            (
                r#"{"id":"dup","id":"dup","action":"send_key","params":{"key":"enter"}}"#,
                "invalid_request",
            ),
            (
                r#"{"id":"bad/id","action":"send_key","params":{"key":"enter"}}"#,
                "invalid_request",
            ),
            (
                r#"{"id":"env-1","action":"send_key","params":{"key":"enter"},"extra":true}"#,
                "invalid_request",
            ),
            (
                r#"{"id":"run-1","action":"pane.run","params":{"text":"id"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"input-1","action":"submit_text","params":{"text":""}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"input-2","action":"submit_text","params":{"text":"ok","extra":true}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"image-1","action":"paste_image","params":{"png_base64":"abc"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"upload-1","action":"upload_start","params":{"name":"a\nb","size":5}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"upload-2","action":"upload_start","params":{"name":"a.txt","size":0}}"#,
                "upload_failed",
            ),
            (
                r#"{"id":"upload-2b","action":"upload_start","params":{"name":"a.txt","size":"5"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"upload-3","action":"upload_chunk","params":{"upload_id":"short","offset":0,"data_base64":"AAAA"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"upload-4","action":"upload_chunk","params":{"upload_id":"11111111111111111111111111111111","offset":0,"data_base64":"AAA"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"upload-5","action":"upload_finish","params":{"upload_id":"bad"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"upload-6","action":"upload_cancel","params":{"upload_id":"11111111111111111111111111111111","extra":1}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"size-1","action":"set_viewport","params":{"cols":1,"rows":18}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"size-2","action":"set_viewport","params":{"cols":40,"rows":18,"pane_id":"7"}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"size-3","action":"set_viewport","params":{"cols":"40","rows":18}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"size-4","action":"set_viewport","params":{"cols":40}}"#,
                "invalid_params",
            ),
            (
                r#"{"id":"key-1","action":"send_key","params":{"key":"raw-bytes"}}"#,
                "invalid_params",
            ),
        ];
        for (raw, expected_code) in cases {
            let err = TerminalControlFrame::parse_str(raw)
                .expect_err(&format!("expected rejection for {raw}"));
            assert_eq!(err.code, *expected_code, "frame={raw}");
        }
        for (oversized, expected_code, expected_dispatch) in [
            (
                json!({"id":"t","action":"type_literal","params":{"text":too_long_text}}),
                "input_too_large",
                Some(DispatchEvidence::Rejected),
            ),
            (
                json!({"id":"pt","action":"paste_text","params":{"text":too_long_text}}),
                "input_too_large",
                Some(DispatchEvidence::Rejected),
            ),
            (
                json!({"id":"st","action":"submit_text","params":{"text":too_long_text}}),
                "input_too_large",
                Some(DispatchEvidence::Rejected),
            ),
            (
                json!({"id":"k","action":"send_key","params":{"key":"raw-bytes"}}),
                "invalid_params",
                Some(DispatchEvidence::Rejected),
            ),
            (
                json!({"id":"km","action":"send_key","params":{}}),
                "invalid_params",
                Some(DispatchEvidence::Rejected),
            ),
            (
                json!({"id":"p","action":"paste_image","params":{"png_base64":too_long_png}}),
                "invalid_params",
                None,
            ),
            (
                json!({"id":"u","action":"upload_start","params":{"name":"a.txt","size":crate::terminal::upload::MAX_UPLOAD_BYTES + 1}}),
                "upload_failed",
                None,
            ),
            (
                json!({"id":"u0","action":"upload_start","params":{"name":"a.txt","size":0}}),
                "upload_failed",
                None,
            ),
            (
                json!({"id":"n","action":"upload_start","params":{"name":"a".repeat(MAX_UPLOAD_NAME_BYTES + 1),"size":1}}),
                "invalid_params",
                None,
            ),
            (
                json!({"id":"c","action":"upload_chunk","params":{"upload_id":TEST_UPLOAD_ID,"offset":crate::terminal::upload::MAX_UPLOAD_BYTES + 1,"data_base64":"AAAA"}}),
                "invalid_params",
                None,
            ),
            (
                json!({"id":"d","action":"upload_chunk","params":{"upload_id":TEST_UPLOAD_ID,"offset":0,"data_base64":too_long_chunk}}),
                "invalid_params",
                None,
            ),
        ] {
            let err = TerminalControlFrame::parse_str(&oversized.to_string()).unwrap_err();
            assert_eq!(err.code, expected_code, "frame={oversized}");
            assert_eq!(err.dispatch, expected_dispatch, "frame={oversized}");
            let envelope = err.to_response_json();
            assert_eq!(envelope["error"]["code"], expected_code);
            assert_eq!(
                envelope["error"].get("dispatch").and_then(Value::as_str),
                expected_dispatch.map(DispatchEvidence::as_str),
                "frame={oversized}"
            );
        }
    }
}
