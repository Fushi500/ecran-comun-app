//! The page's `backend.call(name, args)` as the control endpoint's JSON (the desktop app's
//! `ec-app/src/control.rs` does the same over the station's socket): the name becomes the
//! request's `cmd`, the args its other fields, and the endpoint's own parser checks it.

use ec_client::control_api::{self, Request, Response};
use serde_json::{Map, Value, json};

/// One call from the page: `{"name": "...", "args": {...} | null}`.
pub fn request_of(call: &str) -> Result<Request, String> {
    let call: Value = serde_json::from_str(call).map_err(|e| format!("bad call: {e}"))?;
    let Value::Object(mut call) = call else { return Err("bad call: expected an object".into()) };
    let Some(Value::String(name)) = call.remove("name") else { return Err("bad call: no name".into()) };
    request_from(&name, call.remove("args").unwrap_or(Value::Null))
}

/// Builds the control request for `name` with `args` (an object, or null for none).
pub fn request_from(name: &str, args: Value) -> Result<Request, String> {
    let mut fields = match args {
        Value::Null => Map::new(),
        Value::Object(fields) => fields,
        _ => return Err("the arguments must be an object".into()),
    };
    if fields.contains_key("cmd") {
        return Err("the arguments cannot name the command".into());
    }
    fields.insert("cmd".into(), Value::String(name.to_owned()));
    control_api::parse_request(&Value::Object(fields).to_string())
}

/// What `backend._resolve` gets: `{"value": state or null}`, or `{"error": message}`.
pub fn reply(result: Result<Response, String>) -> String {
    let value = match result {
        Ok(Response::Ok) => json!({ "value": null }),
        Ok(Response::Error { message }) | Err(message) => json!({ "error": message }),
        Ok(Response::State(state)) => match serde_json::to_value(state) {
            Ok(state) => json!({ "value": state }),
            Err(e) => json!({ "error": e.to_string() }),
        },
    };
    value.to_string()
}

/// The `state` event: `{"ok": true, "state": ...}` or `{"ok": false, "error": ...}`.
pub fn state_event(result: Result<Response, String>) -> String {
    let value = match result {
        Ok(Response::State(state)) => json!({ "ok": true, "state": state }),
        Ok(Response::Error { message }) | Err(message) => json!({ "ok": false, "error": message }),
        Ok(Response::Ok) => json!({ "ok": false, "error": "the app answered without its state" }),
    };
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_client::control_api::PrimaryTarget;

    #[test]
    fn calls_become_checked_requests() {
        assert_eq!(request_of(r#"{"name":"state","args":null}"#).unwrap(), Request::State);
        assert_eq!(request_of(r#"{"name":"stop"}"#).unwrap(), Request::Stop);
        assert_eq!(
            request_of(r#"{"name":"primary","args":{"host":"this"}}"#).unwrap(),
            Request::Primary { host: PrimaryTarget::This }
        );
        assert_eq!(
            request_of(r#"{"name":"rename","args":{"name":"tab"}}"#).unwrap(),
            Request::Rename { name: "tab".into() }
        );
        for bad in [
            "",
            "[]",
            r#"{"args":{}}"#,
            r#"{"name":"nope"}"#,
            r#"{"name":"state","args":{"extra":1}}"#,
            r#"{"name":"state","args":[1]}"#,
            r#"{"name":"state","args":{"cmd":"stop"}}"#,
        ] {
            assert!(request_of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn replies_resolve_or_reject() {
        let parsed = |text: String| serde_json::from_str::<Value>(&text).unwrap();
        assert_eq!(parsed(reply(Ok(Response::Ok))), json!({ "value": null }));
        assert_eq!(parsed(reply(Ok(Response::error("no")))), json!({ "error": "no" }));
        assert_eq!(parsed(reply(Err("bad call".into()))), json!({ "error": "bad call" }));
        assert_eq!(parsed(state_event(Err("down".into()))), json!({ "ok": false, "error": "down" }));
        assert_eq!(parsed(state_event(Ok(Response::Ok)))["ok"], json!(false));
    }
}
