//! Forwards the page's `backend.call(name, args)` to the running station's control endpoint
//! (`ec_client::control_api`): the name becomes the request's `cmd`, the args its other
//! fields. Every request is checked by the endpoint's own parser before it is sent, so the
//! page can only send what the endpoint accepts. Nothing here speaks the network protocol.

use ec_client::control_api::{self, Request, Response};
use serde_json::{Map, Value, json};

/// Startup shortcuts are hints. Only the running station can open a host,
/// using the fingerprint from its current configuration, never a saved slot number.
pub fn saved_computers() -> Result<Value, String> {
    let path = ec_client::config::default_dir()?.join("station.json");
    match std::fs::read_to_string(path) {
        Ok(source) => saved_view(&source),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(format!("Couldn’t read saved computers ({e})")),
    }
}

fn saved_view(source: &str) -> Result<Value, String> {
    let config = ec_client::config::Config::parse(source)?;
    let hosts: Vec<Value> = config
        .hosts
        .values()
        .map(|host| {
            json!({
                "name":host.name, "slot":host.slot, "address":host.address,
                "fingerprint": control_api::PrimaryTarget::Host(host.fingerprint)
            })
        })
        .collect();
    let keys: Map<String, Value> = config
        .switch_bindings()
        .into_iter()
        .map(|(slot, key)| (slot.to_string(), Value::String(key.label())))
        .collect();
    Ok(json!({
        "hosts": hosts,
        "keys": keys,
        "local_slot": config.local_slot,
        "max_hosts": ec_client::config::MAX_HOSTS
    }))
}

#[test]
fn launcher_exposes_only_configured_destinations_and_shortcuts() {
    let fp = "af".repeat(32);
    let source = json!({"hosts":[{"slot":2, "name":"desk", "address":"127.0.0.1:47900",
        "fingerprint":fp}], "hotkeys":{"2":"Ctrl+Shift+m"}, "clipboard":false});
    let view = saved_view(&source.to_string()).unwrap();
    assert_eq!(view["hosts"], source["hosts"]);
    assert_eq!(view["max_hosts"], 8);
    assert_eq!(view["keys"]["2"], "Ctrl+Shift+M");
    assert_eq!(view["keys"]["1"], "Ctrl+Alt+1");
    assert_eq!(view["keys"].as_object().unwrap().len(), 2);
    assert_eq!(saved_view("{}").unwrap()["keys"], json!({}));
    let ninth = json!({"hosts":[{"slot":9,"name":"ninth","address":"127.0.0.1:47900","fingerprint":fp}]});
    assert_eq!(saved_view(&ninth.to_string()).unwrap()["keys"]["9"], "Ctrl+Alt+9");
    assert!(view.get("clipboard").is_none());
    assert!(saved_view("invalid").is_err());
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

/// What the page gets back: the state for `state`, null for done; an error message rejects.
pub fn reply_value(response: Response) -> Result<Value, String> {
    match response {
        Response::Ok => Ok(Value::Null),
        Response::Error { message } => Err(message),
        Response::State(state) => serde_json::to_value(state).map_err(|e| e.to_string()),
    }
}

/// Forwards one call through `send` (the endpoint, or a stand-in in tests).
pub fn forward_with(
    name: &str,
    args: Value,
    send: impl FnOnce(&Request) -> Result<Response, String>,
) -> Result<Value, String> {
    let request = request_from(name, args)?;
    reply_value(send(&request)?)
}

/// Forwards one call to the running station.
pub fn forward(name: &str, args: Value) -> Result<Value, String> {
    forward_with(name, args, control_api::send)
}

/// The payload of the `state` event: `{ok: true, state}` or `{ok: false, error}`.
pub fn state_event_with(send: impl FnOnce(&Request) -> Result<Response, String>) -> Value {
    match send(&Request::State) {
        Ok(Response::State(state)) => json!({ "ok": true, "state": state }),
        Ok(Response::Error { message }) => json!({ "ok": false, "error": message }),
        Ok(Response::Ok) => json!({ "ok": false, "error": "the station answered without its state" }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

/// The `state` event payload from the running station.
pub fn state_event() -> Value {
    state_event_with(control_api::send)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_client::setups::{ScreenMode, Side, Target};

    #[test]
    fn calls_become_checked_requests() {
        assert_eq!(request_from("state", Value::Null).unwrap(), Request::State);
        assert_eq!(request_from("start", json!({})).unwrap(), Request::Start);
        assert_eq!(
            request_from(
                "screen",
                json!({"name": "box-a", "mode": "extend", "place": 3, "target": "follow"})
            )
            .unwrap(),
            Request::Screen {
                name: "box-a".into(),
                mode: ScreenMode::Extend,
                place: 3,
                target: Target::Follow,
                side: Side::Right,
            }
        );
        assert!(matches!(
            request_from("screen", json!({"name": "box-a", "mode": "extend", "side": "left"})).unwrap(),
            Request::Screen { side: Side::Left, .. }
        ));
        let fp = "ab".repeat(32);
        assert_eq!(
            request_from("show", json!({"name": "box-a", "host": fp})).unwrap(),
            Request::Show { name: "box-a".into(), host: [0xab; 32] }
        );
        // Unknown commands and fields, wrong shapes, and a smuggled cmd are refused.
        assert!(request_from("format_disk", Value::Null).is_err());
        assert!(request_from("state", json!({"extra": 1})).is_err());
        assert!(request_from("state", json!([1])).is_err());
        assert!(request_from("state", json!("x")).is_err());
        assert!(request_from("state", json!({"cmd": "stop"})).is_err());
        assert!(request_from("screen", json!({"name": "box-a", "mode": "sideways"})).is_err());
    }

    #[test]
    fn replies_map_to_values_and_errors() {
        let sent = std::cell::Cell::new(false);
        let ok = forward_with("stop", Value::Null, |req| {
            assert_eq!(req, &Request::Stop);
            sent.set(true);
            Ok(Response::Ok)
        });
        assert_eq!(ok, Ok(Value::Null));
        assert!(sent.get());
        let refused = forward_with("start", Value::Null, |_| Ok(Response::error("no hosts")));
        assert_eq!(refused, Err("no hosts".into()));
        let down = forward_with("start", Value::Null, |_| Err("no station is running".into()));
        assert_eq!(down, Err("no station is running".into()));
        // A bad call never reaches the endpoint.
        let never = forward_with("start", json!({"x": 1}), |_| panic!("sent a bad request"));
        assert!(never.is_err());
    }

    #[test]
    fn the_state_event_says_whether_the_station_answered() {
        let down = state_event_with(|_| Err("no station is running".into()));
        assert_eq!(down, json!({"ok": false, "error": "no station is running"}));
        let odd = state_event_with(|_| Ok(Response::Ok));
        assert_eq!(odd["ok"], json!(false));
    }

    /// The whole path over a real control socket served by the station's own listener.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn forwards_over_the_station_socket() {
        use ec_client::setups::{Arrangement, Roster};
        use ec_client::station_control::{ControlRequest, listen_json_at, send_json_at};
        use ec_core::proto::msg::{DeviceInfo, device_caps, os_code, product_code};
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ecran-comun").join("control.sock");
        let (tx, rx) = mpsc::channel();
        listen_json_at(&sock, tx, std::sync::Arc::new(|| {})).unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (request, reply) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let response = match request {
                    ControlRequest::Api(Request::State) => Response::State(control_api::StationState {
                        device: DeviceInfo {
                            name: "box-a".into(),
                            os: os_code::LINUX,
                            product: product_code::DESKTOP,
                            caps: device_caps::STATION,
                            sure: true,
                        },
                        roster: Roster::default(),
                        arrangement: Arrangement::new(),
                        primary: control_api::PrimaryTarget::This,
                        running: false,
                        local_slot: 1,
                        hosts: vec![],
                        notice: None,
                    }),
                    ControlRequest::Api(Request::Show { .. }) => {
                        Response::error("that host is not paired here")
                    }
                    other => panic!("unexpected {other:?}"),
                };
                let _ = reply.send(response);
            }
        });
        let send = move |req: &Request| {
            let line = control_api::encode_request(req)?;
            control_api::parse_response(&send_json_at(&sock, &line)?)
        };
        let (state, shown) = tokio::task::spawn_blocking(move || {
            let state = forward_with("state", Value::Null, &send);
            let shown = forward_with("show", json!({"name": "box-b", "host": "cd".repeat(32)}), &send);
            (state, shown)
        })
        .await
        .unwrap();
        let state = state.unwrap();
        assert_eq!(state["device"]["name"], json!("box-a"));
        assert_eq!(state["primary"], json!("this"));
        assert_eq!(shown, Err("that host is not paired here".into()));
        server.join().unwrap();
    }
}
