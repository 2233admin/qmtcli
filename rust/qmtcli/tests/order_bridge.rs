use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Bridge {
    listener: TcpListener,
    config: PathBuf,
}

impl Bridge {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let config = std::env::temp_dir().join(format!(
            "qmtcli-order-test-{}-{}.json",
            std::process::id(),
            addr.port()
        ));
        fs::write(
            &config,
            json!({"protocol":1,"endpoint":format!("http://{addr}"),"secret":"fixture-secret","account":"fixture-account"}).to_string(),
        )
        .unwrap();
        Self { listener, config }
    }

    fn rpc(&self, command: &str, dry_run: Option<bool>) -> (bool, Value) {
        let mut request = json!({"command":command,"stock":"000001.SZ","volume":100,"price":12.5,"user_order_id":"order-9"});
        if let Some(dry_run) = dry_run {
            request["dry_run"] = json!(dry_run);
        }
        self.call(request)
    }

    fn call(&self, mut request: Value) -> (bool, Value) {
        request["id"] = json!(9);
        request["backend"] = json!("daqmt");
        request["config"] = json!(self.config);
        let result = Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
            .args(["rpc", &request.to_string()])
            .output()
            .unwrap();
        let response = serde_json::from_slice(&result.stdout).unwrap();
        (result.status.success(), response)
    }

    fn receive(&self, request_line: &str) -> (TcpStream, Vec<u8>) {
        self.receive_within(request_line, Duration::from_secs(3))
    }

    fn receive_within(&self, request_line: &str, wait: Duration) -> (TcpStream, Vec<u8>) {
        let deadline = Instant::now() + wait;
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("expected bridge request: {error}"),
            }
        };
        let (stream, line, bytes) = Self::read_request(stream);
        assert_eq!(line, request_line);
        (stream, bytes)
    }

    fn read_request(mut stream: TcpStream) -> (TcpStream, String, Vec<u8>) {
        // Accepted sockets can inherit the listener's nonblocking mode on Windows.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let request_line = line.trim_end().to_owned();
        let mut length = 0;
        let mut authenticated = (false, false);
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.trim_end().split_once(':').unwrap();
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().unwrap(),
                "x-bridge-secret" => authenticated.0 = value == "fixture-secret",
                "x-bridge-account" => authenticated.1 = value == "fixture-account",
                _ => (),
            }
        }
        assert_eq!(authenticated, (true, true));
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        (stream, request_line, bytes)
    }

    fn empty_book(&self, datatype: &str) {
        let (stream, body) = self.receive_within("POST /api/call HTTP/1.1", Duration::from_secs(8));
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["api"], "global.get_trade_detail_data");
        assert_eq!(request["params"]["strDatatype"], datatype);
        respond(stream, "200 OK", json!({"ok":true,"data":[]}));
    }

    fn preview_account(&self, cash: u64, equity: u64, holdings: Value) {
        self.empty_book("ORDER");
        let (asset, _) = self.receive("GET /api/account/asset HTTP/1.1");
        respond(
            asset,
            "200 OK",
            json!({"account_id":"fixture-account","cash":cash,"total_asset":equity}),
        );
        let (positions, _) = self.receive("GET /api/holding HTTP/1.1");
        respond(positions, "200 OK", holdings);
        self.empty_book("DEAL");
        self.empty_book("ORDER");
    }

    fn health(&self, body: Value) {
        let (stream, _) = self.receive("GET /api/health HTTP/1.1");
        respond(stream, "200 OK", body);
    }

    fn assert_no_request(&self) {
        match self.listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            _ => panic!("unexpected bridge request"),
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.config);
    }
}

fn respond(mut stream: TcpStream, status: &str, body: Value) {
    let body = body.to_string();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn compatible_bridge() -> Value {
    json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,"limit_order_contract":"v1"})
}

#[test]
fn daqmt_asset_and_positions_do_not_ignore_a_requested_account_override() {
    let bridge = Bridge::new();
    for command in ["asset", "positions"] {
        let (success, _) = bridge.call(json!({"command":command,"account":"other-account"}));
        assert!(!success);
        bridge.assert_no_request();
    }
}

#[test]
fn buy_and_sell_preview_never_use_the_live_method() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        for side in ["buy", "sell"] {
            let runtime = threads.spawn(|| bridge.rpc(side, Some(true)));
            bridge.health(compatible_bridge());
            let (order, bytes) = bridge.receive(&format!("PUT /api/order/{side} HTTP/1.1"));
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body,
                json!({"stock":"000001.SZ","volume":100,"price":12.5,"prType":11,"user_order_id":"order-9","dry_run":true})
            );
            respond(
                order,
                "200 OK",
                json!({"status":"dry_run","user_order_id":"order-9","broker_accepted":null}),
            );
            let (success, result) = runtime.join().unwrap();
            assert!(success, "{result}");
            assert_eq!(result["id"], 9);
            assert_eq!(result["data"]["status"], "dry_run");
            bridge.assert_no_request();
        }
    });
}

#[test]
fn account_preview_shortcuts_never_use_live_methods() {
    let bridge = Bridge::new();
    let account = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
            .arg("account")
            .args(args)
            .arg("--config")
            .arg(&bridge.config)
            .output()
            .unwrap()
    };
    thread::scope(|threads| {
        for (verb, side) in [("buy-preview", "buy"), ("sell-preview", "sell")] {
            let job = threads.spawn(move || account(&[verb, "000001.SZ", "100", "12.5", "ref-71"]));
            bridge.health(compatible_bridge());
            let (order, bytes) = bridge.receive(&format!("PUT /api/order/{side} HTTP/1.1"));
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body,
                json!({"stock":"000001.SZ","volume":100,"price":12.5,"prType":11,"user_order_id":"ref-71","dry_run":true})
            );
            respond(
                order,
                "200 OK",
                json!({"status":"dry_run","user_order_id":"ref-71","broker_accepted":null}),
            );
            let output = job.join().unwrap();
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(output.status.success(), "{response}");
            assert_eq!(response["data"]["status"], "dry_run");
            bridge.assert_no_request();
        }
        let job = threads.spawn(|| account(&["cancel-preview", "00073"]));
        let (order, _) = bridge.receive("GET /api/order/status?cancelable_only=true HTTP/1.1");
        respond(order, "200 OK", json!({"orders":[{"order_id":"00073"}]}));
        let output = job.join().unwrap();
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{response}");
        assert_eq!(
            response["data"],
            json!({"status":"dry_run","order_sys_id":"00073","cancelable":true})
        );
        bridge.assert_no_request();
    });
    for args in [
        &[
            "buy-preview",
            "000001.SZ",
            "100",
            "12.5",
            "ref-71",
            "--live",
        ][..],
        &[
            "sell-preview",
            "000001.SZ",
            "100",
            "12.5",
            "ref-71",
            "--dry-run=false",
        ][..],
        &["cancel-preview", "00073", "--dry-run", "false"][..],
        &["cancel", "00073"][..],
    ] {
        assert!(!account(args).status.success(), "{args:?}");
    }
    bridge.assert_no_request();
}

#[test]
fn missing_mode_never_contacts_bridge() {
    let bridge = Bridge::new();
    let (success, result) = bridge.rpc("buy", None);
    assert!(
        !success && result["error"].as_str().unwrap().contains("dry_run"),
        "{result}"
    );
    bridge.assert_no_request();
}

#[test]
fn older_bridge_gets_no_order_request() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let runtime = threads.spawn(|| bridge.rpc("buy", Some(true)));
        bridge.health(json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true}));
        let (success, result) = runtime.join().unwrap();
        assert!(
            !success && result["error"].as_str().unwrap().contains("order contract"),
            "{result}"
        );
        bridge.assert_no_request();
    });
}

#[test]
fn confirmed_fixture_order_returns_the_bridge_order_id() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let runtime = threads.spawn(|| bridge.rpc("buy", Some(false)));
        bridge.health(compatible_bridge());
        let (order, _) = bridge.receive("POST /api/order/buy HTTP/1.1");
        respond(
            order,
            "202 Accepted",
            json!({"status":"submitted","user_order_id":"order-9","broker_accepted":true,"order_id":"fixture-id"}),
        );
        let (success, result) = runtime.join().unwrap();
        assert!(success, "{result}");
        assert_eq!(result["data"]["order_id"], "fixture-id");
        bridge.assert_no_request();
    });
}

#[test]
fn lost_live_receipt_is_unknown_and_never_replayed_to_fixture() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let runtime = threads.spawn(|| bridge.rpc("sell", Some(false)));
        bridge.health(compatible_bridge());
        let (order, bytes) = bridge.receive("POST /api/order/sell HTTP/1.1");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["dry_run"],
            false
        );
        drop(order);
        let (success, result) = runtime.join().unwrap();
        assert!(!success, "{result}");
        assert_eq!(
            result["data"],
            json!({"status":"unknown","user_order_id":"order-9","retry_safe":false})
        );
        bridge.assert_no_request();
    });
}

#[test]
fn daqmt_order_and_fill_queries_preserve_rows() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        for (command, path, record) in [
            (
                "orders",
                "/api/order/status",
                json!({"order_id":"00073","status":50}),
            ),
            (
                "trades",
                "/api/trade/status",
                json!({"order_id":"00073","volume":100}),
            ),
        ] {
            let target = &bridge;
            let job = threads.spawn(move || target.call(json!({"command":command})));
            let (stream, body) = bridge.receive(&format!("GET {path} HTTP/1.1"));
            assert!(body.is_empty());
            respond(stream, "200 OK", json!({(command):[record.clone()]}));
            let (success, response) = job.join().unwrap();
            assert!(success, "{response}");
            assert_eq!(response["data"], json!([record]));
            bridge.assert_no_request();
        }
    });
}

#[test]
fn account_orders_and_trades_read_the_requested_rows_without_writes() {
    let bridge = Bridge::new();
    let account = |command, flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
            .args(["account", command, "--config"])
            .arg(&bridge.config)
            .args(flags)
            .output()
            .unwrap()
    };
    thread::scope(|threads| {
        for (command, path, flags, record) in [
            (
                "orders",
                "/api/order/status",
                &[][..],
                json!({"order_id":"00073","status":50}),
            ),
            (
                "orders",
                "/api/order/status?cancelable_only=true",
                &["--cancelable-only"][..],
                json!({"order_id":"00084","status":50}),
            ),
            (
                "trades",
                "/api/trade/status",
                &[][..],
                json!({"order_id":"00073","volume":100}),
            ),
        ] {
            let job = threads.spawn(move || account(command, flags));
            let (stream, body) = bridge.receive(&format!("GET {path} HTTP/1.1"));
            assert!(body.is_empty());
            respond(stream, "200 OK", json!({(command):[record.clone()]}));
            let output = job.join().unwrap();
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(output.status.success(), "{response}");
            assert_eq!(response["data"], json!({(command): [record]}));
        }
    });
    for (command, flags) in [("trades", &["--cancelable-only"][..]), ("cancel", &[][..])] {
        assert!(!account(command, flags).status.success());
    }
    bridge.assert_no_request();
}

#[test]
fn daqmt_query_error_is_not_an_empty_list() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let job = threads.spawn(|| bridge.call(json!({"command":"orders"})));
        let (stream, _) = bridge.receive("GET /api/order/status HTTP/1.1");
        respond(stream, "503 Service Unavailable", json!({"status":"error"}));
        let (success, response) = job.join().unwrap();
        assert!(
            !success && response["ok"] == false && response.get("data").is_none(),
            "{response}"
        );
        bridge.assert_no_request();
    });
}

#[test]
fn cancel_preview_uses_only_eligibility_query_and_exact_system_id() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        for (rows, eligible) in [
            (json!([{"order_id":"00073"}]), true),
            (json!([{"order_id":"73","user_order_id":"00073"}]), false),
            (json!([{"order_id":"00073"},{"order_id":"00073"}]), false),
        ] {
            let job = threads.spawn(|| {
                bridge.call(json!({"command":"cancel","order_id":"00073","dry_run":true}))
            });
            let (stream, body) =
                bridge.receive("GET /api/order/status?cancelable_only=true HTTP/1.1");
            assert!(body.is_empty());
            respond(stream, "200 OK", json!({"orders":rows}));
            let (success, response) = job.join().unwrap();
            assert_eq!(success, eligible, "{response}");
            if eligible {
                assert_eq!(
                    response["data"],
                    json!({"status":"dry_run","order_sys_id":"00073","cancelable":true})
                );
            }
            bridge.assert_no_request();
        }
    });
}

#[test]
fn cancel_refuses_missing_mode_and_disabled_bridge() {
    let bridge = Bridge::new();
    let (success, response) = bridge.call(json!({"command":"cancel","order_id":"00073"}));
    assert!(
        !success && response["error"].as_str().unwrap().contains("dry_run"),
        "{response}"
    );
    bridge.assert_no_request();
    thread::scope(|threads| {
        let job = threads
            .spawn(|| bridge.call(json!({"command":"cancel","order_id":"00073","dry_run":false})));
        let mut health = compatible_bridge();
        health["trading_enabled"] = json!(false);
        bridge.health(health);
        let (success, response) = job.join().unwrap();
        assert!(
            !success && response["error"].as_str().unwrap().contains("disabled"),
            "{response}"
        );
        bridge.assert_no_request();
    });
}

#[test]
fn cancel_receipt_and_lost_receipt_on_isolated_bridge() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        for response_id in [Some("00073"), Some("73"), None] {
            let job = threads.spawn(|| {
                bridge.call(json!({"command":"cancel","order_id":"00073","dry_run":false}))
            });
            bridge.health(compatible_bridge());
            let (stream, body) = bridge.receive("POST /api/order/cancel_by_id HTTP/1.1");
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"order_sys_id":"00073","account":"stock"})
            );
            if let Some(response_id) = response_id {
                respond(
                    stream,
                    "200 OK",
                    json!({"status":"cancel_requested","order_sys_id":response_id}),
                );
            } else {
                drop(stream);
            }
            let (success, response) = job.join().unwrap();
            let acknowledge = response_id == Some("00073");
            assert_eq!(success, acknowledge, "{response}");
            let expected = if acknowledge {
                json!({"status":"cancel_requested","order_sys_id":"00073"})
            } else {
                json!({"status":"unknown","order_sys_id":"00073","retry_safe":false})
            };
            assert_eq!(response["data"], expected);
            bridge.assert_no_request();
        }
    });
}

fn smart_draft() -> Value {
    json!({"command":"smart-order-preview","side":"buy","algorithm":"VWAP",
        "stock":"000001.SZ","volume":100,"price":12.5,"user_order_id":"algo-preview",
        "start_time":"10:00:00","end_time":"10:30:00","participation_pct":20,
        "min_order_amount":0})
}

#[test]
fn smart_order_only_reads_parameters_and_previews_limit_terms() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let job = threads.spawn(|| bridge.call(smart_draft()));
        bridge.health(compatible_bridge());
        let (api, bytes) = bridge.receive("POST /api/call HTTP/1.1");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({
                "api":"global.get_smart_algo_param","params":{"algoList":["VWAP"]}
            })
        );
        respond(
            api,
            "200 OK",
            json!({"ok":true,"data":{"VWAP":[
                {"key":"m_dLimitOverRate","valueRange":"0.00-100.00","unit":"%"},
                {"key":"m_dMinAmountPerOrder","valueRange":"0-100000","unit":""}
            ]}}),
        );
        let (order, bytes) = bridge.receive("PUT /api/order/buy HTTP/1.1");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({
                "stock":"000001.SZ","volume":100,"price":12.5,"prType":11,
                "user_order_id":"algo-preview","dry_run":true
            })
        );
        respond(
            order,
            "200 OK",
            json!({"status":"dry_run","user_order_id":"algo-preview",
            "broker_accepted":null,"prType":11,"stock":"000001.SZ","volume":100,"price":12.5}),
        );
        let (success, reply) = job.join().unwrap();
        assert!(success, "{reply}");
        assert_eq!(reply["data"]["algorithm"], "VWAP");
        assert_eq!(reply["data"]["status"], "dry_run");
        assert_eq!(reply["data"]["submitted"], false);
        assert_eq!(reply["data"]["algo_params"]["m_dLimitOverRate"], 0.2);
        bridge.assert_no_request();
    });
}

#[test]
fn smart_preview_refuses_live_switch_or_invalid_times_without_connecting() {
    let bridge = Bridge::new();
    for (field, value, reason) in [
        ("dry_run", json!(false), "unsupported daqmt argument"),
        ("start_time", json!("10:30:01"), "end_time"),
        ("start_time", json!("10:60:00"), "start_time"),
    ] {
        let mut request = smart_draft();
        request[field] = value;
        let (success, reply) = bridge.call(request);
        assert!(
            !success && reply["error"].as_str().unwrap().contains(reason),
            "{reply}"
        );
        bridge.assert_no_request();
    }
}

#[test]
fn smart_submit_cannot_cross_an_old_or_disabled_bridge() {
    let bridge = Bridge::new();
    for health in [
        compatible_bridge(),
        json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,
               "smart_order_contract":"v1","smart_order_enabled":true}),
        json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,
               "smart_order_contract":"v2","smart_order_enabled":false}),
    ] {
        thread::scope(|threads| {
            let job = threads.spawn(|| {
                let mut request = smart_draft();
                request["command"] = json!("smart-order");
                request["dry_run"] = json!(false);
                bridge.call(request)
            });
            bridge.health(health);
            let (success, reply) = job.join().unwrap();
            assert!(!success, "{reply}");
            bridge.assert_no_request();
        });
    }
}

#[test]
fn smart_submit_only_returns_observation_for_a_verified_receipt_and_never_replays() {
    let bridge = Bridge::new();
    for receipt in [
        Some(
            json!({"status":"task_observed","task_id":"12","task_status_code":9,
                    "user_order_id":"algo-preview","broker_accepted":null,"retry_safe":false}),
        ),
        Some(
            json!({"status":"task_observed","task_id":"12","task_status_code":3,
                    "user_order_id":"other","broker_accepted":null,"retry_safe":false}),
        ),
        None,
    ] {
        thread::scope(|threads| {
            let job = threads.spawn(|| {
                let mut request = smart_draft();
                request["command"] = json!("smart-order");
                request["dry_run"] = json!(false);
                bridge.call(request)
            });
            bridge.health(
                json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,
                "smart_order_contract":"v2","smart_order_enabled":true}),
            );
            let (stream, bytes) = bridge.receive("POST /api/order/smart HTTP/1.1");
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({
                    "stock":"000001.SZ","volume":100,"price":12.5,"prType":11,"side":"buy",
                    "algorithm":"VWAP","participation_pct":20.0,"min_order_amount":0,
                    "start_time":"10:00:00","end_time":"10:30:00","user_order_id":"algo-preview",
                    "dry_run":false
                })
            );
            let observed = receipt
                .as_ref()
                .is_some_and(|r| r["user_order_id"] == "algo-preview");
            match receipt {
                Some(reply) => respond(stream, "202 Accepted", reply),
                None => drop(stream),
            }
            let (success, reply) = job.join().unwrap();
            assert_eq!(success, observed, "{reply}");
            assert_eq!(reply["data"]["retry_safe"], false);
            if observed {
                assert_eq!(reply["data"]["task_status_code"], 9);
                assert!(reply["data"]["broker_accepted"].is_null());
            } else {
                assert_eq!(reply["data"]["status"], "unknown");
            }
            bridge.assert_no_request();
        });
    }
}

fn split_draft() -> Value {
    json!({"command":"algo-order-preview","side":"buy","stock":"000001.SZ",
        "volume":100,"reference_price":12.34,"user_order_id":"split-preview",
        "premium_pct":0,"base_volume_pct":10,"interval_seconds":60,"price_band_pct":5})
}

#[test]
fn rule_preview_maps_the_algorithm_panel_and_never_uses_trade_methods() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let job = threads.spawn(|| bridge.call(split_draft()));
        bridge.health(compatible_bridge());
        let (stream, bytes) = bridge.receive("PUT /api/order/buy HTTP/1.1");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({
                "stock":"000001.SZ","volume":100,"price":12.34,"prType":11,
                "user_order_id":"split-preview","dry_run":true
            })
        );
        respond(
            stream,
            "200 OK",
            json!({"status":"dry_run","user_order_id":"split-preview",
            "broker_accepted":null,"prType":11,"stock":"000001.SZ","volume":100,"price":12.34}),
        );
        let (success, reply) = job.join().unwrap();
        assert!(success, "{reply}");
        let data = &reply["data"];
        assert_eq!(data["sdk"], "algo_passorder");
        assert_eq!(data["status"], "dry_run");
        assert_eq!(data["submitted"], false);
        assert_eq!(
            data["user_order_param"],
            json!({"OrderType":1,"PriceType":14,
            "SuperPriceType":0,"SuperPriceRate":0.0,"VolumeType":10,"VolumeRate":0.1,
            "PlaceOrderInterval":60,"SinglePriceRange":0,"PriceRangeType":0,
            "PriceRangeRate":0.05,"UseTrigger":0})
        );
        assert_eq!(data["reference_limit_check"]["price"], 12.34);
        bridge.assert_no_request();
    });
}

#[test]
fn rule_preview_rejects_live_switch_and_invalid_rules_before_network_io() {
    let bridge = Bridge::new();
    for (field, value, error) in [
        ("dry_run", json!(false), "unsupported daqmt argument"),
        ("interval_seconds", json!(0), "interval_seconds"),
        ("price_band_pct", json!(101), "price_band_pct"),
        ("base_volume_pct", json!(0), "base_volume_pct"),
    ] {
        let mut request = split_draft();
        request[field] = value;
        let (success, reply) = bridge.call(request);
        assert!(
            !success && reply["error"].as_str().unwrap().contains(error),
            "{reply}"
        );
        bridge.assert_no_request();
    }
}

fn random_draft() -> Value {
    json!({"command":"random-order-preview","side":"sell","stock":"000001.SZ",
        "volume":1000,"price":12.34,"user_order_id":"random-preview",
        "min_child_shares":100,"max_child_shares":300,"interval_seconds":60,
        "max_orders":10,"duration_seconds":1800,"price_band_pct":5})
}

#[test]
fn random_volume_preview_maps_caps_without_sending_an_algorithm_task() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let job = threads.spawn(|| bridge.call(random_draft()));
        bridge.health(compatible_bridge());
        let (stream, bytes) = bridge.receive("PUT /api/order/sell HTTP/1.1");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"stock":"000001.SZ","volume":1000,"price":12.34,"prType":11,
                "user_order_id":"random-preview","dry_run":true})
        );
        respond(
            stream,
            "200 OK",
            json!({"status":"dry_run","broker_accepted":null,
            "user_order_id":"random-preview","stock":"000001.SZ","volume":1000,"price":12.34,"prType":11}),
        );
        let (ok, reply) = job.join().unwrap();
        assert!(ok, "{reply}");
        assert_eq!(reply["data"]["submitted"], false);
        assert_eq!(
            reply["data"]["user_order_param"],
            json!({
                "OrderType":2,"PriceType":11,"SingleNumMin":100,"SingleNumMax":300,
                "SuperPriceType":0,"SuperPriceRate":0.0,
                "PlaceOrderInterval":60,"MaxOrderCount":10,"ValidTimeType":0,"ValidTimeElapse":1800,
                "SinglePriceRange":0,"PriceRangeType":0,"PriceRangeRate":0.05,"UseTrigger":0
            })
        );
        bridge.assert_no_request();
    });
}

#[test]
fn random_volume_preview_refuses_live_flag_or_invalid_bounds_before_network_io() {
    let bridge = Bridge::new();
    for (field, value, reason) in [
        ("dry_run", json!(false), "unsupported daqmt argument"),
        ("min_child_shares", json!(301), "min_child_shares"),
        ("volume", json!(50), "min_child_shares"),
        ("max_child_shares", json!(1000001), "max_child_shares"),
        ("interval_seconds", json!(9), "interval_seconds"),
        ("max_orders", json!(10000), "max_orders"),
        ("duration_seconds", json!(0), "duration_seconds"),
        ("price_band_pct", json!(101), "price_band_pct"),
    ] {
        let mut request = random_draft();
        request[field] = value;
        let (ok, reply) = bridge.call(request);
        assert!(
            !ok && reply["error"].as_str().unwrap().contains(reason),
            "{reply}"
        );
        bridge.assert_no_request();
    }
}

#[test]
fn algo_tasks_preserves_decimal_ids_and_keeps_foreign_rows_out() {
    let bridge = Bridge::new();
    for (account, success) in [("fixture-account", true), ("other-account", false)] {
        thread::scope(|threads| {
            let job = threads.spawn(|| bridge.call(json!({"command":"algo-tasks"})));
            let (stream, bytes) = bridge.receive("POST /api/call HTTP/1.1");
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"api":"global.get_trade_detail_data","params":{
                    "accountID":"fixture-account","strAccountType":"STOCK","strDatatype":"TASK"
                }})
            );
            respond(
                stream,
                "200 OK",
                json!({"ok":true,"data":[
                    {"$type":"sdk-object","class":"CTaskDetail","fields":{
                        "m_nTaskId":"9007199254740993","m_strAccountID":account,"m_strRemark":"",
                        "m_stockCode":"000001.SZ","m_nNum":100,"m_nBusinessNum":0,
                        "m_eStatus":1,"m_eOrderType":13,"m_eOperationType":19
                    }}
                ]}),
            );
            let (exited_ok, reply) = job.join().unwrap();
            assert_eq!(exited_ok, success, "{reply}");
            if success {
                assert_eq!(
                    reply["data"],
                    json!([{
                        "task_id":"9007199254740993","remark":"","stock":"000001.SZ",
                        "volume":100,"filled_volume":0,"status_code":1,"order_type_code":13,
                        "operation_type_code":19
                    }])
                );
            } else {
                assert!(reply.get("data").is_none(), "{reply}");
            }
            bridge.assert_no_request();
        });
    }
}

#[test]
fn algo_tasks_distinguishes_no_tasks_from_a_failed_read() {
    let bridge = Bridge::new();
    for (payload, success) in [
        (json!({"ok":true,"data":[]}), true),
        (
            json!({"ok":false,"error":{"code":"native_call_failed"}}),
            false,
        ),
        (json!({"ok":true,"data":null}), false),
    ] {
        thread::scope(|threads| {
            let job = threads.spawn(|| bridge.call(json!({"command":"algo-tasks"})));
            let (stream, _) = bridge.receive("POST /api/call HTTP/1.1");
            respond(stream, "200 OK", payload);
            let (exited_ok, reply) = job.join().unwrap();
            assert_eq!(exited_ok, success, "{reply}");
            if success {
                assert_eq!(reply["data"], json!([]));
            }
            bridge.assert_no_request();
        });
    }
}

#[test]
fn split_submission_requires_explicit_mode_and_the_split_bridge_gate() {
    let bridge = Bridge::new();
    let mut request = split_draft();
    request["command"] = json!("algo-order");
    request["duration_seconds"] = json!(600);
    request["max_orders"] = json!(10);
    let (ok, reply) = bridge.call(request.clone());
    assert!(
        !ok && reply["error"].as_str().unwrap().contains("dry_run"),
        "{reply}"
    );
    bridge.assert_no_request();
    request["dry_run"] = json!(false);
    for health in [
        json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,
               "smart_order_contract":"v2","smart_order_enabled":true}),
        json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,
               "split_order_contract":"v1","split_order_enabled":true}),
    ] {
        thread::scope(|threads| {
            let job = threads.spawn(|| bridge.call(request.clone()));
            bridge.health(health);
            let (ok, reply) = job.join().unwrap();
            assert!(!ok, "{reply}");
            bridge.assert_no_request();
        });
    }
}

#[test]
fn split_submission_sends_only_the_chosen_mode_and_reports_unknown_without_retry() {
    let bridge = Bridge::new();
    for random in [false, true] {
        thread::scope(|threads| {
            let job = threads.spawn(|| {
                let mut request = if random {
                    random_draft()
                } else {
                    split_draft()
                };
                request["command"] = json!(if random { "random-order" } else { "algo-order" });
                request["dry_run"] = json!(false);
                request["duration_seconds"] = json!(600);
                request["max_orders"] = json!(10);
                bridge.call(request)
            });
            bridge.health(
                json!({"backend":"daqmt","bridge_running":true,"trading_enabled":true,
                "split_order_contract":"v2","split_order_enabled":true}),
            );
            let (stream, bytes) = bridge.receive("POST /api/order/split HTTP/1.1");
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(payload["mode"], if random { "random" } else { "rule" });
            assert_eq!(payload["price"], 12.34);
            assert_eq!(payload["duration_seconds"], 600);
            assert_eq!(payload["max_orders"], 10);
            assert_eq!(payload["dry_run"], false);
            assert_eq!(payload.get("prType"), None);
            assert_eq!(payload.get("base_volume_pct").is_some(), !random);
            assert_eq!(payload.get("min_child_shares").is_some(), random);
            if random {
                respond(
                    stream,
                    "202 Accepted",
                    json!({
                        "status":"task_observed","task_id":"9007199254740993","task_status_code":1,
                        "user_order_id":"random-preview","broker_accepted":null,"retry_safe":false
                    }),
                );
            } else {
                drop(stream);
            }
            let (ok, reply) = job.join().unwrap();
            assert_eq!(ok, random, "{reply}");
            assert_eq!(
                reply["data"]["status"],
                if random { "task_observed" } else { "unknown" }
            );
            assert_eq!(reply["data"]["retry_safe"], false);
            bridge.assert_no_request();
        });
    }
}

fn sdk_request(bridge: &Bridge, api: &str, params: Value, data: Value) {
    let (stream, bytes) = bridge.receive("POST /api/call HTTP/1.1");
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"api":api,"params":params})
    );
    respond(stream, "200 OK", json!({"ok":true,"data":data}));
}

#[test]
fn watchlist_add_verifies_membership_and_never_writes_outside_personal_groups() {
    let bridge = Bridge::new();
    let request = json!({"command":"watchlist-add","name":"研究","stock":"600000.SH","apply":true});
    for known in [false, true] {
        thread::scope(|threads| {
            let job = threads.spawn(|| bridge.call(request.clone()));
            let groups = if known {
                json!([["研究"], []])
            } else {
                json!([[], []])
            };
            sdk_request(
                &bridge,
                "global.get_sector_list",
                json!({"node":"我的"}),
                groups,
            );
            if known {
                let params = json!({"sectorname":"研究"});
                sdk_request(
                    &bridge,
                    "context.get_stock_list_in_sector",
                    params.clone(),
                    json!([]),
                );
                sdk_request(
                    &bridge,
                    "global.add_stock_to_sector",
                    json!({"sector":"研究","stock_code":"600000.SH"}),
                    json!(null),
                );
                sdk_request(
                    &bridge,
                    "context.get_stock_list_in_sector",
                    params,
                    json!(["600000.SH"]),
                );
            }
            let (ok, reply) = job.join().unwrap();
            assert_eq!(ok, known, "{reply}");
            if known {
                assert_eq!(reply["data"]["stocks"], json!(["600000.SH"]));
            }
            bridge.assert_no_request();
        });
    }
}

#[test]
fn basket_save_requires_apply_and_unconfirmed_write_is_not_success() {
    let bridge = Bridge::new();
    let mut request = json!({"command":"basket-save","name":"计划","legs":[
        {"stock":"600000.SH","side":"buy","volume":100,"weight":0.0},
        {"stock":"000001.SZ","side":"sell","volume":200,"weight":0.25}
    ]});
    let (ok, reply) = bridge.call(request.clone());
    assert!(
        !ok && reply["error"].as_str().unwrap().contains("apply"),
        "{reply}"
    );
    bridge.assert_no_request();
    request["apply"] = json!(true);
    let native = json!({"name":"计划","stocks":[
        {"stock":"600000.SH","optType":23,"quantity":100,"weight":0.0},
        {"stock":"000001.SZ","optType":24,"quantity":200,"weight":0.25}
    ]});
    for confirmed in [true, false] {
        thread::scope(|threads| {
            let job = threads.spawn(|| bridge.call(request.clone()));
            sdk_request(
                &bridge,
                "global.get_basket",
                json!({"basketName":"计划"}),
                json!({}),
            );
            sdk_request(
                &bridge,
                "global.set_basket",
                json!({"basketDict":native}),
                json!(null),
            );
            let mut readback = native.clone();
            if !confirmed {
                readback["stocks"][1]["quantity"] = json!(100);
            }
            sdk_request(
                &bridge,
                "global.get_basket",
                json!({"basketName":"计划"}),
                readback,
            );
            let (ok, reply) = job.join().unwrap();
            assert_eq!(ok, confirmed, "{reply}");
            if !confirmed {
                assert!(reply["error"].as_str().unwrap().contains("not confirmed"));
            }
            bridge.assert_no_request();
        });
    }
}

#[test]
fn basket_preview_reports_each_leg_without_saving_or_submitting() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let job = threads.spawn(|| {
            bridge.call(json!({"command":"basket-preview","legs":[
                {"stock":"600000.SH","side":"buy","volume":100,"price":12.5},
                {"stock":"000001.SZ","side":"sell","volume":200,"price":10.0}
            ]}))
        });
        bridge.health(compatible_bridge());
        let (buy, bytes) = bridge.receive("PUT /api/order/buy HTTP/1.1");
        let body = serde_json::from_slice::<Value>(&bytes).unwrap();
        assert_eq!(body["dry_run"], true);
        respond(
            buy,
            "200 OK",
            json!({"status":"dry_run","broker_accepted":null,"user_order_id":body["user_order_id"]}),
        );
        let (sell, _) = bridge.receive("PUT /api/order/sell HTTP/1.1");
        respond(
            sell,
            "400 Bad Request",
            json!({"status":"rejected","message":"sample limit check failed"}),
        );
        let (ok, reply) = job.join().unwrap();
        assert!(ok, "{reply}");
        assert_eq!(reply["data"]["submitted"], false);
        assert_eq!(reply["data"]["all_legs_passed"], false);
        assert_eq!(reply["data"]["legs"][0]["notional"], 1250.0);
        assert_eq!(reply["data"]["legs"][0]["ok"], true);
        assert_eq!(reply["data"]["legs"][1]["ok"], false);
        bridge.assert_no_request();
    });
}

fn native_row(class: &str, fields: Value) -> Value {
    let mut fields = fields;
    fields["m_strAccountID"] = json!("fixture-account");
    json!({"$type":"sdk-object","class":class,"fields":fields})
}

fn order_row(
    exchange: &str,
    instrument: &str,
    id: &str,
    direction: i64,
    volumes: [u64; 3],
    status: i64,
) -> Value {
    let [volume, filled, remaining] = volumes;
    native_row(
        "COrderDetail",
        json!({
            "m_strExchangeID":exchange, "m_strInstrumentID":instrument, "m_strOrderSysID":id,
            "m_nDirection":direction, "m_nOrderStatus":status, "m_nVolumeTotalOriginal":volume,
            "m_nVolumeTraded":filled, "m_nVolumeTotal":remaining
        }),
    )
}

fn reconcile_preview(first: Value, last: Value, deals: Value) -> (bool, Value) {
    let bridge = Bridge::new();
    let job = bridge.config.with_extension("job.json");
    let state = bridge.config.with_extension("state");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day: u64 = bson::DateTime::from_millis(now + 8 * 3_600_000)
        .try_to_rfc3339_string()
        .unwrap()[..10]
        .replace('-', "")
        .parse()
        .unwrap();
    fs::write(
        &job,
        json!({
            "portfolio":"reconcile-fixture", "as_of":day, "bridge_config":bridge.config,
            "targets":[{"symbol":"000001.SZ","weight_bps":5000,"mark_fen":1000},
                       {"symbol":"600000.SH","weight_bps":0,"mark_fen":1000}]
        })
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
        .arg("rebalance")
        .arg(&job)
        .arg(&state)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(6);
    let mut seen_orders = 0;
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "preview did not finish");
        match bridge.listener.accept() {
            Ok((socket, _)) => {
                // Parse the accepted request through the same helper as the other fixtures.
                let (socket, line, bytes) = Bridge::read_request(socket);
                let body = match line.as_str() {
                    "GET /api/account/asset HTTP/1.1" => {
                        json!({"account_id":"fixture-account","total_asset":10000,"cash":3000})
                    }
                    "GET /api/holding HTTP/1.1" => json!({
                        "000001.SZ":{"volume":100,"can_use_volume":0,"yesterday_volume":0},
                        "600000.SH":{"volume":600,"can_use_volume":200,"yesterday_volume":600}
                    }),
                    "POST /api/call HTTP/1.1" => {
                        let read: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(read["api"], "global.get_trade_detail_data");
                        match read["params"]["strDatatype"].as_str().unwrap() {
                            "ORDER" => {
                                seen_orders += 1;
                                json!({"ok":true,"data":if seen_orders == 1 { &first } else { &last }})
                            }
                            "DEAL" => json!({"ok":true,"data":deals}),
                            _ => panic!("unexpected SDK datatype"),
                        }
                    }
                    _ => panic!("unexpected preview request: {line}"),
                };
                respond(socket, "200 OK", body);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(err) => panic!("{err}"),
        }
    }
    let output = child.wait_with_output().unwrap();
    let saved = state.join(format!("{day}.json")).is_file();
    fs::remove_file(job).unwrap();
    if state.is_dir() {
        fs::remove_dir_all(state).unwrap();
    }
    assert_eq!(saved, output.status.success());
    (
        output.status.success(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

#[test]
fn pending_orders_only_leave_the_uncovered_target_gap() {
    let book = json!([
        order_row("SZ", "000001", "partial", 48, [500, 100, 400], 55),
        order_row("SH", "600000", "resting", 49, [400, 0, 400], 50)
    ]);
    let deals = json!([native_row(
        "CDealDetail",
        json!({
            "m_strExchangeID":"SZ","m_strInstrumentID":"000001", "m_strOrderSysID":"partial",
            "m_strTradeID":"fill-a", "m_nVolume":100, "m_nDirection":48, "m_nOffsetFlag":49
        })
    )]);
    let (ok, reply) = reconcile_preview(book.clone(), book, deals);
    assert!(ok, "{reply}");
    let data = &reply["data"];
    assert_eq!(data["submitted"], false);
    let buy = &data["positions"][0];
    assert_eq!(buy["observed_shares"], 100);
    assert_eq!(buy["planned_delta_shares"], 0);
    assert_eq!(buy["pending_buy_shares"], 400);
    let sell = &data["positions"][1];
    assert_eq!(sell["pending_sell_shares"], 400);
    assert_eq!(sell["planned_delta_shares"], -200);
}

#[test]
fn pending_buy_uses_brokers_cash_once_and_never_proposes_an_opposing_sell() {
    for (quantity, expected_delta, constraint) in [
        (200, 200, Value::Null),
        (600, 0, json!("opposing_pending_orders")),
    ] {
        let book = json!([order_row(
            "SZ",
            "000001",
            "open",
            48,
            [quantity, 0, quantity],
            50
        )]);
        let (ok, reply) = reconcile_preview(book.clone(), book, json!([]));
        assert!(ok, "{reply}");
        let buy = &reply["data"]["positions"][0];
        assert_eq!(buy["planned_delta_shares"], expected_delta);
        assert_eq!(buy["constraint"], constraint);
    }
}

#[test]
fn a_fill_not_yet_visible_in_holdings_suppresses_only_that_leg() {
    let book = json!([order_row("SZ", "000001", "done", 48, [200, 200, 0], 56)]);
    let deals = json!([native_row(
        "CDealDetail",
        json!({
            "m_strExchangeID":"SZ","m_strInstrumentID":"000001", "m_strOrderSysID":"done",
            "m_strTradeID":"fill-a", "m_nVolume":200, "m_nDirection":48
        })
    )]);
    let (ok, reply) = reconcile_preview(book.clone(), book, deals);
    assert!(ok, "{reply}");
    let buy = &reply["data"]["positions"][0];
    assert_eq!(buy["observed_shares"], 100);
    assert_eq!(buy["projected_shares"], Value::Null);
    assert_eq!(buy["desired_delta_shares"], Value::Null);
    assert_eq!(buy["planned_delta_shares"], 0);
    assert_eq!(buy["constraint"], "holding_fills_or_freeze_unconfirmed");
    assert_eq!(reply["data"]["positions"][1]["planned_delta_shares"], -200);
}

#[test]
fn ambiguous_order_and_fill_reads_never_publish_a_preview() {
    let order = order_row("SZ", "000001", "resting", 48, [200, 0, 200], 50);
    let filled = order_row("SZ", "000001", "resting", 48, [200, 200, 0], 56);
    let unknown = order_row("SZ", "000001", "resting", 48, [200, 0, 200], 99);
    for (first, last, deals) in [
        (json!(null), json!([]), json!([])),
        (json!([&order]), json!([&filled]), json!([])),
        (json!([&filled]), json!([&filled]), json!([])),
        (json!([&unknown]), json!([&unknown]), json!([])),
        (json!([&order]), json!([&order]), json!(null)),
    ] {
        let (ok, reply) = reconcile_preview(first, last, deals);
        assert!(!ok, "{reply}");
    }
}

#[test]
fn rebalance_rejects_mismatched_asset_before_reading_positions() {
    let bridge = Bridge::new();
    thread::scope(|threads| {
        let job = threads
            .spawn(|| qmtcli_rs::read_rebalance_account(bridge.config.to_str().unwrap(), &[]));
        bridge.empty_book("ORDER");
        let (asset, _) = bridge.receive("GET /api/account/asset HTTP/1.1");
        respond(asset, "200 OK", json!({"account_id":"different-account"}));
        assert!(job.join().unwrap().is_err());
        bridge.assert_no_request();
    });
}

#[test]
fn rebalance_uses_fresh_qmt_ticks_and_refuses_unusable_ones() {
    for (offset_ms, trade_price, valid) in [
        (0, 12.5, true),
        (-120_000, 12.5, false),
        (120_000, 12.5, false),
        (0, 0.0, false),
    ] {
        let bridge = Bridge::new();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let day: u64 = bson::DateTime::from_millis(now + 8 * 3_600_000)
            .try_to_rfc3339_string()
            .unwrap()[..10]
            .replace('-', "")
            .parse()
            .unwrap();
        let tick_ms = now + offset_ms;
        let job_path = bridge.config.with_extension("job.json");
        let state = bridge.config.with_extension("state");
        let report = state.join(format!("{day}.json"));
        fs::write(
            &job_path,
            json!({
                "portfolio":"live-preview", "as_of":day, "bridge_config":bridge.config,
                "mark_source":"qmt-tick", "targets":[{"symbol":"000001.SZ","weight_bps":5000}]
            })
            .to_string(),
        )
        .unwrap();
        let (ok, reply) = thread::scope(|threads| {
            let job = threads.spawn(|| {
                let output = Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
                    .arg("rebalance")
                    .arg(&job_path)
                    .arg(&state)
                    .output()
                    .unwrap();
                let response: Value = serde_json::from_slice(&output.stdout).unwrap();
                (output.status.success(), response)
            });
            bridge.preview_account(10000, 10000, json!({}));
            let (tick, _) = bridge.receive("GET /api/market/tick?symbols=000001.SZ HTTP/1.1");
            respond(
                tick,
                "200 OK",
                json!({"ticks":{"000001.SZ":{"lastPrice":trade_price,"time":tick_ms}}}),
            );
            let result = job.join().unwrap();
            bridge.assert_no_request();
            result
        });
        let saved = report.is_file();
        fs::remove_file(job_path).unwrap();
        if state.is_dir() {
            fs::remove_dir_all(state).unwrap();
        }
        if !valid {
            assert!(!ok && !saved, "{reply}");
        } else {
            assert!(ok && saved, "{reply}");
            let data = &reply["data"];
            assert_eq!(data["submitted"], false);
            assert_eq!(data["positions"][0]["quote_time_unix_ms"], tick_ms);
            assert_eq!(data["positions"][0]["mark_fen"], 1250);
            assert_eq!(data["positions"][0]["planned_delta_shares"], 400);
        }
    }
}

const WATCH_REQUEST: &str = "GET /api/market/whole-stream?codes=000001.SZ,600000.SH HTTP/1.1";

struct FixtureWatch {
    child: Child,
    job: PathBuf,
    rows: mpsc::Receiver<Value>,
}

impl FixtureWatch {
    fn start(bridge: &Bridge, second_weight: u64) -> (Self, i64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let day: u64 = bson::DateTime::from_millis(now + 8 * 3_600_000)
            .try_to_rfc3339_string()
            .unwrap()[..10]
            .replace('-', "")
            .parse()
            .unwrap();
        let job = bridge.config.with_extension("watch.json");
        fs::write(&job, json!({
            "portfolio":"watch-fixture", "as_of":day, "bridge_config":bridge.config,
            "mark_source":"qmt-tick",
            "targets":[{"symbol":"000001.SZ","weight_bps":5000},{"symbol":"600000.SH","weight_bps":second_weight}]
        }).to_string()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
            .arg("rebalance-watch")
            .arg(&job)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, rows) = mpsc::channel();
        thread::spawn(move || read_preview_lines(stdout, send));
        (Self { child, job, rows }, now)
    }

    fn next(&self) -> Value {
        self.rows.recv_timeout(Duration::from_secs(3)).unwrap()
    }
}

impl Drop for FixtureWatch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.job);
    }
}

fn subscribed_stream(bridge: &Bridge) -> TcpStream {
    let (mut stream, _) = bridge.receive(WATCH_REQUEST);
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: subscribed\r\ndata: {{\"kind\":\"whole\",\"codes\":[\"000001.SZ\",\"600000.SH\"],\"subscription_id\":1}}\r\n\r\n").unwrap();
    stream
}

#[test]
fn watch_merges_partial_ticks_and_refreshes_before_a_protocol_error() {
    let bridge = Bridge::new();
    let (mut watch, now) = FixtureWatch::start(&bridge, 5000);
    bridge.preview_account(10000, 10000, json!({}));
    let mut stream = subscribed_stream(&bridge);
    let frame = |sym: &str, price: u64, time: i64| {
        format!(
            "event: quote\r\ndata: {}\r\n\r\n",
            json!({sym:{"lastPrice":price,"time":time}})
        )
    };
    write!(stream, "{}", frame("000001.SZ", 10, now - 2000)).unwrap();
    write!(stream, "{}", frame("600000.SH", 5, now - 120_000)).unwrap();
    write!(stream, "event: quo").unwrap();
    let second = frame("600000.SH", 20, now - 2000);
    write!(stream, "{}", &second["event: quo".len()..]).unwrap();
    let first = watch.next();
    assert_eq!(first["data"]["submitted"], false);
    assert_eq!(first["data"]["positions"][0]["planned_delta_shares"], 500);
    assert_eq!(first["data"]["positions"][1]["planned_delta_shares"], 200);
    assert_eq!(first["data"]["quote_valid_until_unix_ms"], now + 28_000);
    write!(
        stream,
        "{}{}",
        frame("000001.SZ", 25, now - 1000),
        frame("000001.SZ", 5, now - 3000)
    )
    .unwrap();
    let next = watch.next();
    assert_eq!(next["data"]["positions"][0]["planned_delta_shares"], 200);
    assert_eq!(next["data"]["positions"][1], first["data"]["positions"][1]);
    assert_eq!(
        next["data"]["account_observed_at_unix_ms"],
        first["data"]["account_observed_at_unix_ms"]
    );
    write!(stream, "event: unexpected\r\n\r\n").unwrap();
    let closed = watch.next();
    assert_eq!(closed["ok"], false);
    assert_eq!(closed.get("retrying"), None);
    assert!(!watch.child.wait().unwrap().success());
    bridge.assert_no_request();
}

fn read_preview_lines(stdout: std::process::ChildStdout, send: mpsc::Sender<Value>) {
    for line in BufReader::new(stdout).lines() {
        if send
            .send(serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .is_err()
        {
            break;
        }
    }
}

#[test]
fn watch_refreshes_account_without_quotes_and_recovers_a_partial_refresh() {
    let bridge = Bridge::new();
    let (mut watch, now) = FixtureWatch::start(&bridge, 0);
    let send_account = |cash, equity, shares, sellable| {
        bridge.preview_account(
            cash,
            equity,
            json!({"600000.SH":{"volume":shares,"can_use_volume":sellable}}),
        );
    };
    send_account(4000, 10000, 300, 100);
    let mut stream = subscribed_stream(&bridge);
    write!(
        stream,
        "event: quote\r\ndata: {}\r\n\r\n",
        json!({
            "000001.SZ":{"lastPrice":10,"time":now},
            "600000.SH":{"lastPrice":20,"time":now}
        })
    )
    .unwrap();
    let first = watch.next();
    assert_eq!(first["data"]["positions"][0]["planned_delta_shares"], 400);
    assert_eq!(first["data"]["positions"][1]["planned_delta_shares"], -100);

    // The quote stream intentionally sends nothing during the next two refreshes.
    send_account(1000, 8000, 200, 200);
    let second = watch.next();
    let data = &second["data"];
    assert_eq!(data["submitted"], false);
    assert_eq!(data["available_cash_fen"], 100_000);
    assert_eq!(data["equity_fen"], 800_000);
    assert_eq!(data["positions"][0]["planned_delta_shares"], 100);
    assert_eq!(data["positions"][1]["planned_delta_shares"], -200);
    assert_eq!(data["positions"][1]["observed_shares"], 200);
    assert_eq!(data["positions"][1]["sellable_shares"], 200);
    assert_eq!(data["positions"][1]["quote_time_unix_ms"], now);
    assert!(
        data["account_observed_at_unix_ms"].as_u64().unwrap()
            > first["data"]["account_observed_at_unix_ms"]
                .as_u64()
                .unwrap()
    );
    assert_eq!(
        data["valid_until_unix_ms"],
        data["account_valid_until_unix_ms"]
    );
    assert_eq!(data["quote_valid_until_unix_ms"], now + 30_000);

    bridge.empty_book("ORDER");

    let (asset, _) =
        bridge.receive_within("GET /api/account/asset HTTP/1.1", Duration::from_secs(8));
    respond(
        asset,
        "200 OK",
        json!({"account_id":"fixture-account","cash":6000,"total_asset":9000}),
    );
    let (holdings, _) = bridge.receive("GET /api/holding HTTP/1.1");
    respond(
        holdings,
        "503 Service Unavailable",
        json!({"error":"fixture holdings unavailable"}),
    );
    let failed = watch.next();
    assert_eq!(failed["ok"], false, "{failed}");
    assert!(failed["error"].as_str().unwrap().contains("/api/holding"));
    assert_eq!(failed["retrying"], true);
    assert_eq!(failed["scope"], "account");
    send_account(2000, 9000, 200, 100);
    let recovered = watch.next();
    assert_eq!(recovered["data"]["submitted"], false);
    assert_eq!(
        recovered["data"]["positions"][0]["planned_delta_shares"],
        200
    );
    assert_eq!(
        recovered["data"]["positions"][1]["planned_delta_shares"],
        -100
    );
    assert_eq!(recovered["data"]["positions"][1]["quote_time_unix_ms"], now);
    write!(stream, "event: unexpected\r\n\r\n").unwrap();
    assert_eq!(watch.next().get("retrying"), None);
    assert!(!watch.child.wait().unwrap().success());
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    match stream.read(&mut [0]) {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        result => {
            panic!("quote socket did not close after account refresh failure: {result:?}")
        }
    }
    bridge.assert_no_request();
}

#[test]
fn watch_reconnects_with_new_account_and_quotes_but_does_not_retry_auth_failure() {
    let bridge = Bridge::new();
    let (mut watch, now) = FixtureWatch::start(&bridge, 5000);
    let account = |cash| bridge.preview_account(cash, 10000, json!({}));
    account(10000);
    let mut stream = subscribed_stream(&bridge);
    write!(
        stream,
        "event: quote\r\ndata: {}\r\n\r\n",
        json!({
            "000001.SZ":{"lastPrice":10,"time":now}, "600000.SH":{"lastPrice":20,"time":now}
        })
    )
    .unwrap();
    let first = watch.next();
    assert_eq!(first["data"]["positions"][1]["mark_fen"], 2000);
    drop(stream);
    let lost = watch.next();
    assert_eq!(lost["ok"], false);
    assert_eq!(lost["retrying"], true, "{lost}");
    assert_eq!(lost["retry_in_ms"], 1000);

    account(2000);
    let (unavailable, _) = bridge.receive(WATCH_REQUEST);
    respond(unavailable, "503 Service Unavailable", json!({}));
    let unavailable = watch.next();
    assert_eq!(unavailable["retrying"], true, "{unavailable}");
    assert_eq!(unavailable["retry_in_ms"], 2000);

    account(1000);
    let mut stream = subscribed_stream(&bridge);
    write!(
        stream,
        "event: quote\r\ndata: {}\r\n\r\n",
        json!({
            "000001.SZ":{"lastPrice":12,"time":now+500}
        })
    )
    .unwrap();
    write!(
        stream,
        "event: quote\r\ndata: {}\r\n\r\n",
        json!({
            "600000.SH":{"lastPrice":25,"time":now+500}
        })
    )
    .unwrap();
    let resumed = watch.next();
    assert_eq!(resumed["data"]["available_cash_fen"], 100_000);
    assert_eq!(resumed["data"]["positions"][1]["mark_fen"], 2500);
    assert_eq!(resumed["data"]["submitted"], false);

    drop(stream);
    let lost_again = watch.next();
    assert_eq!(lost_again["retrying"], true);
    assert_eq!(lost_again["retry_in_ms"], 1000);
    bridge.empty_book("ORDER");
    let (asset, _) = bridge.receive("GET /api/account/asset HTTP/1.1");
    respond(asset, "401 Unauthorized", json!({}));
    let terminal = watch.next();
    assert_eq!(terminal["ok"], false);
    assert_eq!(terminal.get("retrying"), None);
    assert!(terminal["error"].as_str().unwrap().contains("401"));
    assert!(!watch.child.wait().unwrap().success());
    bridge.assert_no_request();
}

#[test]
fn watch_does_not_retry_ambiguous_subscription_ownership() {
    let bridge = Bridge::new();
    let (mut watch, _) = FixtureWatch::start(&bridge, 5000);
    bridge.preview_account(10000, 10000, json!({}));
    let (stream, _) = bridge.receive(WATCH_REQUEST);
    respond(
        stream,
        "502 Bad Gateway",
        json!({"message":"ambiguous native subscription ID; cleanup uncertain"}),
    );
    let stopped = watch.next();
    assert_eq!(stopped["ok"], false);
    assert_eq!(stopped.get("retrying"), None);
    assert!(!watch.child.wait().unwrap().success());
    bridge.assert_no_request();
}
