use super::{Bridge, Result, check_arguments, limit_price, send_limit_order, stock_symbol};
use serde_json::{Value, json};
use std::collections::HashSet;

pub(crate) fn request(command: &str, request: &Value) -> Result<Value> {
    let fields: &[&str] = match command {
        "watchlist-groups" => &[],
        "watchlist-stocks" | "basket-get" => &["name"],
        "watchlist-create" => &["name", "apply"],
        "watchlist-add" | "watchlist-remove" => &["name", "stock", "apply"],
        "basket-save" => &["name", "legs", "apply"],
        "basket-preview" => &["legs"],
        _ => unreachable!(),
    };
    check_arguments(request, fields)?;
    if fields.contains(&"apply") && request["apply"] != true {
        return Err("configuration changes require explicit apply=true".into());
    }
    if command == "basket-preview" {
        return preview(request);
    }
    let name = if fields.contains(&"name") {
        request["name"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.chars().count() <= 80
                    && *s == s.trim()
                    && !s.chars().any(|c| c.is_control() || matches!(c, '/' | '\\'))
            })
            .ok_or("requires a nonblank name without slashes or control characters")?
    } else {
        ""
    };
    let bridge = Bridge::from_request(request)?;
    match command {
        "watchlist-groups" => groups(&bridge),
        "watchlist-stocks" => {
            personal_group(&bridge, name)?;
            stocks(&bridge, name)
        }
        "watchlist-create" => {
            if contains(&groups(&bridge)?, name) {
                return Err("personal group already exists; no write sent".into());
            }
            write(
                &bridge,
                "global.create_sector",
                json!({"parent_node":"我的","sector_name":name,"overwrite":false}),
            )?;
            let groups = groups(&bridge).map_err(|_| UNCONFIRMED)?;
            if !contains(&groups, name) {
                return Err(UNCONFIRMED.into());
            }
            let members = stocks(&bridge, name).map_err(|_| UNCONFIRMED)?;
            if members.as_array().is_none_or(|members| !members.is_empty()) {
                return Err(UNCONFIRMED.into());
            }
            Ok(json!({"name":name,"stocks":members,"status":"observed"}))
        }
        "watchlist-add" | "watchlist-remove" => {
            let stock = stock_symbol(&request["stock"])?;
            let add = command == "watchlist-add";
            personal_group(&bridge, name)?;
            let mut members = stocks(&bridge, name)?;
            let already = contains(&members, stock) == add;
            if !already {
                let api = if add {
                    "global.add_stock_to_sector"
                } else {
                    "global.remove_stock_from_sector"
                };
                write(&bridge, api, json!({"sector":name,"stock_code":stock}))?;
                members = stocks(&bridge, name).map_err(|_| UNCONFIRMED)?;
                if contains(&members, stock) != add {
                    return Err(UNCONFIRMED.into());
                }
            }
            Ok(
                json!({"name":name,"stocks":members,"status":if already {"unchanged"} else {"observed"}}),
            )
        }
        "basket-get" => basket(&bridge, name),
        "basket-save" => {
            let items = legs(request, "weight")?
                .iter()
                .map(|leg| {
                    let weight = leg["weight"]
                        .as_f64()
                        .filter(|v| (0.0..=1.0).contains(v))
                        .ok_or("weight must be a fraction from 0 to 1")?;
                    Ok(
                        json!({"stock":leg["stock"],"weight":weight,"quantity":leg["volume"],
                    "optType":if leg["side"] == "buy" {23} else {24}}),
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            // Do not overwrite a basket that this client fails to understand.
            let _ = basket(&bridge, name)?;
            let native = json!({"name":name,"stocks":items});
            write(&bridge, "global.set_basket", json!({"basketDict":native}))?;
            let observed = basket(&bridge, name).map_err(|_| UNCONFIRMED)?;
            let rows = observed["stocks"].as_array().ok_or(UNCONFIRMED)?;
            if rows.len() != items.len()
                || !rows.iter().zip(&items).all(|(actual, expected)| {
                    actual["stock"] == expected["stock"]
                        && actual["optType"] == expected["optType"]
                        && actual["quantity"] == expected["quantity"]
                        && actual["weight"].as_f64() == expected["weight"].as_f64()
                })
            {
                return Err(UNCONFIRMED.into());
            }
            Ok(json!({"status":"observed","basket":observed}))
        }
        _ => unreachable!(),
    }
}

const UNCONFIRMED: &str = "configuration write not confirmed; read QMT state before retrying";

fn call(bridge: &Bridge, api: &str, params: Value) -> Result<Value> {
    sdk(bridge, api, params, false)
}

fn sdk(bridge: &Bridge, api: &str, params: Value, writing: bool) -> Result<Value> {
    let failed = if writing {
        UNCONFIRMED
    } else {
        "SDK read failed"
    };
    let (status, mut reply) = bridge
        .send_json("POST", "/api/call", &json!({"api":api,"params":params}))
        .map_err(|_| format!("{failed}: {api}"))?;
    if status == 200 && reply["ok"] == true {
        return reply
            .get_mut("data")
            .map(Value::take)
            .ok_or_else(|| format!("{failed}: {api} omitted data").into());
    }
    let code = reply["error"]["code"]
        .as_str()
        .filter(|code| code.len() <= 80)
        .unwrap_or("unknown");
    let outcome = if reply["error"]["outcome"] == "not_invoked" {
        "not invoked"
    } else {
        failed
    };
    Err(format!("{outcome}: bridge {api} failed (HTTP {status}: {code})").into())
}

fn write(bridge: &Bridge, api: &str, params: Value) -> Result<()> {
    sdk(bridge, api, params, true).map(|_| ())
}

fn groups(bridge: &Bridge) -> Result<Value> {
    let mut data = call(bridge, "global.get_sector_list", json!({"node":"我的"}))?;
    let pair = data
        .as_array_mut()
        .filter(|pair| pair.len() == 2)
        .ok_or("unexpected QMT personal group reply")?;
    if !pair.iter().all(|v| {
        v.as_array()
            .is_some_and(|rows| rows.iter().all(Value::is_string))
    }) {
        return Err("unexpected QMT personal group reply".into());
    }
    Ok(pair[0].take())
}

fn contains(list: &Value, name: &str) -> bool {
    list.as_array()
        .is_some_and(|items| items.iter().any(|item| item == name))
}

fn personal_group(bridge: &Bridge, name: &str) -> Result<()> {
    let groups = groups(bridge)?;
    if groups
        .as_array()
        .is_some_and(|items| items.iter().filter(|item| *item == name).count() == 1)
    {
        return Ok(());
    }
    Err("requires one exact group directly under QMT 我的; no write sent".into())
}

fn stocks(bridge: &Bridge, name: &str) -> Result<Value> {
    let rows = call(
        bridge,
        "context.get_stock_list_in_sector",
        json!({"sectorname":name}),
    )?;
    if !rows
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
    {
        return Err("unexpected QMT group members".into());
    }
    Ok(rows)
}

fn basket(bridge: &Bridge, name: &str) -> Result<Value> {
    let data = call(bridge, "global.get_basket", json!({"basketName":name}))?;
    if data.as_object().is_some_and(|object| object.is_empty()) {
        return Ok(Value::Null);
    }
    if data["name"] != name
        || !data["stocks"].as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row["stock"].is_string()
                    && row["weight"].is_number()
                    && row["quantity"].as_u64().is_some()
                    && row["optType"].as_i64().is_some()
            })
        })
    {
        return Err("unexpected QMT basket reply".into());
    }
    Ok(data)
}

fn legs<'a>(request: &'a Value, field: &str) -> Result<&'a [Value]> {
    let legs = request["legs"]
        .as_array()
        .filter(|legs| (1..=100).contains(&legs.len()))
        .ok_or("requires 1 to 100 basket legs")?;
    let mut seen = HashSet::with_capacity(legs.len());
    for leg in legs {
        let terms = leg.as_object().ok_or("basket leg must be an object")?;
        if terms.len() != 4
            || !terms.contains_key(field)
            || !matches!(leg["side"].as_str(), Some("buy" | "sell"))
            || !leg["volume"]
                .as_u64()
                .is_some_and(|v| (1..=i32::MAX as u64).contains(&v))
        {
            return Err(format!(
                "basket leg requires stock, side, positive 32-bit volume and {field}"
            )
            .into());
        }
        if !seen.insert(stock_symbol(&leg["stock"])?) {
            return Err("basket cannot repeat a stock".into());
        }
    }
    Ok(legs)
}

fn preview(request: &Value) -> Result<Value> {
    let legs = legs(request, "price")?;
    let mut plan = Vec::with_capacity(legs.len());
    for leg in legs {
        let price = limit_price(leg, "price")?;
        let notional = leg["volume"].as_f64().unwrap() * price;
        if !notional.is_finite() {
            return Err("basket leg notional is not finite".into());
        }
        plan.push((price, notional));
    }
    let bridge = Bridge::from_request(request)?;
    bridge.check_order_contract(false)?;
    let mut passed = true;
    let mut results = Vec::with_capacity(legs.len());
    for (index, (leg, (price, notional))) in legs.iter().zip(plan).enumerate() {
        let side = leg["side"].as_str().unwrap();
        let key = format!("basket-preview-{index}");
        let body = json!({"stock":leg["stock"],"volume":leg["volume"],"price":price,"prType":11,"user_order_id":key,"dry_run":true});
        let result = send_limit_order(&bridge, side, &key, &body, true);
        let mut row = json!({"stock":leg["stock"],"side":side,"volume":leg["volume"],"price":leg["price"],"notional":notional,"ok":result.is_ok()});
        if let Err(error) = result {
            passed = false;
            row["error"] = json!(error.to_string());
        }
        results.push(row);
    }
    Ok(json!({"status":"dry_run","submitted":false,"all_legs_passed":passed,"legs":results}))
}
