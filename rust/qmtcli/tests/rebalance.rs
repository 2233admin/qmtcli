use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "qmt-rebalance-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn put(&self, name: &str, value: Value) {
        fs::write(self.0.join(name), value.to_string()).unwrap();
    }
    fn run(&self) -> (bool, Value) {
        let output = Command::new(env!("CARGO_BIN_EXE_qmtcli-rs"))
            .arg("rebalance")
            .arg(self.0.join("job.json"))
            .arg(self.0.join("state"))
            .output()
            .unwrap();
        (
            output.status.success(),
            serde_json::from_slice(&output.stdout).unwrap(),
        )
    }
    fn report(&self, day: u64) -> PathBuf {
        self.0.join("state").join(format!("{day}.json"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn job(day: u64) -> Value {
    json!({"portfolio":"paper-portfolio","as_of":day,"snapshot":"snapshot.json","fee_bps":10,
        "targets":[{"symbol":"600000.SH","weight_bps":0,"mark_fen":1000},
                   {"symbol":"000001.SZ","weight_bps":5000,"mark_fen":1000}]})
}
fn snapshot(day: u64, shares: u64, sellable: u64, cash: u64) -> Value {
    json!({"account":"fixture-account","as_of":day,"equity_fen":1000000,"cash_fen":cash,
        "positions":[{"symbol":"600000.SH","shares":shares,"sellable_shares":sellable},
                     {"symbol":"600009.SH","shares":100,"sellable_shares":100}]})
}
fn leg<'a>(object: &'a Value, field: &str, symbol: &str) -> &'a Value {
    object[field]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["symbol"] == symbol)
        .unwrap()
}

#[test]
fn next_day_uses_observed_holdings_and_never_funds_buys_with_planned_sales() {
    let f = Fixture::new();
    let d1 = 20261125;
    f.put("job.json", job(d1));
    f.put("snapshot.json", snapshot(d1, 300, 100, 0));
    let (ok, result) = f.run();
    assert!(ok, "{result}");
    let first = &result["data"];
    assert_eq!(
        leg(first, "positions", "600000.SH")["planned_delta_shares"],
        -100
    );
    assert_eq!(
        leg(first, "positions", "000001.SZ")["planned_delta_shares"],
        0
    );
    assert!(
        first["positions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["symbol"] != "600009.SH")
    );
    assert_eq!(first["buy_reserved_fen"], 0);
    let saved = fs::read(f.report(d1)).unwrap();
    assert!(f.run().0);
    assert_eq!(fs::read(f.report(d1)).unwrap(), saved);
    f.put("snapshot.json", snapshot(d1, 200, 100, 0));
    assert!(!f.run().0);
    assert_eq!(fs::read(f.report(d1)).unwrap(), saved);

    let d2 = 20261126;
    f.put("job.json", job(d2));
    f.put("snapshot.json", snapshot(d2, 250, 200, 200_200));
    let (ok, result) = f.run();
    assert!(ok, "{result}");
    let next = &result["data"];
    assert_eq!(next["previous_as_of"], d1);
    let compare = leg(next, "comparison", "600000.SH");
    assert_eq!(compare["observed_change_shares"], -50);
    assert_eq!(compare["gap_to_previous_plan_shares"], -50);
    assert_eq!(
        leg(next, "positions", "600000.SH")["planned_delta_shares"],
        -200
    );
    assert_eq!(
        leg(next, "positions", "000001.SZ")["planned_delta_shares"],
        200
    );
    assert_eq!(next["buy_reserved_fen"], 200_200);
}

#[test]
fn bad_snapshot_does_not_create_a_report() {
    let f = Fixture::new();
    let d = 20261125;
    f.put("job.json", job(d));
    f.put("snapshot.json", snapshot(d, 300, 301, 0));
    assert!(!f.run().0);
    assert!(!f.report(d).exists());
}

#[test]
fn cash_is_shared_proportionally_and_saved_state_cannot_cross_accounts() {
    let f = Fixture::new();
    let d = 20261125;
    let mut j = job(d);
    j["fee_bps"] = json!(0);
    j["targets"] = json!([
        {"symbol":"600000.SH","weight_bps":6000,"mark_fen":1000},
        {"symbol":"000001.SZ","weight_bps":3000,"mark_fen":1000}
    ]);
    f.put("job.json", j.clone());
    let mut s = snapshot(d, 0, 0, 600_000);
    f.put("snapshot.json", s.clone());
    let (ok, result) = f.run();
    assert!(ok, "{result}");
    let report = &result["data"];
    assert_eq!(
        leg(report, "positions", "600000.SH")["planned_delta_shares"],
        400
    );
    assert_eq!(
        leg(report, "positions", "000001.SZ")["planned_delta_shares"],
        200
    );
    assert_eq!(report["buy_reserved_fen"], 600_000);

    j["as_of"] = json!(d + 1);
    s["as_of"] = json!(d + 1);
    s["account"] = json!("different-account");
    f.put("job.json", j);
    f.put("snapshot.json", s);
    let (ok, error) = f.run();
    assert!(!ok);
    assert!(error["error"].as_str().unwrap().contains("account"));
    assert!(!f.report(d + 1).exists());
}
