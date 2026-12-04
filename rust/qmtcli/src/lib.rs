//! Agent-facing dispatch; quote and account cores do not depend on this adapter.
mod bridge_order;
pub use bridge_order::{
    BridgeUnavailable, RebalanceAccount, RebalanceBridge, RebalanceExposure, read_rebalance_account,
};

use bson::Bson;
use qmt_quote::{QuoteClient, QuoteSession};
use qmt_trade::{AccountSession, protocol::Operation};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
    time::Duration,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum Command {
    Capabilities,
    Schema,
    Examples,
    Status,
    Doctor,
    FullTick,
    Instrument,
    Daily,
    Account(Operation),
    LimitOrder(&'static str),
    Cancel,
    SmartOrder { preview: bool },
    AlgoOrder { preview: bool },
    RandomOrder { preview: bool },
    AlgoTasks,
    StockList,
}
struct Spec {
    name: &'static str,
    command: Command,
    description: &'static str,
}
const SPECS: &[Spec] = &[
    Spec {
        name: "buy",
        command: Command::LimitOrder("buy"),
        description: "Preview or submit a Big QMT limit buy through the strategy bridge",
    },
    Spec {
        name: "sell",
        command: Command::LimitOrder("sell"),
        description: "Preview or submit a Big QMT limit sell through the strategy bridge",
    },
    Spec {
        name: "cancel",
        command: Command::Cancel,
        description: "Preview or request cancellation by Big QMT system order ID",
    },
    Spec {
        name: "smart-order-preview",
        command: Command::SmartOrder { preview: true },
        description: "Preview a Big QMT VWAP or TWAP limit plan without creating a task",
    },
    Spec {
        name: "smart-order",
        command: Command::SmartOrder { preview: false },
        description: "Send a single-stock VWAP/TWAP limit plan to an explicitly enabled Big QMT bridge",
    },
    Spec {
        name: "algo-order-preview",
        command: Command::AlgoOrder { preview: true },
        description: "Preview Big QMT rule-based order parameters without creating a task",
    },
    Spec {
        name: "random-order-preview",
        command: Command::RandomOrder { preview: true },
        description: "Preview a Big QMT fixed-price random-volume plan without creating a task",
    },
    Spec {
        name: "algo-order",
        command: Command::AlgoOrder { preview: false },
        description: "Send a capped Big QMT rule-based plan to an explicitly enabled bridge",
    },
    Spec {
        name: "random-order",
        command: Command::RandomOrder { preview: false },
        description: "Send a capped Big QMT fixed-price random-volume plan to an explicitly enabled bridge",
    },
    Spec {
        name: "algo-tasks",
        command: Command::AlgoTasks,
        description: "Read Big QMT task IDs and statuses for the bound stock account",
    },
    Spec {
        name: "watchlist-groups",
        command: Command::StockList,
        description: "List groups directly under Big QMT 我的",
    },
    Spec {
        name: "watchlist-stocks",
        command: Command::StockList,
        description: "Read a personal watchlist",
    },
    Spec {
        name: "watchlist-create",
        command: Command::StockList,
        description: "Create a personal watchlist; requires apply=true",
    },
    Spec {
        name: "watchlist-add",
        command: Command::StockList,
        description: "Add one stock to a personal watchlist; requires apply=true",
    },
    Spec {
        name: "watchlist-remove",
        command: Command::StockList,
        description: "Remove one stock from a personal watchlist; requires apply=true",
    },
    Spec {
        name: "basket-get",
        command: Command::StockList,
        description: "Read a named Big QMT basket",
    },
    Spec {
        name: "basket-save",
        command: Command::StockList,
        description: "Save the full basket configuration; requires apply=true; never places orders",
    },
    Spec {
        name: "basket-preview",
        command: Command::StockList,
        description: "Check each specified limit leg without saving or trading",
    },
    Spec {
        name: "instrument-detail",
        command: Command::Instrument,
        description: "Big QMT formula cached instrument information, one symbol",
    },
    Spec {
        name: "daily-bars",
        command: Command::Daily,
        description: "Big QMT formula latest OHLCV/amount daily bars, unadjusted client cache",
    },
    Spec {
        name: "asset",
        command: Command::Account(Operation::Asset),
        description: "Read native account assets",
    },
    Spec {
        name: "positions",
        command: Command::Account(Operation::Positions),
        description: "Read native account positions",
    },
    Spec {
        name: "orders",
        command: Command::Account(Operation::Orders),
        description: "Read Big QMT or MiniQMT orders, optionally cancelable only",
    },
    Spec {
        name: "trades",
        command: Command::Account(Operation::Trades),
        description: "Read Big QMT or MiniQMT fills",
    },
    Spec {
        name: "account-snapshot",
        command: Command::Account(Operation::Snapshot),
        description: "Non-atomic asset/positions/orders/trades through one retained worker",
    },
    Spec {
        name: "capabilities",
        command: Command::Capabilities,
        description: "Implemented Rust commands and limits",
    },
    Spec {
        name: "schema",
        command: Command::Schema,
        description: "JSON request schema",
    },
    Spec {
        name: "examples",
        command: Command::Examples,
        description: "Native request examples",
    },
    Spec {
        name: "status",
        command: Command::Status,
        description: "This process's session status, not broker login status",
    },
    Spec {
        name: "doctor",
        command: Command::Doctor,
        description: "Validate an installed quote runtime without connecting",
    },
    Spec {
        name: "full-tick",
        command: Command::FullTick,
        description: "Fresh query of the quote service's cached full-tick snapshot",
    },
];

#[derive(PartialEq)]
struct QuoteKey {
    root: PathBuf,
    port: u16,
    timeout: Duration,
}
#[derive(Default)]
pub struct Runtime {
    quote: Option<(QuoteKey, QuoteSession)>,
    formula: Option<(PathBuf, Duration, qmt_quote::formula::FormulaSession)>,
    account: AccountSession,
}

pub fn failure(message: impl ToString) -> Value {
    json!({"ok":false,"error":message.to_string()})
}

fn capabilities() -> Value {
    let daqmt_commands = SPECS
        .iter()
        .filter(|s| {
            matches!(
                s.command,
                Command::LimitOrder(_)
                    | Command::Cancel
                    | Command::SmartOrder { .. }
                    | Command::AlgoOrder { .. }
                    | Command::RandomOrder { .. }
                    | Command::AlgoTasks
                    | Command::StockList
                    | Command::Account(
                        Operation::Asset
                            | Operation::Positions
                            | Operation::Orders
                            | Operation::Trades,
                    )
            )
        })
        .map(|s| s.name)
        .collect::<Vec<_>>();
    json!({"implementation":"rust","version":env!("CARGO_PKG_VERSION"),
        "transport":["cli","rpc","jsonl-stdio"],"read_only":false,
        "commands":SPECS.iter().filter(|s|match s.command {
            Command::Account(
                Operation::Asset | Operation::Positions | Operation::Orders | Operation::Trades,
            ) => true,
            Command::Account(_) => qmt_trade::TRANSPORT_AVAILABLE,
            _ => true,
        }).map(|s|json!({"name":s.name,"description":s.description})).collect::<Vec<_>>(),
        "limits":{"symbols":1000,"request_bytes":MAX_REQUEST_BYTES},
        "account_transport_implemented":qmt_trade::TRANSPORT_AVAILABLE,
        "backends":{"daqmt":{"commands":daqmt_commands,"requires_explicit_dry_run":true,"smart_order_submission":true,"smart_order_requires_bridge_opt_in":true,"split_order_requires_bridge_opt_in":true,"configuration_writes_require_apply":true},"native":{"commands":["full-tick","asset","positions","orders","trades","account-snapshot"]},"formula":{"commands":["instrument-detail","daily-bars","full-tick"],"source":"client-cache","realtime":false,"limits":{"symbols":100,"daily_count":1000,"frame_bytes":qmt_quote::formula::MAX_FRAME},"daily_fields":["open","high","low","close","volume","amount"],"daily_dividend_type":"none","streaming":false,"compression":false}},
        "unavailable":{"account_subscriptions":"unsolicited native events not implemented","mcp":"not implemented",
                       "bulk_history":"not implemented; formula daily close reads available","subscriptions":"not implemented"}})
}

impl Runtime {
    pub fn handle(&mut self, request: &Value) -> Value {
        let mut response = match self.dispatch(request) {
            Ok(data) => json!({"ok":true,"data":data}),
            Err(e) => {
                let mut response = failure(&e);
                if let Some(outcome) = e.downcast_ref::<bridge_order::UnknownOutcome>() {
                    response["data"] = outcome.data();
                }
                response
            }
        };
        if let Some(id) = request.get("id").filter(|id| !id.is_null()) {
            response["id"] = id.clone();
        }
        response
    }

    fn dispatch(&mut self, request: &Value) -> Result<Value> {
        if !request.is_object() {
            return Err("request must be a JSON object".into());
        }
        let name = request["command"]
            .as_str()
            .ok_or("command must be a string")?;
        let normalized = name.replace('_', "-");
        let spec = SPECS
            .iter()
            .find(|s| s.name == normalized)
            .ok_or("unsupported Rust command; see capabilities")?;
        match spec.command {
            Command::Capabilities => Ok(capabilities()),
            Command::Schema => Ok(json!({"type":"object","required":["command"],"properties":{
            "command":{"enum":SPECS.iter().flat_map(|s|if s.name.contains('-') {
                vec![s.name.to_owned(),s.name.replace('-',"_")]
            } else {vec![s.name.to_owned()]}).collect::<Vec<_>>()},
            "backend":{"enum":["native","formula","daqmt"]},"path":{"type":"string","minLength":1},"symbols":{"type":"array","minItems":1,"maxItems":1000,"items":{"type":"string","pattern":"^[!-~]{1,64}$"}},
            "count":{"type":"integer","minimum":1,"maximum":1000},
            "account":{"type":"string","minLength":1,"maxLength":23,"pattern":"^[ -~]+$"},"account_type":{"enum":["STOCK","stock"]},"cancelable_only":{"type":"boolean"},
            "quote_port":{"type":"integer","minimum":1,"maximum":65535},"timeout":{"type":"number","minimum":0.1,"maximum":60},
            "config":{"type":"string","minLength":1},"stock":{"type":"string","pattern":"^[0-9]{6}\\.(SH|SZ|BJ)$"},
            "name":{"type":"string","minLength":1,"maxLength":80},
            "apply":{"const":true},
            "legs":{"type":"array","minItems":1,"maxItems":100,"items":{
                "type":"object","required":["stock","side","volume"],"additionalProperties":false,
                "properties":{"stock":{"type":"string","pattern":"^[0-9]{6}\\.(SH|SZ|BJ)$"},
                   "side":{"enum":["buy","sell"]},"volume":{"type":"integer","minimum":1,"maximum":2147483647},
                   "weight":{"type":"number","minimum":0,"maximum":1},"price":{"type":"number","exclusiveMinimum":0}},
                "oneOf":[{"required":["weight"]},{"required":["price"]}]}},
            "volume":{"type":"integer","minimum":1},"price":{"type":"number","exclusiveMinimum":0},
            "user_order_id":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,32}$"},"dry_run":{"type":"boolean"},
            "order_id":{"type":"string","minLength":1,"pattern":"\\S"},
            "side":{"enum":["buy","sell"]},"algorithm":{"enum":["VWAP","TWAP"]},
            "start_time":{"type":"string","pattern":"^(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]$"},
            "end_time":{"type":"string","pattern":"^(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]$"},
            "participation_pct":{"type":"number","minimum":0,"maximum":100},
            "reference_price":{"type":"number","exclusiveMinimum":0},
            "premium_pct":{"type":"number","minimum":0,"maximum":100},
            "base_volume_pct":{"type":"number","exclusiveMinimum":0,"maximum":100},
            "interval_seconds":{"type":"integer","minimum":1,"maximum":2147483647},
            "price_band_pct":{"type":"number","minimum":0,"maximum":100},
            "min_child_shares":{"type":"integer","minimum":1,"maximum":1000000},
            "max_child_shares":{"type":"integer","minimum":1,"maximum":1000000},
            "max_orders":{"type":"integer","minimum":1,"maximum":9999},
            "duration_seconds":{"type":"integer","minimum":1,"maximum":86400},
            "min_order_amount":{"type":"integer","minimum":0,"maximum":100000}},
            "allOf":[
                {"if":{"properties":{"command":{"enum":["instrument-detail","instrument_detail","daily-bars","daily_bars"]}}},"then":{"required":["backend","path","symbols"],"properties":{"backend":{"const":"formula"}}}},
                {"if":{"properties":{"backend":{"const":"formula"}},"required":["backend"]},"then":{"properties":{"symbols":{"maxItems":100,"uniqueItems":true,"items":{"type":"string","pattern":"^[A-Za-z0-9]{1,24}\\.(SH|SZ|BJ)$"}}}}},
                {"if":{"properties":{"command":{"enum":["instrument-detail","instrument_detail"]}}},"then":{"properties":{"symbols":{"maxItems":1}}}},
                {"if":{"properties":{"backend":{"const":"formula"},"command":{"enum":["instrument-detail","instrument_detail","full-tick","full_tick"]}},"required":["backend","command"]},"then":{"properties":{"count":{"const":1}}}},
                {"if":{"properties":{"backend":{"const":"formula"}},"required":["backend"]},"then":{"propertyNames":{"enum":["id","command","backend","path","symbols","count","timeout"]}}},
                {"if":{"properties":{"command":{"enum":["full-tick","full_tick"]}}},"then":{"required":["backend","path","symbols"]}},
                {"if":{"properties":{"command":{"const":"doctor"}}},"then":{"required":["path"]}},
                {"if":{"properties":{"command":{"enum":["buy","sell"]}}},"then":{"required":["backend","config","stock","volume","price","user_order_id","dry_run"],"properties":{"backend":{"const":"daqmt"}},"propertyNames":{"enum":["id","command","backend","config","stock","volume","price","user_order_id","dry_run"]}}},
                {"if":{"properties":{"command":{"const":"cancel"}}},"then":{"required":["backend","config","order_id","dry_run"],"properties":{"backend":{"const":"daqmt"}},"propertyNames":{"enum":["id","command","backend","config","order_id","dry_run"]}}},
                {"if":{"properties":{"command":{"enum":["smart-order-preview","smart_order_preview"]}}},"then":{
                    "required":["backend","config","stock","volume","price","user_order_id","side","algorithm","start_time","end_time","participation_pct","min_order_amount"],
                    "properties":{"backend":{"const":"daqmt"}},
                    "propertyNames":{"enum":["id","command","backend","config","stock","volume","price","user_order_id","side","algorithm","start_time","end_time","participation_pct","min_order_amount"]}}},
                {"if":{"properties":{"command":{"enum":["smart-order","smart_order"]}}},"then":{
                    "required":["backend","config","stock","volume","price","user_order_id","side","algorithm","start_time","end_time","participation_pct","min_order_amount","dry_run"],
                    "properties":{"backend":{"const":"daqmt"},"dry_run":{"const":false},"volume":{"maximum":2147483647}},
                    "propertyNames":{"enum":["id","command","backend","config","stock","volume","price","user_order_id","side","algorithm","start_time","end_time","participation_pct","min_order_amount","dry_run"]}}},
                {"if":{"properties":{"command":{"enum":["algo-order-preview","algo_order_preview"]}}},"then":{
                    "required":["backend","config","stock","volume","reference_price","user_order_id","side","premium_pct","base_volume_pct","interval_seconds","price_band_pct"],
                    "properties":{"backend":{"const":"daqmt"}},
                    "dependentRequired":{"max_orders":["duration_seconds"],"duration_seconds":["max_orders"]},
                    "if":{"required":["max_orders"]},"then":{"properties":{"interval_seconds":{"maximum":86400}}},
                    "propertyNames":{"enum":["id","command","backend","config","stock","volume","reference_price","user_order_id","side","premium_pct","base_volume_pct","interval_seconds","price_band_pct","max_orders","duration_seconds"]}}},
                {"if":{"properties":{"command":{"enum":["random-order-preview","random_order_preview"]}}},"then":{
                    "required":["backend","config","stock","volume","price","user_order_id","side","min_child_shares","max_child_shares","interval_seconds","max_orders","duration_seconds","price_band_pct"],
                    "properties":{"backend":{"const":"daqmt"},"interval_seconds":{"minimum":10,"maximum":86400}},
                    "propertyNames":{"enum":["id","command","backend","config","stock","volume","price","user_order_id","side","min_child_shares","max_child_shares","interval_seconds","max_orders","duration_seconds","price_band_pct"]}}},
                {"if":{"properties":{"command":{"enum":["algo-order","algo_order"]}}},"then":{
                    "required":["backend","config","stock","volume","reference_price","user_order_id","side","premium_pct","base_volume_pct","interval_seconds","price_band_pct","max_orders","duration_seconds","dry_run"],
                    "properties":{"backend":{"const":"daqmt"},"interval_seconds":{"maximum":86400},"volume":{"maximum":2147483647},"dry_run":{"const":false}},
                    "propertyNames":{"enum":["id","command","backend","config","stock","volume","reference_price","user_order_id","side","premium_pct","base_volume_pct","interval_seconds","price_band_pct","max_orders","duration_seconds","dry_run"]}}},
                {"if":{"properties":{"command":{"enum":["random-order","random_order"]}}},"then":{
                    "required":["backend","config","stock","volume","price","user_order_id","side","min_child_shares","max_child_shares","interval_seconds","max_orders","duration_seconds","price_band_pct","dry_run"],
                    "properties":{"backend":{"const":"daqmt"},"interval_seconds":{"minimum":10,"maximum":86400},"volume":{"maximum":2147483647},"dry_run":{"const":false}},
                    "propertyNames":{"enum":["id","command","backend","config","stock","volume","price","user_order_id","side","min_child_shares","max_child_shares","interval_seconds","max_orders","duration_seconds","price_band_pct","dry_run"]}}},
                {"if":{"properties":{"command":{"enum":["algo-tasks","algo_tasks"]}}},"then":{
                    "required":["backend","config"],"properties":{"backend":{"const":"daqmt"}},
                    "propertyNames":{"enum":["id","command","backend","config"]}}},
                {"if":{"properties":{"command":{"enum":["watchlist-groups","watchlist_groups","watchlist-stocks","watchlist_stocks","watchlist-create","watchlist_create","watchlist-add","watchlist_add","watchlist-remove","watchlist_remove","basket-get","basket_get","basket-save","basket_save","basket-preview","basket_preview"]}}},
                 "then":{"required":["backend","config"],"properties":{"backend":{"const":"daqmt"}}}},
                {"if":{"properties":{"command":{"enum":["watchlist-stocks","watchlist_stocks","watchlist-create","watchlist_create","watchlist-add","watchlist_add","watchlist-remove","watchlist_remove","basket-get","basket_get","basket-save","basket_save"]}}},"then":{"required":["name"]}},
                {"if":{"properties":{"command":{"enum":["watchlist-create","watchlist_create","watchlist-add","watchlist_add","watchlist-remove","watchlist_remove","basket-save","basket_save"]}}},"then":{"required":["apply"]}},
                {"if":{"properties":{"command":{"enum":["watchlist-add","watchlist_add","watchlist-remove","watchlist_remove"]}}},"then":{"required":["stock"]}},
                {"if":{"properties":{"command":{"enum":["basket-save","basket_save"]}}},"then":{"required":["legs"],"properties":{"legs":{"items":{"required":["weight"]}}}}},
                {"if":{"properties":{"command":{"enum":["basket-preview","basket_preview"]}}},"then":{
                    "required":["legs"],"properties":{"legs":{"items":{"required":["price"]}}},
                    "propertyNames":{"enum":["id","command","backend","config","legs"]}}},
                {"if":{"properties":{"command":{"enum":["orders","trades"]}}},"then":{"required":["backend"],"properties":{"backend":{"enum":["native","daqmt"]}},
                    "if":{"properties":{"backend":{"const":"daqmt"}}},
                    "then":{"required":["config"],"propertyNames":{"enum":["id","command","backend","config","cancelable_only"]}},
                    "else":{"required":["path","account"]}}},
                {"if":{"properties":{"command":{"const":"trades"},"backend":{"const":"daqmt"}},"required":["backend"]},"then":{"not":{"required":["cancelable_only"]}}},
                {"if":{"properties":{"command":{"enum":["asset","positions"]}}},"then":{"required":["backend"],"properties":{"backend":{"enum":["native","daqmt"]}},"if":{"properties":{"backend":{"const":"daqmt"}}},"then":{"required":["config"],"propertyNames":{"enum":["id","command","backend","config"]}},"else":{"required":["path","account"]}}},
                {"if":{"properties":{"command":{"enum":["account-snapshot","account_snapshot"]}}},"then":{"required":["backend","path","account"],"properties":{"backend":{"const":"native"}}}},
            ]})),
            Command::Examples => Ok(json!([
                {"id":20,"command":"asset","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"},
                {"id":21,"command":"positions","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"},
                {"id":1,"command":"full_tick","backend":"native",
                "path":"D:\\QMT","symbols":["600000.SH","000001.SZ"]},
                {"id":2,"command":"account_snapshot","backend":"native","path":"D:\\QMT","account":"YOUR_ACCOUNT"},
                {"id":3,"command":"instrument-detail","backend":"formula","path":"D:\\QMT","symbols":["000001.SZ"]},
                {"id":4,"command":"daily-bars","backend":"formula","path":"D:\\QMT","symbols":["000001.SZ","600000.SH"],"count":2},
                {"id":5,"command":"full-tick","backend":"formula","path":"D:\\QMT","symbols":["600000.SH"]},
                {"id":6,"command":"buy","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","stock":"000001.SZ","volume":100,"price":10.0,"user_order_id":"preview-6","dry_run":true},
                {"id":7,"command":"orders","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","cancelable_only":true},
                {"id":8,"command":"trades","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"},
                {"id":9,"command":"cancel","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","order_id":"SYSTEM_ORDER_ID","dry_run":true},
                {"id":10,"command":"smart-order-preview","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","side":"buy","algorithm":"VWAP","stock":"000001.SZ","volume":100,"price":10.0,"user_order_id":"algo-preview-10","start_time":"10:00:00","end_time":"10:30:00","participation_pct":20,"min_order_amount":0},
                {"id":11,"command":"algo-order-preview","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","side":"buy","stock":"000001.SZ","volume":100,"reference_price":12.34,"user_order_id":"rules-preview-11","premium_pct":0,"base_volume_pct":10,"interval_seconds":60,"price_band_pct":5},
                {"id":12,"command":"algo-tasks","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"},
                {"id":13,"command":"random-order-preview","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","side":"buy","stock":"000001.SZ","volume":1000,"price":12.34,"user_order_id":"random-preview-13","min_child_shares":100,"max_child_shares":300,"interval_seconds":60,"max_orders":10,"duration_seconds":1800,"price_band_pct":5}])),
            Command::Status => Ok(json!({"implementation":"rust","scope":"this process",
                "quote_session_connected":self.quote.is_some(),"broker_login":"not checked",
                "formula_session_connected":self.formula.is_some(),
                "account_transport_implemented":qmt_trade::TRANSPORT_AVAILABLE,"account_transport_available":self.account.connected(),"native_generation":self.account.generation()})),
            Command::Doctor => {
                if request["backend"] == "formula" {
                    let (root, _) = formula_key(request)?;
                    let port = qmt_quote::formula::endpoint(&root)?;
                    return Ok(
                        json!({"formula_profile":"matched","host":"127.0.0.1","port":port,"service_connection":"not attempted","source":"client-cache"}),
                    );
                }
                let key = quote_key(request)?;
                QuoteClient::new(&key.root).validate_runtime()?;
                Ok(
                    json!({"quote_profile":"matched","service_connection":"not attempted",
                    "account_transport_implemented":qmt_trade::TRANSPORT_AVAILABLE,"account_transport_available":self.account.connected(),
                    "account_profile":qmt_trade::profile::validate(&key.root).map(|_|"matched".to_owned()).unwrap_or_else(|e|format!("unmatched: {e}")),
                    "account_service_queue_present":key.root.join("userdata_mini/up_queue_xtquant").is_file()}),
                )
            }
            Command::FullTick if request["backend"] == "formula" => {
                self.formula_read(request, qmt_quote::formula::ReadKind::Snapshot)
            }
            Command::FullTick => self.full_tick(request),
            Command::Instrument => {
                self.formula_read(request, qmt_quote::formula::ReadKind::Instrument)
            }
            Command::Daily => self.formula_read(request, qmt_quote::formula::ReadKind::Daily),
            Command::Account(operation) => self.account_query(request, operation),
            Command::Cancel => bridge_order::cancel(request),
            Command::LimitOrder(side) => bridge_order::submit(side, request),
            Command::SmartOrder { preview } => bridge_order::smart_order(request, preview),
            Command::AlgoOrder { preview } => bridge_order::algo_order(request, preview),
            Command::RandomOrder { preview } => bridge_order::random_order(request, preview),
            Command::AlgoTasks => bridge_order::algo_tasks(request),
            Command::StockList => bridge_order::lists::request(spec.name, request),
        }
    }

    fn formula_read(
        &mut self,
        request: &Value,
        kind: qmt_quote::formula::ReadKind,
    ) -> Result<Value> {
        if request["backend"] != "formula" {
            return Err("public Big QMT reads require explicit backend=formula".into());
        }
        for key in request
            .as_object()
            .ok_or("request must be an object")?
            .keys()
        {
            if ![
                "id", "command", "backend", "path", "symbols", "count", "timeout",
            ]
            .contains(&key.as_str())
            {
                return Err(format!("unsupported formula argument: {key}").into());
            }
        }
        let symbols = request["symbols"]
            .as_array()
            .ok_or("symbols must be an array")?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or("symbols must contain strings")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let count = match request.get("count") {
            None => {
                if matches!(kind, qmt_quote::formula::ReadKind::Daily) {
                    2
                } else {
                    1
                }
            }
            Some(v) => v.as_u64().ok_or("count must be an integer")?,
        };
        if !matches!(kind, qmt_quote::formula::ReadKind::Daily) && count != 1 {
            return Err("count must be 1 for instrument-detail/full-tick".into());
        }
        let query = qmt_quote::formula::PublicRead::new(kind, symbols, count)?;
        let (root, timeout) = formula_key(request)?;
        if self
            .formula
            .as_ref()
            .is_none_or(|(r, t, _)| r != &root || *t != timeout)
        {
            self.formula = None;
            let session = qmt_quote::formula::FormulaSession::connect(&root, timeout)?;
            self.formula = Some((root, timeout, session));
        }
        let result = self
            .formula
            .as_mut()
            .ok_or("missing formula session")?
            .2
            .read(&query);
        if result.is_err() {
            self.formula = None;
        }
        result
    }

    fn account_query(&mut self, request: &Value, mut operation: Operation) -> Result<Value> {
        if request["backend"] == "daqmt" {
            return match operation {
                Operation::Orders => bridge_order::orders(request),
                Operation::Trades => bridge_order::trades(request),
                Operation::Asset => bridge_order::asset(request),
                Operation::Positions => bridge_order::positions(request),
                _ => Err(
                    "Big QMT account reads support asset, positions, orders and trades only".into(),
                ),
            };
        }
        if request["backend"].as_str() != Some("native") {
            return Err("Rust account queries require explicit backend=native".into());
        }
        let account = request["account"].as_str().ok_or("requires account")?;
        let kind = match request.get("account_type") {
            None => "STOCK",
            Some(v) => v.as_str().ok_or("account_type must be a string")?,
        };
        qmt_trade::encode_account(account, kind)?;
        if matches!(operation, Operation::Orders) {
            match request.get("cancelable_only") {
                Some(Value::Bool(true)) => operation = Operation::CancelableOrders,
                Some(Value::Bool(false)) | None => {}
                _ => return Err("cancelable_only must be a boolean".into()),
            }
        }
        let path = request["path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("requires an explicit QMT path")?;
        let timeout = match request.get("timeout") {
            None => 5.0,
            Some(v) => v.as_f64().ok_or("timeout must be numeric")?,
        };
        if !timeout.is_finite() || !(0.1..=60.0).contains(&timeout) {
            return Err("timeout must be 0.1 to 60 seconds".into());
        }
        let data = self.account.query(
            std::path::Path::new(path),
            account,
            kind,
            operation,
            Duration::from_secs_f64(timeout),
        )?;
        let key = match operation {
            Operation::Asset => "asset",
            Operation::Positions => "positions",
            Operation::Orders | Operation::CancelableOrders => "orders",
            Operation::Trades => "trades",
            Operation::Snapshot => return Ok(data),
        };
        data.get(key)
            .cloned()
            .ok_or_else(|| "native worker returned an incomplete result".into())
    }

    fn full_tick(&mut self, request: &Value) -> Result<Value> {
        // The Python entry defaults to SDK. Do not silently reinterpret that default.
        if request["backend"].as_str() != Some("native") {
            return Err(
                "Rust full-tick requires explicit backend=native; SDK fallback is unavailable"
                    .into(),
            );
        }
        let values = request["symbols"]
            .as_array()
            .ok_or("symbols must be an array")?;
        if values.is_empty() || values.len() > 1000 {
            return Err("requires 1 to 1000 symbols".into());
        }
        let symbols = values
            .iter()
            .map(|s| s.as_str().ok_or("symbols must contain strings"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if symbols
            .iter()
            .any(|s| s.is_empty() || s.len() > 64 || !s.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err("symbols must be nonempty printable ASCII, max 64 bytes".into());
        }
        let key = quote_key(request)?;
        if self
            .quote
            .as_ref()
            .is_none_or(|(current, _)| current != &key)
        {
            // Drop the old owner before attempting a differently configured session.
            self.quote = None;
            let session = QuoteClient::new(&key.root)
                .with_port(key.port)
                .with_timeout(key.timeout)
                .connect()?;
            self.quote = Some((key, session));
        }
        let result = self
            .quote
            .as_mut()
            .ok_or("missing quote session")?
            .1
            .get_full_tick(&symbols);
        match result {
            Ok(data) => Ok(Bson::Document(data).into_relaxed_extjson()),
            Err(e) => {
                self.quote = None;
                Err(e)
            }
        }
    }
}

fn formula_key(request: &Value) -> Result<(PathBuf, Duration)> {
    let path = request["path"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("requires an explicit QMT installation root")?;
    let timeout = match request.get("timeout") {
        None => 5.0,
        Some(v) => v.as_f64().ok_or("timeout must be numeric")?,
    };
    if !timeout.is_finite() || !(0.1..=60.0).contains(&timeout) {
        return Err("timeout must be 0.1 to 60 seconds".into());
    }
    Ok((
        PathBuf::from(path).canonicalize()?,
        Duration::from_secs_f64(timeout),
    ))
}

fn quote_key(request: &Value) -> Result<QuoteKey> {
    let path = request["path"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("requires an explicit QMT path")?;
    let mut root = PathBuf::from(path).canonicalize()?;
    if root.file_name().is_some_and(|name| name == "userdata_mini") {
        root = root
            .parent()
            .ok_or("invalid userdata_mini path")?
            .to_owned();
    }
    let port = match request.get("quote_port") {
        None => 58610,
        Some(n) => n
            .as_u64()
            .filter(|n| (1..=65535).contains(n))
            .ok_or("invalid quote_port")? as u16,
    };
    let timeout = match request.get("timeout") {
        None => 5.0,
        Some(n) => n.as_f64().ok_or("timeout must be numeric")?,
    };
    if !timeout.is_finite() || !(0.1..=60.0).contains(&timeout) {
        return Err("timeout must be 0.1 to 60 seconds".into());
    }
    Ok(QuoteKey {
        root,
        port,
        timeout: Duration::from_secs_f64(timeout),
    })
}

pub fn emit(output: &mut impl Write, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub fn serve(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut runtime = Runtime::default();
    loop {
        let mut line = Vec::new();
        let n = (&mut input)
            .take((MAX_REQUEST_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        } // Runtime drops its owned quote socket at EOF.
        if n > MAX_REQUEST_BYTES {
            if line.last() != Some(&b'\n') {
                input.skip_until(b'\n')?;
            }
            emit(&mut output, &failure("request exceeds byte limit"))?;
            continue;
        }
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text.trim().trim_start_matches('\u{feff}'),
            Err(_) => {
                emit(&mut output, &failure("request must be UTF-8"))?;
                continue;
            }
        };
        if text.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(text) {
            Ok(request) => runtime.handle(&request),
            Err(_) => failure("invalid JSON request"),
        };
        emit(&mut output, &response)?;
    }
}
