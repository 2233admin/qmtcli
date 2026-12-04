mod rebalance;
mod replay;

use qmtcli_rs::{MAX_REQUEST_BYTES, Result, Runtime, emit, failure, serve};
use serde_json::{Value, json};
use std::io::{self, Read};

fn run() -> Result<bool> {
    let args = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().map_err(|_| "arguments must be Unicode"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    match args.first().map(String::as_str) {
        Some("--internal-account-worker") if args.len() == 1 => Ok(qmt_trade::run_worker().is_ok()),
        Some("server") if args.len() == 1 => {
            serve(io::stdin().lock(), io::stdout().lock())?;
            Ok(true)
        }
        Some("replay") if args.len() <= 2 => {
            let response = replay::run(args.get(1).map(String::as_str))?;
            emit(&mut io::stdout().lock(), &response)?;
            Ok(true)
        }
        Some("rebalance") if args.len() == 3 => {
            let report = rebalance::run(args[1].as_ref(), args[2].as_ref())?;
            emit(&mut io::stdout().lock(), &report)?;
            Ok(true)
        }
        Some("rebalance-watch") if args.len() == 2 => {
            rebalance::watch(args[1].as_ref(), &mut io::stdout().lock())?;
            Ok(true)
        }
        Some("rpc") if args.len() <= 2 => {
            let bytes = if let Some(arg) = args.get(1) {
                arg.as_bytes().to_vec()
            } else {
                let mut data = Vec::new();
                io::stdin()
                    .take((MAX_REQUEST_BYTES + 1) as u64)
                    .read_to_end(&mut data)?;
                data
            };
            if bytes.len() > MAX_REQUEST_BYTES {
                return Err("request exceeds byte limit".into());
            }
            let request: Value = serde_json::from_slice(&bytes)?;
            let response = Runtime::default().handle(&request);
            emit(&mut io::stdout().lock(), &response)?;
            Ok(response["ok"] == true)
        }
        Some("account") => {
            let response = account_command(&args[1..])?;
            emit(&mut io::stdout().lock(), &response)?;
            Ok(response["ok"] == true)
        }
        Some("--help" | "-h") | None => {
            emit(
                &mut io::stdout().lock(),
                &json!({"ok":true,"data":{"usage":
                "qmtcli-rs capabilities|schema|examples|status; qmtcli-rs rpc [JSON]; qmtcli-rs server; qmtcli-rs replay [FILE]; qmtcli-rs rebalance JOB STATE_DIR; qmtcli-rs rebalance-watch JOB; qmtcli-rs account asset|positions|orders|trades [--config FILE] (orders also accepts --cancelable-only); qmtcli-rs account buy-preview|sell-preview STOCK SHARES PRICE USER_ORDER_ID [--config FILE]; qmtcli-rs account cancel-preview SYSTEM_ORDER_ID [--config FILE]"}}),
            )?;
            Ok(true)
        }
        Some(command) if args.len() == 1 => {
            let response = Runtime::default().handle(&json!({"command":command}));
            emit(&mut io::stdout().lock(), &response)?;
            Ok(response["ok"] == true)
        }
        _ => Err("unsupported arguments; use --help or rpc JSON".into()),
    }
}

fn account_command(args: &[String]) -> Result<Value> {
    let (operation, rest) = args
        .split_first()
        .ok_or("usage: qmtcli-rs account <command>; see --help")?;
    let (mut request, mut rest) = match operation.as_str() {
        "asset" | "positions" | "orders" | "trades" => (json!({"command":operation}), rest),
        "buy-preview" | "sell-preview" => {
            let [stock, shares, price, user_order_id, flags @ ..] = rest else {
                return Err("limit preview requires STOCK SHARES PRICE USER_ORDER_ID".into());
            };
            let command = if operation == "buy-preview" {
                "buy"
            } else {
                "sell"
            };
            (
                json!({
                    "command":command,
                    "stock":stock,
                    "volume":shares.parse::<u64>().map_err(|_| "SHARES must be an integer")?,
                    "price":price.parse::<f64>().map_err(|_| "PRICE must be a number")?,
                    "user_order_id":user_order_id,
                    "dry_run":true
                }),
                flags,
            )
        }
        "cancel-preview" => {
            let [order_id, flags @ ..] = rest else {
                return Err("cancel-preview requires SYSTEM_ORDER_ID".into());
            };
            (
                json!({"command":"cancel","order_id":order_id,"dry_run":true}),
                flags,
            )
        }
        _ => return Err("unsupported account command; see --help".into()),
    };
    let mut config = None;
    while let Some(flag) = rest.first() {
        match flag.as_str() {
            "--config" if rest.len() >= 2 => {
                config = Some(rest[1].clone());
                rest = &rest[2..];
            }
            "--config" => return Err("--config requires a file path".into()),
            "--cancelable-only" if operation == "orders" => {
                request["cancelable_only"] = Value::Bool(true);
                rest = &rest[1..];
            }
            other => return Err(format!("unsupported account argument: {other}").into()),
        }
    }
    let config = config
        .or_else(default_connection)
        .ok_or("requires --config or %LOCALAPPDATA%\\QmtCli\\daqmt\\connection.json")?;
    request["backend"] = json!("daqmt");
    request["config"] = json!(config);
    let mut response = Runtime::default().handle(&request);
    if response["ok"] == true && matches!(operation.as_str(), "orders" | "trades") {
        let data = response["data"].take();
        response["data"] = json!({(operation.as_str()): data});
    }
    Ok(response)
}

fn default_connection() -> Option<String> {
    std::env::var("LOCALAPPDATA").ok().map(|base| {
        std::path::Path::new(&base)
            .join("QmtCli")
            .join("daqmt")
            .join("connection.json")
            .to_string_lossy()
            .into_owned()
    })
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::FAILURE,
        Err(e) => {
            let _ = emit(&mut io::stdout().lock(), &failure(e));
            std::process::ExitCode::FAILURE
        }
    }
}
