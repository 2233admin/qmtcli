use crate::replay::{date, integer, money, optional_rate};
use qmtcli_rs::{
    BridgeUnavailable, MAX_REQUEST_BYTES, RebalanceAccount, RebalanceBridge, RebalanceExposure,
    Result, emit, read_rebalance_account,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    sync::mpsc::{RecvTimeoutError, sync_channel},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REPORT_BYTES: usize = 4 * MAX_REQUEST_BYTES;
const BPS: u64 = 10_000;
const LOT: u64 = 100;
const SHANGHAI_OFFSET_MS: u64 = 8 * 3_600_000;
const DAY_MS: u64 = 24 * 3_600_000;
const MAX_QUOTE_AGE_MS: u64 = 30_000;
const ACCOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const MAX_ACCOUNT_AGE_MS: u64 = 15_000;
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(30);

type Targets<'a> = BTreeMap<&'a str, (u64, Option<u64>)>;

struct Tick {
    mark: u64,
    ms: u64,
}

impl Tick {
    fn fresh_at(&self, now: u64) -> bool {
        now.checked_sub(self.ms)
            .is_some_and(|age| age <= MAX_QUOTE_AGE_MS)
            && shanghai_day(self.ms) == shanghai_day(now)
    }
}

struct Job<'a> {
    portfolio: &'a str,
    day: u64,
    live_marks: bool,
    fee: u64,
    slippage: u64,
    targets: Targets<'a>,
}

#[derive(Clone, Copy, Default)]
struct Holding {
    shares: u64,
    sellable: u64,
    yesterday: Option<u64>,
}

struct Snapshot {
    account: String,
    source: &'static str,
    equity: u64,
    cash: u64,
    holdings: BTreeMap<String, Holding>,
    exposure: Option<BTreeMap<String, RebalanceExposure>>,
}

struct Leg<'a> {
    symbol: &'a str,
    weight: u64,
    mark: u64,
    quote_time: Option<u64>,
    holding: Holding,
    exposure: RebalanceExposure,
    projected: Option<u64>,
    reconciliation_constraint: Option<&'static str>,
    desired: i64,
    buy_price: u64,
    buy_cost: u64,
}

fn load(path: &Path, limit: usize) -> Result<Value> {
    let mut data = Vec::new();
    File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut data)?;
    if data.len() > limit {
        return Err("rebalance JSON exceeds byte limit".into());
    }
    Ok(serde_json::from_slice(&data)?)
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{key} must be a nonempty string").into())
}

fn symbol(s: &str) -> bool {
    s.split_once('.').is_some_and(|(code, exchange)| {
        code.len() == 6
            && code.bytes().all(|c| c.is_ascii_digit())
            && matches!(exchange, "SH" | "SZ" | "BJ")
    })
}

fn supported(s: &str) -> bool {
    symbol(s)
        && ((s.ends_with(".SH") && s.starts_with("60"))
            || (s.ends_with(".SZ") && (s.starts_with("00") || s.starts_with("30"))))
}

fn holding(shares: &Value, sellable: &Value) -> Result<Holding> {
    let shares = integer(shares, "holding shares")?;
    let sellable = integer(sellable, "sellable shares")?;
    if sellable > shares {
        return Err("sellable shares exceed total holding".into());
    }
    Ok(Holding {
        shares,
        sellable,
        yesterday: None,
    })
}

fn add_holding(map: &mut BTreeMap<String, Holding>, code: &str, row: Holding) -> Result<()> {
    if !symbol(code) || map.insert(code.to_owned(), row).is_some() {
        return Err("invalid or duplicate holding symbol".into());
    }
    Ok(())
}

fn bridge_fen(v: &Value) -> Result<u64> {
    let fen = v.as_f64().ok_or("bridge account amount is not numeric")? * 100.0;
    if !(0.0..=(1u64 << 52) as f64).contains(&fen) || (fen - fen.round()).abs() > 0.001 {
        return Err("invalid bridge account amount in CNY".into());
    }
    Ok(fen.round() as u64)
}

fn unix_ms() -> Result<u64> {
    unix_ms_at(SystemTime::now())
}

fn unix_ms_at(time: SystemTime) -> Result<u64> {
    Ok(u64::try_from(time.duration_since(UNIX_EPOCH)?.as_millis())?)
}

fn shanghai_day(ms: u64) -> u64 {
    (ms + SHANGHAI_OFFSET_MS) / DAY_MS
}

fn quote_mark(row: &Value, code: &str, now: u64) -> Result<Tick> {
    if !row.is_object() {
        return Err(format!("missing QMT tick for {code}").into());
    }
    let ms = row["time"]
        .as_u64()
        .ok_or_else(|| format!("missing or invalid QMT quote time for {code}"))?;
    if ms > now {
        return Err(format!("QMT quote time for {code} is in the future").into());
    }
    let mark = bridge_fen(&row["lastPrice"])
        .ok()
        .filter(|&price| price > 0 && u32::try_from(price).is_ok())
        .ok_or_else(|| format!("invalid QMT lastPrice for {code}"))?;
    Ok(Tick { mark, ms })
}

fn check_bridge_day(day: u64) -> Result<()> {
    // Civil date to Unix days, with a fixed UTC+08:00 for today's Shanghai business date.
    let month = (day / 100 % 100) as i64;
    let year = (day / 10000) as i64 - i64::from(month <= 2);
    let era = year / 400;
    let y = year - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let days = era * 146097 + y * 365 + y / 4 - y / 100 + (153 * m + 2) / 5 + (day % 100) as i64
        - 1
        - 719468;
    let today = shanghai_day(unix_ms()?);
    if days != today as i64 {
        return Err(
            "bridge preview requires today's Shanghai as_of; use a snapshot file for earlier dates"
                .into(),
        );
    }
    Ok(())
}

fn bridge_snapshot(account: RebalanceAccount) -> Result<Snapshot> {
    let RebalanceAccount {
        asset,
        holdings: positions,
        exposure,
    } = account;
    let mut holdings = BTreeMap::new();
    for (code, row) in positions
        .as_object()
        .ok_or("bridge holdings must be an object")?
    {
        let mut position = holding(&row["volume"], &row["can_use_volume"])?;
        position.yesterday = row["yesterday_volume"].as_u64();
        add_holding(&mut holdings, code, position)?;
    }
    let mut snapshot = checked_snapshot(
        text(&asset, "account_id")?.to_owned(),
        "bridge",
        bridge_fen(&asset["total_asset"])?,
        bridge_fen(&asset["cash"])?,
        holdings,
    )?;
    snapshot.exposure = Some(exposure);
    Ok(snapshot)
}

fn snapshot(
    job: &Value,
    base: &Path,
    day: u64,
    symbols: &[&str],
) -> Result<(Snapshot, Option<Value>)> {
    let mut holdings = BTreeMap::new();
    let (account, equity, cash) = match (job.get("snapshot"), job.get("bridge_config")) {
        (Some(_), None) => {
            let file = load(&base.join(text(job, "snapshot")?), MAX_REQUEST_BYTES)?;
            if date(&file["as_of"], "snapshot as_of")? != day {
                return Err("snapshot date must match the job as_of".into());
            }
            for row in file["positions"]
                .as_array()
                .ok_or("snapshot positions must be an array")?
            {
                add_holding(
                    &mut holdings,
                    text(row, "symbol")?,
                    holding(&row["shares"], &row["sellable_shares"])?,
                )?;
            }
            (
                text(&file, "account")?.to_owned(),
                file["equity_fen"]
                    .as_u64()
                    .ok_or("missing snapshot equity_fen")?,
                file["cash_fen"]
                    .as_u64()
                    .ok_or("missing snapshot cash_fen")?,
            )
        }
        (None, Some(_)) => {
            check_bridge_day(day)?;
            let cfg = base.join(text(job, "bridge_config")?);
            let (account, ticks) = read_rebalance_account(
                cfg.to_str().ok_or("bridge config path must be Unicode")?,
                symbols,
            )?;
            check_bridge_day(day)?;
            return Ok((bridge_snapshot(account)?, ticks));
        }
        _ => return Err("choose exactly one snapshot or bridge_config".into()),
    };
    Ok((
        checked_snapshot(account, "file", equity, cash, holdings)?,
        None,
    ))
}

fn checked_snapshot(
    account: String,
    source: &'static str,
    equity: u64,
    cash: u64,
    holdings: BTreeMap<String, Holding>,
) -> Result<Snapshot> {
    if equity == 0 || cash > equity {
        return Err("snapshot must have positive equity and cash not exceeding equity".into());
    }
    Ok(Snapshot {
        account,
        source,
        equity,
        cash,
        holdings,
        exposure: None,
    })
}

fn buy_cost(shares: u64, price: u64, fee: u64) -> Result<u64> {
    let principal = u128::from(shares) * u128::from(price);
    money(principal + (principal * u128::from(fee)).div_ceil(u128::from(BPS)))
}

fn targets(job: &Value, live_marks: bool) -> Result<Targets<'_>> {
    let entries = job["targets"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("targets must be a nonempty array")?;
    let mut targets = BTreeMap::new();
    let mut weight_sum = 0;
    for target in entries {
        let code = text(target, "symbol")?;
        if !supported(code) || targets.contains_key(code) {
            return Err(
                "expected unique Shanghai/Shenzhen main-board or ChiNext stock targets".into(),
            );
        }
        let mark = if live_marks {
            if target.get("mark_fen").is_some() {
                return Err("omit target mark_fen when using QMT tick prices".into());
            }
            None
        } else {
            let mark = integer(&target["mark_fen"], "target mark_fen")?;
            if mark == 0 {
                return Err("target marks must be positive".into());
            }
            Some(mark)
        };
        let weight = integer(&target["weight_bps"], "target weight_bps")?;
        weight_sum += weight;
        if weight_sum > BPS {
            return Err("target weights must sum to at most 10000 basis points".into());
        }
        targets.insert(code, (weight, mark));
    }
    Ok(targets)
}

fn planned_positions(
    targets: &Targets<'_>,
    snapshot: &Snapshot,
    quotes: &BTreeMap<&str, Tick>,
    fee: u64,
    slippage: u64,
) -> Result<(Vec<Value>, u64)> {
    let mut legs = Vec::with_capacity(targets.len());
    let mut total_buy_cost = 0_u128;
    for (&code, &(weight, manual_mark)) in targets {
        let (mark, quote_time) = if let Some(mark) = manual_mark {
            (mark, None)
        } else {
            let tick = quotes
                .get(code)
                .ok_or_else(|| format!("missing QMT tick for {code}"))?;
            (tick.mark, Some(tick.ms))
        };
        let holding = snapshot.holdings.get(code).copied().unwrap_or_default();
        let exposure = snapshot
            .exposure
            .as_ref()
            .and_then(|book| book.get(code))
            .copied()
            .unwrap_or_default();
        let fills_reflected = (exposure.filled_buy == 0 && exposure.filled_sell == 0)
            || holding.yesterday.is_some_and(|yesterday| {
                i128::from(yesterday) + i128::from(exposure.filled_buy)
                    - i128::from(exposure.filled_sell)
                    == i128::from(holding.shares)
            });
        let projected = holding
            .shares
            .checked_sub(exposure.pending_sell)
            .filter(|unfrozen| *unfrozen >= holding.sellable && fills_reflected)
            .and_then(|unfrozen| unfrozen.checked_add(exposure.pending_buy));
        let desired = if let Some(shares) = projected {
            let gap = i128::from(snapshot.equity) * i128::from(weight)
                - i128::from(shares) * i128::from(mark) * i128::from(BPS);
            let lots = gap / (i128::from(mark) * i128::from(BPS) * i128::from(LOT));
            i64::try_from(lots * i128::from(LOT)).map_err(|_| "target trade exceeds share range")?
        } else {
            0
        };
        let reconciliation_constraint = if projected.is_none() {
            Some("holding_fills_or_freeze_unconfirmed")
        } else if (exposure.pending_buy > 0 && (exposure.pending_sell > 0 || desired < 0))
            || (exposure.pending_sell > 0 && desired > 0)
        {
            Some("opposing_pending_orders")
        } else {
            None
        };
        let buy_price = (mark * (BPS + slippage)).div_ceil(BPS);
        let need = if reconciliation_constraint.is_none() {
            buy_cost(desired.max(0) as u64, buy_price, fee)?
        } else {
            0
        };
        total_buy_cost += u128::from(need);
        legs.push(Leg {
            symbol: code,
            weight,
            mark,
            quote_time,
            holding,
            exposure,
            projected,
            reconciliation_constraint,
            desired,
            buy_price,
            buy_cost: need,
        });
    }
    let mut reserved = 0;
    let mut positions = Vec::with_capacity(legs.len());
    for leg in legs {
        let (delta, constraint, cost) = if let Some(constraint) = leg.reconciliation_constraint {
            (0, Some(constraint), 0)
        } else if leg.desired < 0 {
            let shares = leg
                .desired
                .unsigned_abs()
                .min(leg.holding.sellable / LOT * LOT);
            (
                -(shares as i64),
                (shares != leg.desired.unsigned_abs()).then_some("sellable_shares"),
                0,
            )
        } else if total_buy_cost > u128::from(snapshot.cash) && leg.desired > 0 {
            let budget = u128::from(leg.buy_cost) * u128::from(snapshot.cash) / total_buy_cost;
            let shares = (budget * u128::from(BPS)
                / (u128::from(leg.buy_price) * u128::from(BPS + fee)))
                as u64;
            let shares = shares.min(leg.desired as u64) / LOT * LOT;
            (
                shares as i64,
                (shares != leg.desired as u64).then_some("available_cash"),
                buy_cost(shares, leg.buy_price, fee)?,
            )
        } else {
            (leg.desired, None, leg.buy_cost)
        };
        reserved += cost;
        let planned = leg
            .projected
            .unwrap_or(leg.holding.shares)
            .checked_add_signed(delta)
            .ok_or("planned holding out of range")?;
        let equity = u128::from(snapshot.equity);
        let weight_bps =
            (u128::from(planned) * u128::from(leg.mark) * u128::from(BPS) + equity / 2) / equity;
        let weight_gap = i64::try_from(weight_bps)? - leg.weight as i64;
        let mut row = json!({
            "symbol":leg.symbol, "target_weight_bps":leg.weight, "mark_fen":leg.mark,
            "observed_shares":leg.holding.shares, "sellable_shares":leg.holding.sellable,
            "desired_delta_shares":leg.projected.map(|_| leg.desired),
            "planned_delta_shares":delta, "planned_shares":planned,
            "planned_weight_gap_bps":weight_gap,
            "unplanned_delta_shares":leg.projected.map(|_| leg.desired - delta),
            "constraint":constraint, "buy_reserved_fen":cost,
        });
        if snapshot.exposure.is_some() {
            row["pending_buy_shares"] = json!(leg.exposure.pending_buy);
            row["pending_sell_shares"] = json!(leg.exposure.pending_sell);
            row["filled_buy_shares"] = json!(leg.exposure.filled_buy);
            row["filled_sell_shares"] = json!(leg.exposure.filled_sell);
            row["projected_shares"] = json!(leg.projected);
        }
        if let Some(time) = leg.quote_time {
            row["quote_time_unix_ms"] = json!(time);
        }
        positions.push(row);
    }
    Ok((positions, reserved))
}

fn report_day(path: &Path) -> Option<u64> {
    let name = path.file_stem()?.to_str()?;
    if path.extension()? != "json" || name.len() != 8 || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    name.parse().ok()
}

fn prior_reports(dir: &Path, day: u64) -> Result<(Option<u64>, bool)> {
    let mut previous = None;
    let mut same_day = false;
    for entry in fs::read_dir(dir)? {
        if let Some(found) = report_day(&entry?.path()) {
            if found > day {
                return Err("refusing to add a run before a newer saved report".into());
            }
            if found == day {
                same_day = true;
            } else {
                previous = Some(previous.map_or(found, |old: u64| old.max(found)));
            }
        }
    }
    Ok((previous, same_day))
}

fn comparison(snapshot: &Snapshot, prior: &Value) -> Result<Vec<Value>> {
    let positions = prior["positions"]
        .as_array()
        .ok_or("previous report has no positions")?;
    positions.iter().map(|leg| {
        let code = text(leg, "symbol")?;
        let current = snapshot.holdings.get(code).copied().unwrap_or_default().shares;
        let before = integer(&leg["observed_shares"], "previous observed_shares")?;
        let planned = leg["planned_shares"].as_u64().ok_or("invalid previous planned shares")?;
        Ok(json!({"symbol":code, "previous_observed_shares":before,
            "previous_planned_shares":planned, "observed_shares":current,
            "observed_change_shares":current as i64 - before as i64,
            "gap_to_previous_plan_shares":i64::try_from(i128::from(planned) - i128::from(current))?,
        }))
    }).collect()
}

fn publish(dir: &Path, day: u64, value: &Value) -> Result<()> {
    let next = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let temporary = dir.join(format!(".{day}.{}.{next}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        if file.metadata()?.len() > REPORT_BYTES as u64 {
            return Err("rebalance report exceeds byte limit".into());
        }
        file.sync_all()?;
        drop(file);
        fs::hard_link(&temporary, dir.join(format!("{day}.json")))?;
        Ok(())
    })();
    let _ = fs::remove_file(temporary);
    result
}

fn parse_job(job: &Value) -> Result<Job<'_>> {
    let fields = job.as_object().ok_or("rebalance job must be an object")?;
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "portfolio"
                | "as_of"
                | "snapshot"
                | "bridge_config"
                | "targets"
                | "fee_bps"
                | "slippage_bps"
                | "mark_source"
        )
    }) {
        return Err("unsupported rebalance job field; only preview is supported".into());
    }
    let live_marks = match job.get("mark_source") {
        None => false,
        Some(source)
            if source == "qmt-tick"
                && job.get("bridge_config").is_some()
                && job.get("snapshot").is_none() =>
        {
            true
        }
        _ => {
            return Err(
                "mark_source must be qmt-tick and requires bridge_config instead of snapshot"
                    .into(),
            );
        }
    };
    Ok(Job {
        portfolio: text(job, "portfolio")?,
        day: date(&job["as_of"], "as_of")?,
        live_marks,
        fee: optional_rate(job, "fee_bps", BPS)?,
        slippage: optional_rate(job, "slippage_bps", BPS - 1)?,
        targets: targets(job, live_marks)?,
    })
}

impl Job<'_> {
    fn preview(&self, snapshot: &Snapshot, quotes: &BTreeMap<&str, Tick>) -> Result<Value> {
        let (positions, reserved) =
            planned_positions(&self.targets, snapshot, quotes, self.fee, self.slippage)?;
        Ok(
            json!({"schema":1, "portfolio":self.portfolio, "account":snapshot.account,
                "source":snapshot.source, "as_of":self.day, "mode":"preview", "submitted":false,
                "equity_fen":snapshot.equity, "available_cash_fen":snapshot.cash, "buy_reserved_fen":reserved,
                "fee_bps":self.fee, "slippage_bps":self.slippage, "positions":positions,
            }),
        )
    }
}

pub(super) fn run(job_path: &Path, state: &Path) -> Result<Value> {
    let input = load(job_path, MAX_REQUEST_BYTES)?;
    let job = parse_job(&input)?;
    let day = job.day;
    let base = job_path
        .parent()
        .ok_or("job file needs a parent directory")?;
    let symbols = if job.live_marks {
        job.targets.keys().copied().collect()
    } else {
        Vec::new()
    };
    let (snapshot, quotes) = snapshot(&input, base, day, &symbols)?;
    let mut marks = BTreeMap::new();
    if let Some(quotes) = quotes {
        let now = unix_ms()?;
        for &code in &symbols {
            let tick = quote_mark(&quotes["ticks"][code], code, now)?;
            if !tick.fresh_at(now) {
                return Err(format!("stale QMT tick for {code}").into());
            }
            marks.insert(code, tick);
        }
    }
    let mut data = job.preview(&snapshot, &marks)?;
    fs::create_dir_all(state)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".lock"))?;
    lock.lock()?;
    let (prior_day, existing) = prior_reports(state, day)?;
    let mut delta = Vec::new();
    if let Some(prior_day) = prior_day {
        let prior = load(&state.join(format!("{prior_day}.json")), REPORT_BYTES)?;
        if prior["schema"] != 1
            || prior["mode"] != "preview"
            || prior["as_of"] != prior_day
            || prior["portfolio"] != job.portfolio
            || prior["account"] != snapshot.account
            || prior["source"] != snapshot.source
        {
            return Err(
                "previous report does not match this portfolio, account or snapshot source".into(),
            );
        }
        delta = comparison(&snapshot, &prior)?;
    }
    data["previous_as_of"] = json!(prior_day);
    if job.live_marks {
        data["mark_source"] = json!("qmt-tick");
    }
    data["comparison"] = Value::Array(delta);
    data["observed_holdings"] = Value::Array(snapshot.holdings.into_iter().map(|(symbol, row)| {
        json!({"symbol":symbol, "shares":row.shares, "sellable_shares":row.sellable})
    }).collect());
    if existing {
        let current = load(&state.join(format!("{day}.json")), REPORT_BYTES)?;
        if current != data {
            return Err("a different report already exists for this date; saved reports are never overwritten".into());
        }
    } else {
        publish(state, day, &data)?;
    }
    Ok(json!({"ok":true,"data":data}))
}

struct AccountObservation {
    snapshot: Snapshot,
    observed_at: u64,
    valid_until: u64,
}

fn observe_account(bridge: &RebalanceBridge) -> Result<AccountObservation> {
    let started_at = unix_ms()?;
    let account = bridge.account()?;
    let observed_at = unix_ms()?;
    let valid_until = started_at + MAX_ACCOUNT_AGE_MS;
    if observed_at < started_at || observed_at > valid_until {
        return Err("QMT account refresh did not complete within its freshness window".into());
    }
    Ok(AccountObservation {
        snapshot: bridge_snapshot(account)?,
        observed_at,
        valid_until,
    })
}

fn announce_retry(
    out: &mut impl Write,
    scope: &str,
    error: &BridgeUnavailable,
    delay: &mut Duration,
) -> Result<Duration> {
    let wait = *delay;
    emit(
        out,
        &json!({
            "ok":false, "retrying":true, "scope":scope,
            "error":error.to_string(), "retry_in_ms":wait.as_millis() as u64,
        }),
    )?;
    *delay = (*delay * 2).min(MAX_RETRY);
    Ok(wait)
}

pub(super) fn watch(job_path: &Path, out: &mut impl Write) -> Result<()> {
    let input = load(job_path, MAX_REQUEST_BYTES)?;
    let job = parse_job(&input)?;
    if !job.live_marks {
        return Err("rebalance-watch requires bridge_config and mark_source qmt-tick".into());
    }
    let base = job_path
        .parent()
        .ok_or("job file needs a parent directory")?;
    let cfg = base.join(text(&input, "bridge_config")?);
    let symbols: Vec<_> = job.targets.keys().copied().collect();
    let bridge = RebalanceBridge::new(cfg.to_str().ok_or("bridge config path must be Unicode")?)?;
    let mut connection_retry = FIRST_RETRY;
    loop {
        check_bridge_day(job.day)?;
        match watch_connection(&job, &bridge, &symbols, out, &mut connection_retry) {
            Err(error) => {
                let Some(temporary) = error.downcast_ref::<BridgeUnavailable>() else {
                    return Err(error);
                };
                thread::sleep(announce_retry(
                    out,
                    "connection",
                    temporary,
                    &mut connection_retry,
                )?);
            }
            Ok(()) => return Ok(()),
        }
    }
}

fn watch_connection(
    job: &Job<'_>,
    bridge: &RebalanceBridge,
    symbols: &[&str],
    out: &mut impl Write,
    connection_retry: &mut Duration,
) -> Result<()> {
    let initial = observe_account(bridge)?;
    let session_day = shanghai_day(initial.observed_at);
    let mut account = Some(initial);
    let mut refresh_at = Instant::now() + ACCOUNT_REFRESH_INTERVAL;
    let mut account_retry = FIRST_RETRY;
    let mut stream = bridge.subscribe(symbols)?;
    check_bridge_day(job.day)?;
    let (send, quotes) = sync_channel(1);
    // The CLI process owns this reader and closes its socket on exit.
    let _reader = thread::Builder::new()
        .name("qmt-quote-reader".into())
        .spawn(move || {
            loop {
                match stream.next_quotes() {
                    Ok(batch) => {
                        if send.send(Ok(batch)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        drop(stream);
                        let _ = send.send(Err(error));
                        break;
                    }
                }
            }
        })?;
    let mut marks: BTreeMap<&str, Tick> = BTreeMap::new();
    loop {
        let due_in = refresh_at.saturating_duration_since(Instant::now());
        let batch = match quotes.recv_timeout(due_in) {
            Ok(batch) => Some(batch?),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Err("QMT quote reader stopped".into()),
        };
        let mut now = unix_ms()?;
        if shanghai_day(now) != session_day {
            return Err("QMT watch date rolled over; start again with today's as_of".into());
        }
        let mut updated = false;
        if Instant::now() >= refresh_at {
            match observe_account(bridge) {
                Ok(latest) => {
                    account = Some(latest);
                    refresh_at = Instant::now() + ACCOUNT_REFRESH_INTERVAL;
                    account_retry = FIRST_RETRY;
                    updated = true;
                }
                Err(error) => {
                    let Some(temporary) = error.downcast_ref::<BridgeUnavailable>() else {
                        return Err(error);
                    };
                    account = None;
                    let delay = announce_retry(out, "account", temporary, &mut account_retry)?;
                    refresh_at = Instant::now() + delay;
                }
            }
            now = unix_ms()?;
            if shanghai_day(now) != session_day {
                return Err("QMT watch date rolled over; start again with today's as_of".into());
            }
        }
        if account
            .as_ref()
            .is_some_and(|value| now < value.observed_at || now > value.valid_until)
        {
            return Err("QMT account observation expired; restart the watch".into());
        }
        if let Some(Value::Object(batch)) = batch {
            for (symbol, row) in batch {
                let Some((&code, _)) = job.targets.get_key_value(symbol.as_str()) else {
                    continue;
                };
                let tick = quote_mark(&row, code, now)?;
                if tick.fresh_at(now) && marks.get(code).is_none_or(|old| tick.ms > old.ms) {
                    marks.insert(code, tick);
                    updated = true;
                }
            }
        }
        let Some(account) = &account else { continue };
        if updated && marks.len() == symbols.len() && marks.values().all(|tick| tick.fresh_at(now))
        {
            let oldest = marks
                .values()
                .map(|tick| tick.ms)
                .min()
                .ok_or("QMT quote batch is empty")?;
            let mut data = job.preview(&account.snapshot, &marks)?;
            data["mark_source"] = json!("qmt-stream");
            let quote_valid_until = (oldest + MAX_QUOTE_AGE_MS)
                .min((session_day + 1) * DAY_MS - SHANGHAI_OFFSET_MS - 1);
            data["account_observed_at_unix_ms"] = json!(account.observed_at);
            data["account_valid_until_unix_ms"] = json!(account.valid_until);
            data["quote_valid_until_unix_ms"] = json!(quote_valid_until);
            data["valid_until_unix_ms"] = json!(quote_valid_until.min(account.valid_until));
            emit(out, &json!({"ok":true,"data":data}))?;
            *connection_retry = FIRST_RETRY;
        }
    }
}
