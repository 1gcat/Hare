use std::fmt;

use serde::de::{self, DeserializeOwned, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};

use crate::error::JsonRpcError;

/// JSON-RPC 2.0 请求标识符（跨进程序列化，untagged）。
///
/// 使用范围：宿主与插件的 `Request`、`Response` 信封及 `$/cancelRequest` 取消通知。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// 数值型请求 ID（宿主与 SDK 默认生成单调递增无符号整数）。
    Number(u64),
    /// 字符串型请求 ID（兼容外部或自定义 JSON-RPC 2.0 实现）。
    String(String),
}

impl From<u64> for RequestId {
    fn from(id: u64) -> Self {
        Self::Number(id)
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{}", n),
            Self::String(s) => write!(f, "{}", s),
        }
    }
}

/// JSON-RPC 2.0 协议版本常量。
const JSONRPC_VERSION: &str = "2.0";

/// 校验反序列化得到的 `jsonrpc` 字段必须存在且等于 `"2.0"`。
///
/// 参数：`jsonrpc` - 信封中提取出的版本字段值。
/// 返回：合法版本号 `"2.0"`；缺失或版本不匹配时返回 serde 反序列化错误。
fn validate_jsonrpc_version<E: de::Error>(jsonrpc: Option<String>) -> Result<String, E> {
    let version = jsonrpc.ok_or_else(|| de::Error::missing_field("jsonrpc"))?;
    if version != JSONRPC_VERSION {
        return Err(de::Error::custom(format!(
            "unsupported jsonrpc version: {}",
            version
        )));
    }
    Ok(version)
}

/// 将任意可序列化载荷直接编码为 JSON-RPC 原始片段（跳过 `serde_json::Value` DOM 构建）。
///
/// 参数：`value` - 待序列化的强类型载荷。
/// 返回：紧凑 JSON 文本包装的 `Box<RawValue>`。
pub fn to_raw<T: Serialize + ?Sized>(value: &T) -> Result<Box<RawValue>, serde_json::Error> {
    to_raw_value(value)
}

/// 从可选 `RawValue` 切片直接反序列化强类型载荷（`None` 按 JSON `null` 处理，避免双重 DOM 解析）。
///
/// 参数：`raw` - 信封持有的可选原始 JSON 切片。
/// 返回：反序列化得到的目标类型 `T`。
pub fn parse_raw<T: DeserializeOwned>(raw: Option<&RawValue>) -> Result<T, serde_json::Error> {
    match raw {
        Some(raw) => serde_json::from_str(raw.get()),
        None => serde_json::from_str("null"),
    }
}

/// 判断可选 `RawValue` 是否表示 JSON `null`（`None` 或去空白后等于 `"null"`）。
fn is_raw_null(raw: Option<&RawValue>) -> bool {
    match raw {
        None => true,
        Some(r) => r.get().trim() == "null",
    }
}

/// 校验并配对 JSON-RPC 2.0 响应的 `result` 与 `error` 字段（由 `ResponseVisitor` 与 `MessageVisitor` 共用）。
fn resolve_response_fields<E: de::Error>(
    has_result: bool,
    result_val: Option<Box<RawValue>>,
    error_val: Option<JsonRpcError>,
) -> Result<(Option<Box<RawValue>>, Option<JsonRpcError>), E> {
    // `Response::err` 序列化会写出 `"result": null, "error": {...}`；
    // `Response::ok(id, None)` 会写出 `"result": null, "error": null`。
    // 仅当 `error` 为 `Some` 且 `result` 为非 null 时视为双字段冲突；
    // 当 `error` 为 `None` 时必须显式存在 `"result"` 键（值可为 null）。
    match error_val {
        Some(err) => {
            if !is_raw_null(result_val.as_deref()) {
                return Err(de::Error::custom(
                    "response must not contain both result and error",
                ));
            }
            Ok((None, Some(err)))
        }
        None => {
            if !has_result {
                return Err(de::Error::custom(
                    "response must contain either result or error",
                ));
            }
            Ok((result_val, None))
        }
    }
}

/// JSON-RPC 2.0 传输信封，单遍直解区分 Request / Response / Notification（不构建中间 `Content` DOM）。
#[derive(Debug, Clone)]
pub enum Message {
    /// 需要响应的请求消息（含 `id` 与 `method`）。
    Request(Request),
    /// 对请求的响应消息（含 `id` 以及 `result` 或 `error`）。
    Response(Response),
    /// 单向通知消息（不含 `id`，含 `method`）。
    Notification(Notification),
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Request(req) => req.serialize(serializer),
            Self::Response(resp) => resp.serialize(serializer),
            Self::Notification(notif) => notif.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MessageVisitor;

        impl<'de> Visitor<'de> for MessageVisitor {
            type Value = Message;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC 2.0 message object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Message, A::Error> {
                let mut jsonrpc: Option<String> = None;
                let mut id: Option<RequestId> = None;
                let mut method: Option<String> = None;
                let mut has_params = false;
                let mut params: Option<Box<RawValue>> = None;
                let mut has_result = false;
                let mut result_val: Option<Box<RawValue>> = None;
                let mut has_error_key = false;
                let mut error_val: Option<JsonRpcError> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "jsonrpc" => {
                            if jsonrpc.is_some() {
                                return Err(de::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "method" => {
                            if method.is_some() {
                                return Err(de::Error::duplicate_field("method"));
                            }
                            method = Some(map.next_value()?);
                        }
                        "params" => {
                            if has_params {
                                return Err(de::Error::duplicate_field("params"));
                            }
                            has_params = true;
                            params = map.next_value()?;
                        }
                        "result" => {
                            if has_result {
                                return Err(de::Error::duplicate_field("result"));
                            }
                            has_result = true;
                            result_val = map.next_value()?;
                        }
                        "error" => {
                            if has_error_key {
                                return Err(de::Error::duplicate_field("error"));
                            }
                            has_error_key = true;
                            error_val = map.next_value()?;
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                let jsonrpc = validate_jsonrpc_version(jsonrpc)?;

                if let Some(method) = method {
                    if has_result || has_error_key {
                        return Err(de::Error::custom(
                            "request/notification envelope must not contain result or error",
                        ));
                    }
                    return Ok(match id {
                        Some(id) => Message::Request(Request {
                            jsonrpc,
                            id,
                            method,
                            params,
                        }),
                        None => Message::Notification(Notification {
                            jsonrpc,
                            method,
                            params,
                        }),
                    });
                }

                let id = id.ok_or_else(|| de::Error::custom("response envelope missing id"))?;
                let (result, error) = resolve_response_fields(has_result, result_val, error_val)?;
                Ok(Message::Response(Response {
                    jsonrpc,
                    id,
                    result,
                    error,
                }))
            }
        }

        deserializer.deserialize_map(MessageVisitor)
    }
}

/// JSON-RPC 2.0 请求信封。
///
/// 使用范围：宿主↔插件双向 RPC 调用；反序列化时强制校验 `jsonrpc == "2.0"`。
#[derive(Debug, Clone, Serialize)]
pub struct Request {
    /// 协议版本号，固定为 `"2.0"`。
    #[serde(rename = "jsonrpc")]
    pub jsonrpc: String,
    /// 请求唯一标识符，支持整数或字符串。
    #[serde(rename = "id")]
    pub id: RequestId,
    /// 目标 RPC 方法名。
    #[serde(rename = "method")]
    pub method: String,
    /// 调用参数原始 JSON 载荷，`None` 序列化为 `null`。
    #[serde(rename = "params", default)]
    pub params: Option<Box<RawValue>>,
}

impl Request {
    /// 构造一条 JSON-RPC 2.0 请求消息（直接持有原始 JSON 参数）。
    ///
    /// 参数：`id` - 请求标识符；`method` - 方法名；`params` - 原始 JSON 参数（`None` 表示 `null`）。
    pub fn new(
        id: impl Into<RequestId>,
        method: impl Into<String>,
        params: Option<Box<RawValue>>,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }

    /// 将强类型参数直接序列化为 `RawValue` 并构造 JSON-RPC 2.0 请求消息。
    ///
    /// 参数：`id` - 请求标识符；`method` - 方法名；`params` - 可序列化参数引用。
    pub fn with_params<P: Serialize + ?Sized>(
        id: impl Into<RequestId>,
        method: impl Into<String>,
        params: &P,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::new(id, method, Some(to_raw(params)?)))
    }
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RequestVisitor;

        impl<'de> Visitor<'de> for RequestVisitor {
            type Value = Request;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC 2.0 request object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Request, A::Error> {
                let mut jsonrpc: Option<String> = None;
                let mut id: Option<RequestId> = None;
                let mut method: Option<String> = None;
                let mut has_params = false;
                let mut params: Option<Box<RawValue>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "jsonrpc" => {
                            if jsonrpc.is_some() {
                                return Err(de::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "method" => {
                            if method.is_some() {
                                return Err(de::Error::duplicate_field("method"));
                            }
                            method = Some(map.next_value()?);
                        }
                        "params" => {
                            if has_params {
                                return Err(de::Error::duplicate_field("params"));
                            }
                            has_params = true;
                            params = map.next_value()?;
                        }
                        "result" | "error" => {
                            return Err(de::Error::custom(
                                "request envelope must not contain result or error",
                            ));
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                let jsonrpc = validate_jsonrpc_version(jsonrpc)?;
                let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                let method = method.ok_or_else(|| de::Error::missing_field("method"))?;

                Ok(Request {
                    jsonrpc,
                    id,
                    method,
                    params,
                })
            }
        }

        deserializer.deserialize_map(RequestVisitor)
    }
}

/// JSON-RPC 2.0 响应信封。
///
/// 使用范围：宿主↔插件双向 RPC 应答；反序列化时强制校验 `jsonrpc == "2.0"` 且至少包含 `result` 或 `error`。
#[derive(Debug, Clone, Serialize)]
pub struct Response {
    /// 协议版本号，固定为 `"2.0"`。
    #[serde(rename = "jsonrpc")]
    pub jsonrpc: String,
    /// 对应请求的标识符。
    #[serde(rename = "id")]
    pub id: RequestId,
    /// 成功返回值原始 JSON（错误响应或空成功响应时为 `None`，序列化为 `null`）。
    #[serde(rename = "result", default)]
    pub result: Option<Box<RawValue>>,
    /// 错误对象（成功响应时为 `None`，序列化为 `null`）。
    #[serde(rename = "error", default)]
    pub error: Option<JsonRpcError>,
}

impl Response {
    /// 构造成功响应（直接持有原始 JSON 结果）。
    ///
    /// 参数：`id` - 对应请求 ID；`result` - 成功结果原始 JSON（`None` 表示 `null`）。
    pub fn ok(id: impl Into<RequestId>, result: Option<Box<RawValue>>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            result,
            error: None,
        }
    }

    /// 将强类型返回值直接序列化为 `RawValue` 并构造成功响应。
    ///
    /// 参数：`id` - 对应请求 ID；`result` - 可序列化返回值引用。
    pub fn with_result<R: Serialize + ?Sized>(
        id: impl Into<RequestId>,
        result: &R,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::ok(id, Some(to_raw(result)?)))
    }

    /// 构造错误响应。
    ///
    /// 参数：`id` - 对应请求 ID；`error` - 结构化 JSON-RPC 错误。
    pub fn err(id: impl Into<RequestId>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            result: None,
            error: Some(error),
        }
    }
}

impl<'de> Deserialize<'de> for Response {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ResponseVisitor;

        impl<'de> Visitor<'de> for ResponseVisitor {
            type Value = Response;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC 2.0 response object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Response, A::Error> {
                let mut jsonrpc: Option<String> = None;
                let mut id: Option<RequestId> = None;
                let mut has_result = false;
                let mut result_val: Option<Box<RawValue>> = None;
                let mut has_error_key = false;
                let mut error_val: Option<JsonRpcError> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "jsonrpc" => {
                            if jsonrpc.is_some() {
                                return Err(de::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "result" => {
                            if has_result {
                                return Err(de::Error::duplicate_field("result"));
                            }
                            has_result = true;
                            result_val = map.next_value()?;
                        }
                        "error" => {
                            if has_error_key {
                                return Err(de::Error::duplicate_field("error"));
                            }
                            has_error_key = true;
                            error_val = map.next_value()?;
                        }
                        "method" => {
                            return Err(de::Error::custom(
                                "response envelope must not contain method",
                            ));
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                let jsonrpc = validate_jsonrpc_version(jsonrpc)?;
                let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                let (result, error) = resolve_response_fields(has_result, result_val, error_val)?;

                Ok(Response {
                    jsonrpc,
                    id,
                    result,
                    error,
                })
            }
        }

        deserializer.deserialize_map(ResponseVisitor)
    }
}

/// JSON-RPC 2.0 单向通知信封（无 `id`，不期待响应）。
///
/// 使用范围：宿主↔插件事件推送及 `$/cancelRequest` 取消通知；反序列化时校验 `jsonrpc == "2.0"` 且不含 `id`。
#[derive(Debug, Clone, Serialize)]
pub struct Notification {
    /// 协议版本号，固定为 `"2.0"`。
    #[serde(rename = "jsonrpc")]
    pub jsonrpc: String,
    /// 通知方法名。
    #[serde(rename = "method")]
    pub method: String,
    /// 通知参数原始 JSON 载荷，`None` 序列化为 `null`。
    #[serde(rename = "params", default)]
    pub params: Option<Box<RawValue>>,
}

impl Notification {
    /// 构造一条 JSON-RPC 2.0 单向通知消息（直接持有原始 JSON 参数）。
    ///
    /// 参数：`method` - 通知方法名；`params` - 原始 JSON 参数（`None` 表示 `null`）。
    pub fn new(method: impl Into<String>, params: Option<Box<RawValue>>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            method: method.into(),
            params,
        }
    }

    /// 将强类型参数直接序列化为 `RawValue` 并构造 JSON-RPC 2.0 通知消息。
    ///
    /// 参数：`method` - 通知方法名；`params` - 可序列化参数引用。
    pub fn with_params<P: Serialize + ?Sized>(
        method: impl Into<String>,
        params: &P,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::new(method, Some(to_raw(params)?)))
    }
}

impl<'de> Deserialize<'de> for Notification {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NotificationVisitor;

        impl<'de> Visitor<'de> for NotificationVisitor {
            type Value = Notification;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC 2.0 notification object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Notification, A::Error> {
                let mut jsonrpc: Option<String> = None;
                let mut method: Option<String> = None;
                let mut has_params = false;
                let mut params: Option<Box<RawValue>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "jsonrpc" => {
                            if jsonrpc.is_some() {
                                return Err(de::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value()?);
                        }
                        "method" => {
                            if method.is_some() {
                                return Err(de::Error::duplicate_field("method"));
                            }
                            method = Some(map.next_value()?);
                        }
                        "params" => {
                            if has_params {
                                return Err(de::Error::duplicate_field("params"));
                            }
                            has_params = true;
                            params = map.next_value()?;
                        }
                        "id" | "result" | "error" => {
                            return Err(de::Error::custom(
                                "notification envelope must not contain id, result, or error",
                            ));
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                let jsonrpc = validate_jsonrpc_version(jsonrpc)?;
                let method = method.ok_or_else(|| de::Error::missing_field("method"))?;

                Ok(Notification {
                    jsonrpc,
                    method,
                    params,
                })
            }
        }

        deserializer.deserialize_map(NotificationVisitor)
    }
}

/// Returns true if a message is a JSON-RPC request (not a notification — has an id).
pub fn is_request(msg: &Message) -> bool {
    matches!(msg, Message::Request(_))
}

/// Returns true if a message is a JSON-RPC notification (no id).
pub fn is_notification(msg: &Message) -> bool {
    matches!(msg, Message::Notification(_))
}

/// Returns true if a message is a JSON-RPC response.
pub fn is_response(msg: &Message) -> bool {
    matches!(msg, Message::Response(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验 JSON-RPC 2.0 信封版本、响应字段完整性与字符串 RequestId 支持。
    #[test]
    fn jsonrpc_envelope_validates_version_and_response_fields() {
        assert!(
            serde_json::from_str::<Message>(
                r#"{"jsonrpc":"1.0","id":1,"method":"x","params":null}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<Message>(r#"{"jsonrpc":"2.0","id":1}"#).is_err());
        assert!(
            serde_json::from_str::<Message>(
                r#"{"jsonrpc":"2.0","id":"req-1","method":"x","params":null}"#
            )
            .is_ok()
        );
        // 含 null result 与 null error 的成功响应（Response::ok(id, None) 序列化形态）必须可往返
        let ok_null = serde_json::to_string(&Response::ok(7u64, None)).unwrap();
        assert!(matches!(
            serde_json::from_str::<Message>(&ok_null),
            Ok(Message::Response(r)) if r.result.is_none() && r.error.is_none()
        ));
        // 含 result=null 与 error={...} 的错误响应（Response::err 序列化形态）必须可往返
        let err_resp = serde_json::to_string(&Response::err(
            7u64,
            JsonRpcError::new(crate::codes::METHOD_NOT_FOUND, "missing"),
        ))
        .unwrap();
        assert!(matches!(
            serde_json::from_str::<Message>(&err_resp),
            Ok(Message::Response(r)) if r.result.is_none() && r.error.is_some()
        ));
        // 仅有 error:null 而无 result 必须失败
        assert!(
            serde_json::from_str::<Message>(r#"{"jsonrpc":"2.0","id":1,"error":null}"#).is_err()
        );
        // 同时含非空 result 与 error 必须失败
        assert!(
            serde_json::from_str::<Message>(
                r#"{"jsonrpc":"2.0","id":1,"result":1,"error":{"code":-32600,"message":"bad"}}"#
            )
            .is_err()
        );
        // id 为 null 的非法请求不得被误降级为 Notification
        assert!(
            serde_json::from_str::<Message>(r#"{"jsonrpc":"2.0","id":null,"method":"x"}"#).is_err()
        );
    }

    /// 校验单遍 RawValue 编解码在任意字段顺序下的 Request/Response/Notification 往返，以及重复 null 字段拒收。
    #[test]
    fn raw_value_single_pass_roundtrip_and_field_order() {
        #[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
        struct SamplePayload {
            query: String,
            count: u32,
        }

        let payload = SamplePayload {
            query: "hello world".into(),
            count: 3,
        };

        // Request 往返
        let req = Request::with_params(9u64, "plugin/query", &payload).unwrap();
        let req_wire = serde_json::to_string(&Message::Request(req)).unwrap();
        let decoded_req = match serde_json::from_str::<Message>(&req_wire).unwrap() {
            Message::Request(r) => r,
            other => panic!("expected Request, got {other:?}"),
        };
        let parsed_req: SamplePayload = parse_raw(decoded_req.params.as_deref()).unwrap();
        assert_eq!(parsed_req, payload);

        // Response 往返
        let resp = Response::with_result(9u64, &payload).unwrap();
        let resp_wire = serde_json::to_string(&Message::Response(resp)).unwrap();
        let decoded_resp = match serde_json::from_str::<Message>(&resp_wire).unwrap() {
            Message::Response(r) => r,
            other => panic!("expected Response, got {other:?}"),
        };
        let parsed_resp: SamplePayload = parse_raw(decoded_resp.result.as_deref()).unwrap();
        assert_eq!(parsed_resp, payload);

        // Notification 往返与缺省 params 解析为 Null
        let notif = Notification::with_params("host/log", &payload).unwrap();
        let notif_wire = serde_json::to_string(&Message::Notification(notif)).unwrap();
        let decoded_notif = match serde_json::from_str::<Message>(&notif_wire).unwrap() {
            Message::Notification(n) => n,
            other => panic!("expected Notification, got {other:?}"),
        };
        assert_eq!(
            parse_raw::<SamplePayload>(decoded_notif.params.as_deref()).unwrap(),
            payload
        );

        let reordered =
            r#"{"params":{"query":"reordered","count":7},"id":5,"method":"x","jsonrpc":"2.0"}"#;
        match serde_json::from_str::<Message>(reordered).unwrap() {
            Message::Request(r) => {
                assert_eq!(r.id, RequestId::Number(5));
                let parsed: SamplePayload = parse_raw(r.params.as_deref()).unwrap();
                assert_eq!(parsed.query, "reordered");
                assert_eq!(parsed.count, 7);
            }
            other => panic!("expected Request, got {other:?}"),
        }

        // 无 params 的通知可解析为 Value::Null
        let no_params = r#"{"jsonrpc":"2.0","method":"notify/ping"}"#;
        match serde_json::from_str::<Message>(no_params).unwrap() {
            Message::Notification(n) => {
                assert!(n.params.is_none());
                assert_eq!(
                    parse_raw::<serde_json::Value>(n.params.as_deref()).unwrap(),
                    serde_json::Value::Null
                );
            }
            other => panic!("expected Notification, got {other:?}"),
        }

        // 重复的 params: null 必须被拒绝
        assert!(
            serde_json::from_str::<Message>(
                r#"{"jsonrpc":"2.0","id":1,"method":"x","params":null,"params":null}"#
            )
            .is_err()
        );
    }
}
