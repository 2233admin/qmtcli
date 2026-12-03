use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

fn replay(input: Value) -> (Output, Value) {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
        .arg("replay")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(cli.stdin.take().unwrap(), "{input}").unwrap();
    let output = cli.wait_with_output().unwrap();
    let response = serde_json::from_slice(&output.stdout).unwrap();
    (output, response)
}

fn session() -> Value {
    json!({
        "symbol": "600000.SH", "date": 20261124, "profile_date": 20261123,
        "quantity": 1000, "lot": 100, "max_participation_bps": 2500, "pov_bps": 1000,
        "bars": [[571,1000,2000], [572,1100,400], [573,900,6000]],
        "profile": [[571,100], [572,700], [573,200]],
    })
}

#[test]
fn each_schedule_respects_observed_liquidity_without_forcing_completion() {
    let (output, response) = replay(session());
    assert!(output.status.success(), "{response}");
    let data = &response["data"];
    for (mode, scheduled, fills, remaining, notional) in [
        ("TWAP", [300, 600, 1000], [300, 100, 600], 0, 950_000),
        ("VWAP", [100, 800, 1000], [100, 100, 800], 0, 930_000),
        ("POV", [0, 200, 200], [0, 100, 100], 800, 200_000),
    ] {
        let result = &data[mode];
        let steps = result["steps"].as_array().unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|s| s["target_shares"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            scheduled,
            "{mode}"
        );
        assert_eq!(
            steps
                .iter()
                .map(|s| s["filled_shares"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            fills,
            "{mode}"
        );
        assert_eq!(result["remaining_shares"], remaining, "{mode}");
        assert_eq!(result["notional_fen"], notional, "{mode}");
    }

    let mut later_volume = session();
    later_volume["bars"][1][2] = json!(6000);
    let (output, changed) = replay(later_volume);
    assert!(output.status.success(), "{changed}");
    assert_eq!(data["POV"]["steps"][0], changed["data"]["POV"]["steps"][0]);
    assert_eq!(changed["data"]["POV"]["steps"][1]["target_shares"], 200);
    assert_eq!(changed["data"]["POV"]["steps"][2]["target_shares"], 800);
}

#[test]
fn rejects_same_day_profile_and_missing_bars_or_profile_slots() {
    for (field, replacement) in [
        ("profile_date", json!(20261124)),
        ("bars", json!([[571, 1000, 2000], [573, 900, 6000]])),
        ("profile", json!([[571, 100], [572, 700], [574, 200]])),
    ] {
        let mut input = session();
        input[field] = replacement;
        let (output, response) = replay(input);
        assert!(!output.status.success(), "{field}: {response}");
        assert_eq!(response["ok"], false, "{field}: {response}");
    }
}

fn evaluated(side: &str) -> Value {
    json!({
        "symbol": "600000.SH", "date": 20261124, "profile_date": 20261123,
        "quantity": 1000, "lot": 100, "max_participation_bps": 2500, "pov_bps": 1000,
        "side": side, "fee_bps": 100, "slippage_bps": 100,
        "bars": [[571,1000,2000,1980000]], "profile": [[571,100]],
    })
}

#[test]
fn batch_scores_both_sides_without_hiding_missing_shares() {
    let mut sell = evaluated("sell");
    sell["date"] = json!(20261125);
    let (output, response) = replay(json!({"cases":[evaluated("buy"),sell]}));
    assert!(output.status.success(), "{response}");
    let cases = response["data"]["cases"].as_array().unwrap();
    for (case, notional, fee, arrival_cost, vwap_cost) in [
        (&cases[0], 505000, 5050, 201.0, 304.0404),
        (&cases[1], 495000, 4950, 199.0, 100.0),
    ] {
        assert_eq!(case["market_vwap_fen"], 990.0);
        let twap = &case["TWAP"];
        assert_eq!(twap["remaining_shares"], 500);
        assert_eq!(twap["notional_fen"], notional);
        assert_eq!(twap["fee_fen"], fee);
        assert_eq!(twap["completion_bps"], 5000);
        assert!((twap["arrival_cost_bps"].as_f64().unwrap() - arrival_cost).abs() < 0.0001);
        assert!((twap["market_vwap_cost_bps"].as_f64().unwrap() - vwap_cost).abs() < 0.0001);
        assert!(case["POV"]["arrival_cost_bps"].is_null());
    }
}

#[test]
fn liquid_but_untradeable_bar_cannot_fill() {
    let mut input = evaluated("buy");
    input["blocked_minutes"] = json!([571]);
    let (output, response) = replay(input);
    assert!(output.status.success(), "{response}");
    assert_eq!(response["data"]["TWAP"]["remaining_shares"], 1000);
    assert!(response["data"]["TWAP"]["arrival_cost_bps"].is_null());
    assert_eq!(response["data"]["market_vwap_fen"], 990.0);
}

#[test]
fn basket_rounds_toward_current_position_and_does_not_spend_unfilled_sales() {
    let mut a = evaluated("buy");
    a["blocked_minutes"] = json!([571]);
    let mut b = evaluated("sell");
    b["symbol"] = json!("000001.SZ");
    let input = json!({"basket":{
        "cash_fen":200000,
        "positions":[
            {"shares":100, "target_weight_bps":0, "case":a},
            {"shares":0, "target_weight_bps":5000, "case":b}
        ]
    }});
    let (output, response) = replay(input.clone());
    assert!(output.status.success(), "{response}");
    let data = &response["data"];
    let items = data["positions"].as_array().unwrap();
    assert_eq!(items[0]["planned_delta_shares"], -100);
    assert_eq!(items[0]["replay"]["side"], "sell");
    assert_eq!(items[0]["replay"]["TWAP"]["remaining_shares"], 100);
    assert_eq!(items[1]["planned_delta_shares"], 100);
    assert_eq!(items[1]["replay"]["side"], "buy");
    assert_eq!(items[1]["replay"]["TWAP"]["filled_shares"], 100);
    assert!((items[1]["planned_weight_gap_bps"].as_f64().unwrap() + 1666.666667).abs() < 0.0001);
    assert_eq!(data["TWAP"]["cash_without_sale_proceeds_fen"], 97990);

    let mut no_cash = input;
    no_cash["basket"]["cash_fen"] = json!(0);
    no_cash["basket"]["positions"][1]["target_weight_bps"] = json!(10000);
    let (output, response) = replay(no_cash);
    assert!(!output.status.success(), "{response}");
}

#[test]
fn basket_buy_stops_at_reserved_cash_when_the_price_rises() {
    let (output, response) = replay(json!({"basket":{
        "cash_fen":300000,
        "positions":[{"shares":0,"target_weight_bps":10000,"case":{
            "symbol":"600000.SH","date":20261124,"profile_date":20261123,
            "lot":100,"max_participation_bps":2500,"pov_bps":1000,
            "bars":[[571,1000,0,0],[572,1200,2000,2400000]],
            "profile":[[571,100],[572,100]]
        }}]
    }}));
    assert!(output.status.success(), "{response}");
    let data = &response["data"];
    let position = &data["positions"][0];
    assert_eq!(position["planned_delta_shares"], 300);
    assert_eq!(position["replay"]["TWAP"]["remaining_shares"], 100);
    assert_eq!(position["projected"]["TWAP"]["shares"], 200);
    assert_eq!(data["TWAP"]["cash_after_fen"], 60_000);
}

#[test]
fn vwap_uses_total_turnover_and_volume_even_for_blocked_minutes() {
    let mut input = evaluated("buy");
    input["slippage_bps"] = json!(0);
    input["fee_bps"] = json!(0);
    input["bars"] = json!([
        [571, 1000, 5000000, 5000000000_u64],
        [572, 2000, 10000000, 20000000000_u64]
    ]);
    input["profile"] = json!([[571, 100], [572, 100]]);
    input["blocked_minutes"] = json!([571]);
    let (output, response) = replay(input);
    assert!(output.status.success(), "{response}");
    let data = &response["data"];
    assert!((data["market_vwap_fen"].as_f64().unwrap() - 1666.666667).abs() < 0.0001);
    assert_eq!(data["TWAP"]["filled_shares"], 1000);
    assert!((data["TWAP"]["market_vwap_cost_bps"].as_f64().unwrap() - 2000.0).abs() < 0.0001);
}
