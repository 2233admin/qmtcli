mod basket;

use qmtcli_rs::{MAX_REQUEST_BYTES, Result};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read},
};

const BPS: u64 = 10_000;
const MODES: [&str; 3] = ["TWAP", "VWAP", "POV"];

#[derive(Clone, Copy)]
enum Side {
    Buy,
    Sell,
}

impl Side {
    fn parse(input: &Value) -> Result<Self> {
        match input.get("side") {
            None => Ok(Self::Buy),
            Some(v) if v == "buy" => Ok(Self::Buy),
            Some(v) if v == "sell" => Ok(Self::Sell),
            _ => Err("side must be buy or sell".into()),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }

    fn cost_bps(self, run: &Run, turnover: u128, volume: u64) -> Option<f64> {
        let base = (turnover * u128::from(run.filled)) as i128;
        (base != 0 && volume != 0).then(|| {
            let volume = u128::from(volume);
            let difference = match self {
                Self::Buy => ((run.notional + run.fee) * volume) as i128 - base,
                Self::Sell => base - ((run.notional - run.fee) * volume) as i128,
            };
            difference as f64 / base as f64 * BPS as f64
        })
    }
}

struct Bar {
    end_minute: u64,
    open_fen: u64,
    volume: u64,
    turnover: Option<u64>,
    profile_volume: u64,
    blocked: bool,
}

struct Session<'a> {
    symbol: &'a str,
    date: u64,
    profile_date: u64,
    lot: u64,
    max_bps: u64,
    pov_bps: u64,
    fee_bps: u64,
    slippage_bps: u64,
    bars: Vec<Bar>,
}

struct Run {
    filled: u64,
    notional: u128,
    fee: u128,
    steps: Vec<Value>,
}

impl Run {
    fn new(bars: usize) -> Self {
        Self {
            filled: 0,
            notional: 0,
            fee: 0,
            steps: Vec::with_capacity(bars),
        }
    }
}

pub(super) fn money(n: u128) -> Result<u64> {
    u64::try_from(n).map_err(|_| "monetary result exceeds unsigned 64-bit fen range".into())
}

pub(super) fn integer(value: &Value, field: &str) -> Result<u64> {
    value
        .as_u64()
        .filter(|&n| u32::try_from(n).is_ok())
        .ok_or_else(|| format!("{field} must be an unsigned 32-bit integer").into())
}

pub(super) fn optional_rate(input: &Value, field: &str, max: u64) -> Result<u64> {
    let value = input
        .get(field)
        .map(|v| integer(v, field))
        .transpose()?
        .unwrap_or(0);
    if value > max {
        return Err(format!("{field} must not exceed {max} basis points").into());
    }
    Ok(value)
}

pub(super) fn date(value: &Value, field: &str) -> Result<u64> {
    let n = integer(value, field)?;
    let (year, month, day) = (n / 10_000, n / 100 % 100, n % 100);
    let days = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    if !(1900..=9999).contains(&year) || day == 0 || day > days {
        return Err(format!("{field} must be a valid YYYYMMDD date").into());
    }
    Ok(n)
}

fn bars(input: &Value) -> Result<Vec<Bar>> {
    let rows = input["bars"].as_array().ok_or("bars must be an array")?;
    let profile = input["profile"]
        .as_array()
        .ok_or("profile must be an array")?;
    if !(1..=240).contains(&rows.len()) || profile.len() != rows.len() {
        return Err("expected 1–240 bars and the same number of profile slots".into());
    }
    let mut bars = Vec::with_capacity(rows.len());
    for (row, slot) in rows.iter().zip(profile) {
        let Some([profile_minute, profile_volume]) = slot.as_array().map(Vec::as_slice) else {
            return Err("expected profile row [end_minute, volume_shares]".into());
        };
        let (minute, open, volume, turnover) = match row.as_array().map(Vec::as_slice) {
            Some([minute, open, volume]) => (minute, open, volume, None),
            Some([minute, open, volume, turnover]) => (
                minute,
                open,
                volume,
                Some(
                    turnover
                        .as_u64()
                        .ok_or("turnover_fen must be an unsigned integer")?,
                ),
            ),
            _ => {
                return Err(
                    "expected bar [end_minute, open_fen, volume_shares, optional_turnover_fen]"
                        .into(),
                );
            }
        };
        let minute = integer(minute, "end_minute")?;
        if !matches!(minute, 571..=690 | 781..=900)
            || bars.last().is_some_and(|b: &Bar| {
                minute != b.end_minute + 1 && (b.end_minute, minute) != (690, 781)
            })
        {
            return Err("bar minutes must be consecutive within the Shanghai/Shenzhen session, excluding lunch".into());
        }
        if integer(profile_minute, "profile minute")? != minute {
            return Err("profile minutes must match the replay bars".into());
        }
        let open_fen = integer(open, "open_fen")?;
        let volume = integer(volume, "volume_shares")?;
        if open_fen == 0 && volume != 0 {
            return Err("a bar with traded volume requires a positive open_fen".into());
        }
        if turnover.is_some_and(|amount| (amount == 0) != (volume == 0)) {
            return Err("turnover_fen and volume_shares must be zero together".into());
        }
        bars.push(Bar {
            end_minute: minute,
            open_fen,
            volume,
            turnover,
            profile_volume: integer(profile_volume, "profile volume_shares")?,
            blocked: false,
        });
    }
    if let Some(minutes) = input.get("blocked_minutes") {
        for minute in minutes
            .as_array()
            .ok_or("blocked_minutes must be an array")?
        {
            let minute = integer(minute, "blocked minute")?;
            let bar = bars
                .binary_search_by_key(&minute, |bar| bar.end_minute)
                .map_err(|_| "blocked minute must be inside the replay window")?;
            bars[bar].blocked = true;
        }
    }
    Ok(bars)
}

impl<'a> Session<'a> {
    fn parse(input: &'a Value) -> Result<Self> {
        let symbol = input["symbol"].as_str().filter(|s| matches!(s.as_bytes(),
            [a, b, c, d, e, f, b'.', b'S', b'H' | b'Z'] if [a,b,c,d,e,f].into_iter().all(u8::is_ascii_digit)
        )).ok_or("symbol must have six digits and a .SH or .SZ suffix")?;
        let session_date = date(&input["date"], "date")?;
        let profile_date = date(&input["profile_date"], "profile_date")?;
        if profile_date >= session_date {
            return Err("profile_date must be before the replay date".into());
        }
        let lot = integer(&input["lot"], "lot")?;
        let max_bps = integer(&input["max_participation_bps"], "max_participation_bps")?;
        let pov_bps = integer(&input["pov_bps"], "pov_bps")?;
        if lot == 0 || !(1..=BPS).contains(&max_bps) || !(1..=BPS).contains(&pov_bps) {
            return Err(
                "lot must be positive and participation rates must be 1–10000 basis points".into(),
            );
        }
        Ok(Self {
            symbol,
            date: session_date,
            profile_date,
            lot,
            max_bps,
            pov_bps,
            fee_bps: optional_rate(input, "fee_bps", BPS)?,
            slippage_bps: optional_rate(input, "slippage_bps", BPS - 1)?,
            bars: bars(input)?,
        })
    }

    fn trade_price(&self, side: Side, open_fen: u64) -> u64 {
        match side {
            Side::Buy => (open_fen * (BPS + self.slippage_bps)).div_ceil(BPS),
            Side::Sell => (open_fen * (BPS - self.slippage_bps) / BPS).max(1),
        }
    }

    fn fee(&self, notional: u128) -> u128 {
        (notional * u128::from(self.fee_bps)).div_ceil(u128::from(BPS))
    }

    fn evaluate(
        &self,
        quantity: u64,
        side: Side,
        buy_budget: Option<u64>,
    ) -> Result<(Value, [Run; 3])> {
        if quantity == 0 || !quantity.is_multiple_of(self.lot) {
            return Err("quantity must be a positive multiple of lot".into());
        }
        let profile_total = self.bars.iter().map(|bar| bar.profile_volume).sum::<u64>();
        if profile_total == 0 {
            return Err("the earlier profile must contain traded volume".into());
        }
        let mut runs = std::array::from_fn(|_| Run::new(self.bars.len()));
        let (mut profiled, mut observed) = (0, 0);
        let mut turnover = Some(0_u128);
        for (i, bar) in self.bars.iter().enumerate() {
            profiled += bar.profile_volume;
            // This bar's volume caps simulated fills afterward; demand uses only the closed bars.
            let cap = if bar.blocked {
                0
            } else {
                bar.volume * self.max_bps / BPS
            };
            let targets = [
                quantity * (i + 1) as u64 / self.bars.len() as u64,
                (u128::from(quantity) * u128::from(profiled) / u128::from(profile_total)) as u64,
                quantity.min(observed * self.pov_bps / BPS),
            ];
            let price = self.trade_price(side, bar.open_fen);
            for (run, target) in runs.iter_mut().zip(targets) {
                let target = target / self.lot * self.lot;
                let requested = target - run.filled;
                let mut filled = requested.min(cap);
                if let Some(budget) = buy_budget.filter(|_| filled != 0) {
                    let left = u128::from(budget) - run.notional - run.fee;
                    let affordable = left * u128::from(BPS)
                        / (u128::from(price) * u128::from(BPS + self.fee_bps));
                    filled = u128::from(filled).min(affordable) as u64;
                }
                filled = filled / self.lot * self.lot;
                let notional = u128::from(filled) * u128::from(price);
                let fee = self.fee(notional);
                run.filled += filled;
                run.notional += notional;
                run.fee += fee;
                run.steps.push(json!({
                    "end_minute":bar.end_minute, "open_fen":bar.open_fen, "fill_fen":(filled != 0).then_some(price),
                    "target_shares":target, "requested_shares":requested, "filled_shares":filled, "fee_fen":money(fee)?,
                }));
            }
            observed += bar.volume;
            if bar.volume != 0 {
                turnover = turnover
                    .zip(bar.turnover)
                    .map(|(total, amount)| total + u128::from(amount));
            }
        }
        let arrival = self.bars[0].open_fen;
        let vwap = turnover
            .filter(|_| observed != 0)
            .map(|amount| amount as f64 / observed as f64);
        let mut result = json!({
            "symbol":self.symbol, "date":self.date, "profile_date":self.profile_date, "side":side.name(),
            "fill_model":"minute_open_with_ex_post_volume_cap", "quantity":quantity,
            "arrival_fen":(arrival != 0).then_some(arrival), "market_vwap_fen":vwap,
        });
        for (mode, run) in MODES.into_iter().zip(&mut runs) {
            let money_fen = money(run.notional)?;
            let mut summary = json!({
                "filled_shares":run.filled, "remaining_shares":quantity - run.filled,
                "completion_bps":run.filled * BPS / quantity, "notional_fen":money_fen, "fee_fen":money(run.fee)?,
                "average_fill_fen":(run.filled != 0).then(|| money_fen as f64 / run.filled as f64),
                "arrival_cost_bps":side.cost_bps(run, u128::from(arrival), 1),
                "market_vwap_cost_bps":turnover.and_then(|amount| side.cost_bps(run, amount, observed)),
            });
            summary["steps"] = Value::Array(std::mem::take(&mut run.steps));
            result[mode] = summary;
        }
        Ok((result, runs))
    }
}

fn replay(input: &Value) -> Result<Value> {
    let session = Session::parse(input)?;
    let quantity = integer(&input["quantity"], "quantity")?;
    Ok(session.evaluate(quantity, Side::parse(input)?, None)?.0)
}

pub(super) fn run(path: Option<&str>) -> Result<Value> {
    let mut data = Vec::new();
    let limit = (MAX_REQUEST_BYTES + 1) as u64;
    match path {
        Some(path) => File::open(path)?.take(limit).read_to_end(&mut data)?,
        None => io::stdin().lock().take(limit).read_to_end(&mut data)?,
    };
    if data.len() > MAX_REQUEST_BYTES {
        return Err("replay input exceeds byte limit".into());
    }
    let input: Value = serde_json::from_slice(&data)?;
    let result = match (input.get("cases"), input.get("basket")) {
        (Some(_), Some(_)) => return Err("choose cases or basket, not both".into()),
        (None, Some(basket)) => basket::evaluate(basket)?,
        (Some(cases), None) => {
            let cases = cases
                .as_array()
                .filter(|cases| !cases.is_empty())
                .ok_or("cases must be a nonempty array")?;
            let results = cases
                .iter()
                .enumerate()
                .map(|(i, case)| replay(case).map_err(|err| format!("cases[{i}]: {err}").into()))
                .collect::<Result<Vec<_>>>()?;
            let mut report = json!({});
            report["cases"] = Value::Array(results);
            report
        }
        (None, None) => replay(&input)?,
    };
    let mut response = json!({"ok":true});
    response["data"] = result;
    Ok(response)
}
