use crate::{MAX_REQUEST_BYTES, Result};
use serde_json::{Value, json};
use std::{
    fmt,
    fs::File,
    io::{BufRead, BufReader, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

pub(crate) mod lists;
mod reconcile;
pub use reconcile::{RebalanceAccount, RebalanceExposure};

#[derive(Debug)]
pub(crate) enum UnknownOutcome {
    Submit(String),
    TaskSubmit(String),
    Cancel(String),
}

impl UnknownOutcome {
    pub(crate) fn data(&self) -> Value {
        match self {
            Self::Submit(key) | Self::TaskSubmit(key) => {
                json!({"status":"unknown","user_order_id":key,"retry_safe":false})
            }
            Self::Cancel(id) => json!({"status":"unknown","order_sys_id":id,"retry_safe":false}),
        }
    }
}

impl fmt::Display for UnknownOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Submit(_) => "order outcome unknown; reconcile orders and trades before retrying",
            Self::TaskSubmit(_) => {
                "algorithm order outcome unknown; reconcile algo-tasks, orders and trades; do not retry"
            }
            Self::Cancel(_) => "cancel outcome unknown; check the order status before retrying",
        })
    }
}

impl std::error::Error for UnknownOutcome {}

pub(crate) fn submit(side: &str, request: &Value) -> Result<Value> {
    let dry_run = explicit_dry_run(request)?;
    check_arguments(
        request,
        &["stock", "volume", "price", "user_order_id", "dry_run"],
    )?;
    let (key, body) = limit_order_body(request, "price", dry_run)?;
    let bridge = Bridge::from_request(request)?;
    bridge.check_order_contract(!dry_run)?;
    send_limit_order(&bridge, side, key, &body, dry_run)
}

fn stock_symbol(value: &Value) -> Result<&str> {
    value
        .as_str()
        .and_then(|s| s.split_once('.').map(|(code, market)| (s, code, market)))
        .filter(|(_, code, market)| {
            code.len() == 6
                && code.bytes().all(|b| b.is_ascii_digit())
                && matches!(*market, "SH" | "SZ" | "BJ")
        })
        .map(|(stock, _, _)| stock)
        .ok_or_else(|| "stock must be a six-digit .SH, .SZ or .BJ symbol".into())
}

fn limit_price(request: &Value, field: &str) -> Result<f64> {
    request[field]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or_else(|| format!("{field} must be a positive number").into())
}

fn limit_order_body<'a>(
    request: &'a Value,
    price_field: &str,
    dry_run: bool,
) -> Result<(&'a str, Value)> {
    let stock = stock_symbol(&request["stock"])?;
    let volume = request["volume"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or("volume must be a positive integer")?;
    let price = limit_price(request, price_field)?;
    let key = request["user_order_id"]
        .as_str()
        .filter(|s| {
            (1..=32).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .ok_or("user_order_id requires 1-32 ASCII letters, digits, _ or -")?;

    let body = json!({"stock":stock,"volume":volume,"price":price,"prType":11,"user_order_id":key,"dry_run":dry_run});
    Ok((key, body))
}

fn send_limit_order(
    bridge: &Bridge,
    side: &str,
    key: &str,
    body: &Value,
    dry_run: bool,
) -> Result<Value> {
    // An old bridge cannot turn a PUT preview into a POST submission.
    let method = if dry_run { "PUT" } else { "POST" };
    let ambiguous = || -> Box<dyn std::error::Error + Send + Sync> {
        if dry_run {
            "bridge did not confirm the preview".into()
        } else {
            Box::new(UnknownOutcome::Submit(key.into()))
        }
    };
    let (status, reply) = bridge
        .send_json(method, &format!("/api/order/{side}"), body)
        .map_err(|_| ambiguous())?;
    let matches_key = reply["user_order_id"] == key;
    match (status, reply["status"].as_str()) {
        (200, Some("dry_run"))
            if matches_key && reply.get("broker_accepted") == Some(&Value::Null) =>
        {
            if dry_run {
                Ok(reply)
            } else {
                Err("bridge performed a preview; no live order sent".into())
            }
        }
        (202, Some("submitted"))
            if !dry_run
                && matches_key
                && reply["broker_accepted"] == true
                && reply["order_id"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty()) =>
        {
            Ok(reply)
        }
        (200, Some("duplicate")) if !dry_run && matches_key => Ok(reply),
        (400 | 403, Some("error" | "rejected")) | (409, Some("conflict")) => {
            let detail = reply["message"]
                .as_str()
                .filter(|s| s.len() <= 1024)
                .unwrap_or("request refused");
            Err(format!("bridge rejected order (HTTP {status}): {detail}").into())
        }
        _ => Err(ambiguous()),
    }
}

pub(crate) fn smart_order(request: &Value, preview: bool) -> Result<Value> {
    if preview && request.get("dry_run").is_some() {
        return Err("unsupported daqmt argument".into());
    }
    if !preview && request["dry_run"] != false {
        return Err(
            "smart-order requires explicit dry_run=false; use smart-order-preview to preview"
                .into(),
        );
    }
    check_arguments(
        request,
        &[
            "stock",
            "volume",
            "price",
            "user_order_id",
            "side",
            "algorithm",
            "start_time",
            "end_time",
            "participation_pct",
            "min_order_amount",
            "dry_run",
        ],
    )?;
    let side = request["side"]
        .as_str()
        .filter(|side| matches!(*side, "buy" | "sell"))
        .ok_or("side must be buy or sell")?;
    let algorithm = request["algorithm"]
        .as_str()
        .filter(|algorithm| matches!(*algorithm, "VWAP" | "TWAP"))
        .ok_or("smart order supports VWAP and TWAP")?;
    let start = request["start_time"]
        .as_str()
        .filter(|time| valid_clock(time))
        .ok_or("start_time must be an HH:MM:SS local exchange time")?;
    let end = request["end_time"]
        .as_str()
        .filter(|time| valid_clock(time))
        .ok_or("end_time must be an HH:MM:SS local exchange time")?;
    if start >= end {
        return Err("end_time must be later than start_time on the same day".into());
    }
    let participation = request["participation_pct"]
        .as_f64()
        .filter(|value| (0.0..=100.0).contains(value))
        .ok_or("participation_pct must be between 0 and 100")?;
    let minimum = request["min_order_amount"]
        .as_u64()
        .filter(|value| *value <= 100_000)
        .ok_or("min_order_amount must be an integer from 0 to 100000")?;

    let (key, mut body) = limit_order_body(request, "price", preview)?;
    let bridge = Bridge::from_request(request)?;
    if !preview {
        body["side"] = json!(side);
        body["algorithm"] = json!(algorithm);
        body["start_time"] = json!(start);
        body["end_time"] = json!(end);
        body["participation_pct"] = json!(participation);
        body["min_order_amount"] = json!(minimum);
        return send_task_order(&bridge, key, &body, false);
    }
    bridge.check_order_contract(false)?;
    let query = json!({"api":"global.get_smart_algo_param","params":{"algoList":[algorithm]}});
    let (status, mut metadata) = bridge
        .send_json("POST", "/api/call", &query)
        .map_err(|_| "could not read QMT algorithm configuration")?;
    if status != 200 || metadata["ok"] != true {
        return Err("QMT did not return algorithm configuration".into());
    }
    let fields = metadata
        .get_mut("data")
        .and_then(|data| data.get_mut(algorithm))
        .map(Value::take)
        .ok_or("selected algorithm configuration missing")?;
    let parameters = fields.as_array().ok_or("invalid algorithm configuration")?;
    check_algorithm_range(parameters, "m_dLimitOverRate", "%", participation)?;
    check_algorithm_range(parameters, "m_dMinAmountPerOrder", "", minimum as f64)?;
    let order = send_limit_order(&bridge, side, key, &body, true)?;
    Ok(json!({
        "status":"dry_run","submitted":false,"broker_accepted":null,
        "algorithm":algorithm,"side":side,"order":order,
        "start_time":start,"end_time":end,"time_zone":"Asia/Shanghai",
        "participation_pct":participation,
        "algo_params":{"m_dLimitOverRate":participation / 100.0,"m_dMinAmountPerOrder":minimum},
        "qmt_algorithm_fields":fields
    }))
}

fn send_task_order(bridge: &Bridge, key: &str, body: &Value, split: bool) -> Result<Value> {
    let (contract, enabled, path) = if split {
        (
            "split_order_contract",
            "split_order_enabled",
            "/api/order/split",
        )
    } else {
        (
            "smart_order_contract",
            "smart_order_enabled",
            "/api/order/smart",
        )
    };
    let health = bridge
        .get_json("/api/health")
        .map_err(|_| "bridge health check failed; no algorithm order sent")?;
    if health["backend"] != "daqmt"
        || health["bridge_running"] != true
        || health["trading_enabled"] != true
        || health[contract] != "v2"
        || health[enabled] != true
    {
        return Err("bridge algorithm order is unavailable or disabled; no order sent".into());
    }
    let unknown = || UnknownOutcome::TaskSubmit(key.into());
    let (status, reply) = bridge
        .send_json("POST", path, body)
        .map_err(|_| unknown())?;
    match (status, reply["status"].as_str()) {
        (202, Some("task_observed"))
            if reply["user_order_id"] == key
                && reply["retry_safe"] == false
                && reply.get("broker_accepted") == Some(&Value::Null)
                && reply["task_id"].as_str().is_some_and(|id| {
                    id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|n| n > 0)
                })
                && reply["task_status_code"]
                    .as_u64()
                    .is_some_and(|code| code <= 12) =>
        {
            Ok(reply)
        }
        (400 | 403 | 503, Some("rejected")) | (400 | 403, Some("error")) => {
            let detail = reply["message"]
                .as_str()
                .filter(|s| s.len() <= 1024)
                .unwrap_or("request refused");
            Err(format!("bridge rejected algorithm order (HTTP {status}): {detail}").into())
        }
        _ => Err(unknown().into()),
    }
}

pub(crate) fn algo_order(request: &Value, preview: bool) -> Result<Value> {
    split_execution_mode(request, preview)?;
    check_arguments(
        request,
        &[
            "stock",
            "volume",
            "reference_price",
            "user_order_id",
            "side",
            "premium_pct",
            "base_volume_pct",
            "interval_seconds",
            "price_band_pct",
            "max_orders",
            "duration_seconds",
            "dry_run",
        ],
    )?;
    let side = request["side"]
        .as_str()
        .filter(|side| matches!(*side, "buy" | "sell"))
        .ok_or("side must be buy or sell")?;
    let percent = |field: &str, allow_zero: bool| {
        request[field]
            .as_f64()
            .filter(|value| (0.0..=100.0).contains(value) && (allow_zero || *value > 0.0))
            .map(|value| value / 100.0)
            .ok_or_else(|| {
                format!("{field} must be a percentage in 0..=100 (zero only for premium or band)")
            })
    };
    let premium = percent("premium_pct", true)?;
    let volume_rate = percent("base_volume_pct", false)?;
    let range = percent("price_band_pct", true)?;
    let interval = request["interval_seconds"]
        .as_u64()
        .filter(|value| (1..=i32::MAX as u64).contains(value))
        .ok_or("interval_seconds must be a positive 32-bit integer")?;

    let limits = if !preview
        || request.get("max_orders").is_some()
        || request.get("duration_seconds").is_some()
    {
        if interval > 86_400 {
            return Err("interval_seconds must be at most 86400 with an explicit duration".into());
        }
        Some(split_limits(request)?)
    } else {
        None
    };
    let (key, body) = limit_order_body(request, "reference_price", preview)?;
    if !preview {
        return submit_split_order(
            request,
            key,
            body,
            "rule",
            &["premium_pct", "base_volume_pct"],
        );
    }
    let bridge = Bridge::from_request(request)?;
    bridge.check_order_contract(false)?;
    let reference_check = send_limit_order(&bridge, side, key, &body, true)?;
    // These are QMT's algorithm-panel enums; the PUT above does not exercise them.
    let mut result = json!({
        "status":"dry_run","submitted":false,"broker_accepted":null,
        "sdk":"algo_passorder","side":side,"reference_limit_check":reference_check,
        "user_order_param":{
            "OrderType":1,"PriceType":14,
            "SuperPriceType":0,"SuperPriceRate":premium,"VolumeType":10,"VolumeRate":volume_rate,
            "PlaceOrderInterval":interval,"SinglePriceRange":0,"PriceRangeType":0,
            "PriceRangeRate":range,"UseTrigger":0
        }
    });
    if let Some((max_orders, duration)) = limits {
        let params = &mut result["user_order_param"];
        params["MaxOrderCount"] = json!(max_orders);
        params["ValidTimeType"] = json!(0);
        params["ValidTimeElapse"] = json!(duration);
    }
    Ok(result)
}

pub(crate) fn random_order(request: &Value, preview: bool) -> Result<Value> {
    split_execution_mode(request, preview)?;
    check_arguments(
        request,
        &[
            "stock",
            "volume",
            "price",
            "user_order_id",
            "side",
            "min_child_shares",
            "max_child_shares",
            "interval_seconds",
            "max_orders",
            "duration_seconds",
            "price_band_pct",
            "dry_run",
        ],
    )?;
    let side = request["side"]
        .as_str()
        .filter(|side| matches!(*side, "buy" | "sell"))
        .ok_or("side must be buy or sell")?;
    let integer = |field: &str, min: u64, max: u64| {
        request[field]
            .as_u64()
            .filter(|value| (min..=max).contains(value))
            .ok_or_else(|| format!("{field} must be an integer between {min} and {max}"))
    };
    let minimum = integer("min_child_shares", 1, 1_000_000)?;
    let maximum = integer("max_child_shares", 1, 1_000_000)?;
    let interval = integer("interval_seconds", 10, 86_400)?;
    let (max_orders, duration) = split_limits(request)?;
    let band = request["price_band_pct"]
        .as_f64()
        .filter(|value| (0.0..=100.0).contains(value))
        .ok_or("price_band_pct must be between 0 and 100")?;
    let (key, body) = limit_order_body(request, "price", preview)?;
    if minimum > maximum
        || request["volume"]
            .as_u64()
            .is_some_and(|total| minimum > total)
    {
        return Err("min_child_shares must not exceed max_child_shares or the total volume".into());
    }
    if !preview {
        return submit_split_order(
            request,
            key,
            body,
            "random",
            &["min_child_shares", "max_child_shares"],
        );
    }
    let bridge = Bridge::from_request(request)?;
    bridge.check_order_contract(false)?;
    let limit_check = send_limit_order(&bridge, side, key, &body, true)?;
    Ok(json!({
        "status":"dry_run","submitted":false,"broker_accepted":null,
        "sdk":"algo_passorder","side":side,"reference_limit_check":limit_check,
        "user_order_param":{
            "OrderType":2,"PriceType":11,"SingleNumMin":minimum,"SingleNumMax":maximum,
            "SuperPriceType":0,"SuperPriceRate":0.0,
            "PlaceOrderInterval":interval,"MaxOrderCount":max_orders,
            "ValidTimeType":0,"ValidTimeElapse":duration,
            "SinglePriceRange":0,"PriceRangeType":0,"PriceRangeRate":band / 100.0,"UseTrigger":0
        }
    }))
}

fn split_execution_mode(request: &Value, preview: bool) -> Result<()> {
    if preview && request.get("dry_run").is_some() {
        return Err("unsupported daqmt argument".into());
    }
    if !preview && request["dry_run"] != false {
        return Err("algorithm submission requires explicit dry_run=false; use the preview command to preview".into());
    }
    Ok(())
}

fn split_limits(request: &Value) -> Result<(u64, u64)> {
    let max_orders = request["max_orders"]
        .as_u64()
        .filter(|value| (1..=9_999).contains(value))
        .ok_or("max_orders must be an integer between 1 and 9999")?;
    let duration = request["duration_seconds"]
        .as_u64()
        .filter(|value| (1..=86_400).contains(value))
        .ok_or("duration_seconds must be an integer between 1 and 86400")?;
    Ok((max_orders, duration))
}

fn submit_split_order(
    request: &Value,
    key: &str,
    mut body: Value,
    mode: &str,
    extra: &[&str],
) -> Result<Value> {
    if body["volume"]
        .as_u64()
        .is_some_and(|volume| volume > i32::MAX as u64)
    {
        return Err("volume must fit in a positive 32-bit integer".into());
    }
    // The bridge owns the mapping to native prType and validates the whole request independently.
    let body_fields = body
        .as_object_mut()
        .expect("limit_order_body returns an object");
    body_fields.remove("prType");
    body_fields.insert("mode".into(), json!(mode));
    for &name in [
        "side",
        "interval_seconds",
        "price_band_pct",
        "max_orders",
        "duration_seconds",
    ]
    .iter()
    .chain(extra)
    {
        body_fields.insert(name.into(), request[name].clone());
    }
    send_task_order(&Bridge::from_request(request)?, key, &body, true)
}

fn valid_clock(time: &str) -> bool {
    let bytes = time.as_bytes();
    bytes.len() == 8
        && bytes[2] == b':'
        && bytes[5] == b':'
        && [(0, 23), (3, 59), (6, 59)].into_iter().all(|(i, max)| {
            let (a, b) = (bytes[i], bytes[i + 1]);
            a.is_ascii_digit() && b.is_ascii_digit() && (a - b'0') * 10 + b - b'0' <= max
        })
}

fn check_algorithm_range(fields: &[Value], key: &str, unit: &str, value: f64) -> Result<()> {
    let mut matches = fields.iter().filter(|field| field["key"] == key);
    let field = matches
        .next()
        .ok_or_else(|| format!("QMT algorithm field {key} missing"))?;
    if matches.next().is_some() || field["unit"] != unit {
        return Err(format!("QMT algorithm field {key} has an unexpected definition").into());
    }
    let (lower, upper) = field["valueRange"]
        .as_str()
        .and_then(|range| range.split_once('-'))
        .and_then(|(lo, hi)| Some((lo.parse::<f64>().ok()?, hi.parse::<f64>().ok()?)))
        .filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && lo <= hi)
        .ok_or_else(|| format!("QMT algorithm field {key} has an invalid range"))?;
    if !(lower..=upper).contains(&value) {
        return Err(format!("{key} is outside QMT's range {lower}–{upper}").into());
    }
    Ok(())
}

pub(crate) fn orders(request: &Value) -> Result<Value> {
    check_arguments(request, &["cancelable_only"])?;
    let cancelable_only = match request.get("cancelable_only") {
        None => false,
        Some(value) => value.as_bool().ok_or("cancelable_only must be a boolean")?,
    };
    Ok(Value::Array(
        Bridge::from_request(request)?.orders(cancelable_only)?,
    ))
}

pub(crate) fn trades(request: &Value) -> Result<Value> {
    check_arguments(request, &[])?;
    Ok(Value::Array(
        Bridge::from_request(request)?.rows("/api/trade/status", "trades")?,
    ))
}

pub(crate) fn algo_tasks(request: &Value) -> Result<Value> {
    check_arguments(request, &[])?;
    let bridge = Bridge::from_request(request)?;
    let (status, reply) = bridge
        .send_json(
            "POST",
            "/api/call",
            &json!({"api":"global.get_trade_detail_data","params":{
                "accountID":bridge.account,"strAccountType":"STOCK","strDatatype":"TASK"
            }}),
        )
        .map_err(|_| "bridge TASK query failed")?;
    if status != 200 || reply["ok"] != true {
        return Err(format!("bridge TASK query failed (HTTP {status})").into());
    }
    let rows = reply["data"]
        .as_array()
        .ok_or("bridge TASK data is not a list")?;
    rows.iter()
        .map(|row| {
            let fields = &row["fields"];
            if row["$type"] != "sdk-object"
                || row["class"] != "CTaskDetail"
                || fields["m_strAccountID"].as_str() != Some(bridge.account.as_str())
            {
                return Err("invalid TASK row or account mismatch".into());
            }
            // The public documentation says integer; the deployed QMT sends a decimal string.
            let task_id = match &fields["m_nTaskId"] {
                Value::String(id)
                    if id.bytes().all(|byte| byte.is_ascii_digit())
                        && id.parse::<u64>().is_ok_and(|id| id != 0) =>
                {
                    id.clone()
                }
                Value::Number(number) if number.as_u64().is_some_and(|id| id != 0) => {
                    number.to_string()
                }
                _ => return Err("invalid TASK task ID".into()),
            };
            let text = |key: &str| {
                fields[key]
                    .as_str()
                    .ok_or_else(|| format!("invalid TASK {key}"))
            };
            let count = |key: &str| {
                fields[key]
                    .as_u64()
                    .ok_or_else(|| format!("invalid TASK {key}"))
            };
            let code = |key: &str| {
                fields[key]
                    .as_i64()
                    .ok_or_else(|| format!("invalid TASK {key}"))
            };
            Ok(json!({
                "task_id":task_id,"remark":text("m_strRemark")?,"stock":text("m_stockCode")?,
                "volume":count("m_nNum")?,"filled_volume":count("m_nBusinessNum")?,
                "status_code":code("m_eStatus")?,"order_type_code":code("m_eOrderType")?,
                "operation_type_code":code("m_eOperationType")?
            }))
        })
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
}

pub(crate) fn cancel(request: &Value) -> Result<Value> {
    let dry_run = explicit_dry_run(request)?;
    check_arguments(request, &["order_id", "dry_run"])?;
    let id = request["order_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
        .ok_or("requires the system order_id from the order list")?;
    let bridge = Bridge::from_request(request)?;
    if dry_run {
        // The cancel POST has no preview mode; only the eligibility GET is safe here.
        let rows = bridge.orders(true)?;
        let mut eligible = rows.iter().filter(|row| row["order_id"] == id);
        if eligible.next().is_none() || eligible.next().is_some() {
            return Err("no unique matching cancelable order; no cancel sent".into());
        }
        return Ok(json!({"status":"dry_run","order_sys_id":id,"cancelable":true}));
    }

    bridge.check_order_contract(true)?;
    let body = json!({"order_sys_id":id,"account":"stock"});
    let ambiguous = || UnknownOutcome::Cancel(id.into());
    let (status, reply) = bridge
        .send_json("POST", "/api/order/cancel_by_id", &body)
        .map_err(|_| ambiguous())?;
    if status == 200 && reply["status"] == "cancel_requested" && reply["order_sys_id"] == id {
        return Ok(reply);
    }
    if matches!(status, 400 | 403) {
        return Err(format!("bridge rejected cancel (HTTP {status})").into());
    }
    Err(ambiguous().into())
}

fn explicit_dry_run(request: &Value) -> Result<bool> {
    request["dry_run"]
        .as_bool()
        .ok_or_else(|| "requires an explicit boolean dry_run".into())
}

fn check_arguments(request: &Value, extra: &[&str]) -> Result<()> {
    if request["backend"] != "daqmt" {
        return Err("requires explicit backend=daqmt".into());
    }
    for key in request
        .as_object()
        .ok_or("request must be an object")?
        .keys()
    {
        if !matches!(key.as_str(), "id" | "command" | "backend" | "config")
            && !extra.contains(&key.as_str())
        {
            return Err("unsupported daqmt argument".into());
        }
    }
    Ok(())
}

fn validate_quote_symbols(quote_symbols: &[&str]) -> Result<()> {
    if quote_symbols.len() > 100
        || quote_symbols.iter().any(|symbol| {
            !symbol.split_once('.').is_some_and(|(code, exchange)| {
                code.len() == 6
                    && code.bytes().all(|b| b.is_ascii_digit())
                    && matches!(exchange, "SH" | "SZ")
            })
        })
    {
        return Err("rebalance quotes require at most 100 qualified SH/SZ symbols".into());
    }
    Ok(())
}

/// Read a reconciled account and optionally market ticks. All native queries are read-only.
pub fn read_rebalance_account(
    config: &str,
    quote_symbols: &[&str],
) -> Result<(RebalanceAccount, Option<Value>)> {
    validate_quote_symbols(quote_symbols)?;
    let bridge = Bridge::from_request(&json!({"config": config}))?;
    let account = bridge.reconciled_account()?;
    let ticks = if quote_symbols.is_empty() {
        None
    } else {
        Some(bridge.get_json(&format!(
            "/api/market/tick?symbols={}",
            quote_symbols.join(",")
        ))?)
    };
    Ok((account, ticks))
}

pub(crate) fn asset(request: &Value) -> Result<Value> {
    check_arguments(request, &[])?;
    Bridge::from_request(request)?.asset()
}

pub(crate) fn positions(request: &Value) -> Result<Value> {
    check_arguments(request, &[])?;
    Bridge::from_request(request)?.positions()
}

#[derive(Debug)]
pub struct BridgeUnavailable(String);

impl fmt::Display for BridgeUnavailable {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for BridgeUnavailable {}

fn read_failure(message: String, temporary: bool) -> Box<dyn std::error::Error + Send + Sync> {
    if temporary {
        BridgeUnavailable(message).into()
    } else {
        message.into()
    }
}

fn temporary_transport(error: &ureq::Transport) -> bool {
    matches!(
        error.kind(),
        ureq::ErrorKind::ConnectionFailed | ureq::ErrorKind::Io
    )
}

fn disconnected(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        error.kind(),
        BrokenPipe
            | ConnectionAborted
            | ConnectionRefused
            | ConnectionReset
            | NotConnected
            | TimedOut
            | UnexpectedEof
            | WouldBlock
    )
}

/// Pinned loopback identity exposing only account reads and market subscriptions.
pub struct RebalanceBridge(Bridge);

impl RebalanceBridge {
    pub fn new(config: &str) -> Result<Self> {
        Ok(Self(Bridge::from_request(&json!({"config": config}))?))
    }

    pub fn account(&self) -> Result<RebalanceAccount> {
        self.0.reconciled_account()
    }

    pub fn subscribe(&self, symbols: &[&str]) -> Result<QuoteStream> {
        if symbols.is_empty() {
            return Err("quote watch requires at least one stock".into());
        }
        validate_quote_symbols(symbols)?;
        let agent = Bridge::local_agent()
            .timeout_read(Duration::from_secs(35))
            .timeout_write(Duration::from_secs(5))
            .build();
        let path = format!("/api/market/whole-stream?codes={}", symbols.join(","));
        let response = self
            .0
            .request_with(&agent, "GET", &path)
            .set("Accept", "text/event-stream")
            .call();
        let response = match response {
            Ok(response) if response.status() == 200 => response,
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let status = response.status();
                // The bridge also uses 502 for ambiguous native subscription ownership.
                return Err(read_failure(
                    format!("QMT quote subscription failed (HTTP {status})"),
                    matches!(status, 503 | 504),
                ));
            }
            Err(ureq::Error::Transport(error)) => {
                return Err(read_failure(
                    "could not open QMT quote subscription".into(),
                    temporary_transport(&error),
                ));
            }
        };
        if !response.header("Content-Type").is_some_and(|header| {
            header
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim() == "text/event-stream")
        }) {
            return Err("QMT quote subscription did not return an event stream".into());
        }
        let mut stream = QuoteStream {
            reader: BufReader::new(response.into_reader()),
            line: String::new(),
        };
        let (true, metadata) = stream.frame()? else {
            return Err("QMT stream sent quotes before subscription confirmation".into());
        };
        if metadata["kind"] != "whole"
            || metadata["subscription_id"]
                .as_u64()
                .is_none_or(|id| id == 0)
            || metadata["codes"].as_array().is_none_or(|codes| {
                codes.len() != symbols.len()
                    || codes
                        .iter()
                        .zip(symbols)
                        .any(|(value, &code)| value != code)
            })
        {
            return Err("QMT quote subscription does not match the requested stocks".into());
        }
        Ok(stream)
    }
}

pub struct QuoteStream {
    reader: BufReader<Box<dyn Read + Send + Sync>>,
    line: String,
}

impl QuoteStream {
    fn line(&mut self) -> Result<&str> {
        self.line.clear();
        let n = (&mut self.reader)
            .take((MAX_REQUEST_BYTES + 1) as u64)
            .read_line(&mut self.line)
            .map_err(|error| {
                read_failure(
                    format!("QMT quote stream read failed: {error}"),
                    // The HTTP chunk decoder uses InvalidInput if TCP closes without a terminator.
                    disconnected(&error) || error.kind() == std::io::ErrorKind::InvalidInput,
                )
            })?;
        if n > MAX_REQUEST_BYTES {
            return Err("QMT quote stream line is too large".into());
        }
        if n == 0 || !self.line.ends_with('\n') {
            return Err(BridgeUnavailable("QMT quote stream disconnected".into()).into());
        }
        Ok(self.line.trim_end_matches(['\r', '\n']))
    }

    fn frame(&mut self) -> Result<(bool, Value)> {
        // The QMT bridge sends one JSON data line and a blank terminator per event.
        let subscribed = loop {
            let line = self.line()?;
            match line {
                "event: subscribed" => break true,
                "event: quote" => break false,
                "event: error" => return Err("QMT bridge stopped the quote stream".into()),
                _ if line.is_empty() || line.starts_with(':') => continue,
                _ => return Err("unexpected QMT quote stream event".into()),
            }
        };
        let data = self
            .line()?
            .strip_prefix("data: ")
            .ok_or("QMT quote stream event lacks data")?;
        let data = serde_json::from_str(data)?;
        if !self.line()?.is_empty() {
            return Err("invalid QMT quote stream frame terminator".into());
        }
        Ok((subscribed, data))
    }

    pub fn next_quotes(&mut self) -> Result<Value> {
        let (subscribed, data) = self.frame()?;
        if subscribed || !data.is_object() {
            return Err("expected a QMT quote update".into());
        }
        Ok(data)
    }
}

struct Bridge {
    agent: ureq::Agent,
    endpoint: SocketAddr,
    secret: String,
    account: String,
}

impl Bridge {
    fn from_request(request: &Value) -> Result<Self> {
        let config_path = request["config"]
            .as_str()
            .filter(|path| !path.is_empty())
            .ok_or("requires an explicit bridge connection.json path")?;
        let mut config =
            read_json(File::open(config_path).map_err(|_| "cannot open bridge connection.json")?)
                .map_err(|_| "invalid bridge connection.json")?;
        if config["protocol"].as_u64() != Some(1) {
            return Err("unsupported bridge configuration protocol".into());
        }
        let endpoint = config["endpoint"]
            .as_str()
            .and_then(|url| url.strip_prefix("http://"))
            .and_then(|url| {
                url.strip_suffix('/')
                    .unwrap_or(url)
                    .parse::<SocketAddr>()
                    .ok()
            })
            .filter(|addr| {
                addr.port() != 0
                    && matches!(
                        addr.ip(),
                        IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
                    )
            })
            .ok_or(
                "bridge endpoint must be plain HTTP on 127.0.0.1 or [::1] with an explicit port",
            )?;
        let mut header = |field: &str| match config[field].take() {
            Value::String(value)
                if (1..=8192).contains(&value.len())
                    && value.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                Ok(value)
            }
            _ => Err("invalid bridge account or secret"),
        };
        let (secret, account) = (header("secret")?, header("account")?);
        let agent = Self::local_agent().timeout(Duration::from_secs(5)).build();
        Ok(Self {
            agent,
            endpoint,
            secret,
            account,
        })
    }

    fn local_agent() -> ureq::AgentBuilder {
        ureq::builder()
            .try_proxy_from_env(false)
            .redirects(0)
            .max_idle_connections(0)
            .timeout_connect(Duration::from_secs(5))
    }

    fn asset(&self) -> Result<Value> {
        let asset = self.get_json("/api/account/asset")?;
        if asset["account_id"].as_str() != Some(self.account.as_str()) {
            return Err("bridge asset does not match the configured account".into());
        }
        Ok(asset)
    }

    fn positions(&self) -> Result<Value> {
        self.get_json("/api/holding")
    }

    fn bound_account(&self) -> Result<(Value, Value)> {
        Ok((self.asset()?, self.positions()?))
    }

    fn request(&self, method: &str, path: &str) -> ureq::Request {
        self.request_with(&self.agent, method, path)
    }

    fn request_with(&self, agent: &ureq::Agent, method: &str, path: &str) -> ureq::Request {
        agent
            .request(method, &format!("http://{}{path}", self.endpoint))
            .set("X-Bridge-Secret", &self.secret)
            .set("X-Bridge-Account", &self.account)
    }

    fn get_json(&self, path: &str) -> Result<Value> {
        let response = match self.request("GET", path).call() {
            Ok(response) if response.status() == 200 => response,
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let status = response.status();
                return Err(read_failure(
                    format!("bridge GET {path} failed (HTTP {status})"),
                    matches!(status, 502..=504),
                ));
            }
            Err(ureq::Error::Transport(error)) => {
                return Err(read_failure(
                    format!("bridge GET {path} failed"),
                    temporary_transport(&error),
                ));
            }
        };
        read_json(response.into_reader()).map_err(|error| {
            read_failure(
                format!("invalid bridge GET {path} response"),
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(disconnected),
            )
        })
    }

    fn send_json(&self, method: &str, path: &str, body: &Value) -> Result<(u16, Value)> {
        let response = match self
            .request(method, path)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
        {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(error) => return Err(error.into()),
        };
        Ok((response.status(), read_json(response.into_reader())?))
    }

    fn rows(&self, path: &str, key: &str) -> Result<Vec<Value>> {
        let mut reply = self.get_json(path)?;
        let Some(Value::Array(rows)) = reply.get_mut(key).map(Value::take) else {
            return Err(format!("bridge response is missing a {key} list").into());
        };
        if rows.iter().any(|row| !row.is_object()) {
            return Err(format!("bridge response has an invalid {key} row").into());
        }
        Ok(rows)
    }

    fn orders(&self, cancelable_only: bool) -> Result<Vec<Value>> {
        let path = if cancelable_only {
            "/api/order/status?cancelable_only=true"
        } else {
            "/api/order/status"
        };
        self.rows(path, "orders")
    }

    fn check_order_contract(&self, live: bool) -> Result<()> {
        let health = self
            .get_json("/api/health")
            .map_err(|_| "bridge health check failed; no order sent")?;
        // The marker comes from the running strategy, not the asset's file digest.
        if health["backend"] != "daqmt"
            || health["bridge_running"] != true
            || health["limit_order_contract"] != "v1"
        {
            return Err("bridge order contract not supported; no order sent".into());
        }
        if live && health["trading_enabled"] != true {
            return Err("bridge trading is disabled; no order sent".into());
        }
        Ok(())
    }
}

fn read_json(reader: impl Read) -> Result<Value> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err("bridge data exceeds byte limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}
