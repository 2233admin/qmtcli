use super::{BPS, MODES, Session, Side, integer, money};
use qmtcli_rs::Result;
use serde_json::{Value, json};
use std::collections::HashSet;

struct Position<'a> {
    session: Session<'a>,
    shares: u64,
    target_bps: u64,
    mark: u64,
}

#[derive(Default)]
struct Cash {
    buys: u128,
    sells: u128,
    marked_positions: u128,
}

fn weight(value: u128, equity: u128) -> Option<f64> {
    (equity != 0).then(|| value as f64 * BPS as f64 / equity as f64)
}

pub(super) fn evaluate(input: &Value) -> Result<Value> {
    let cash = input["cash_fen"]
        .as_u64()
        .ok_or("basket cash_fen must be an unsigned integer")?;
    let rows = input["positions"]
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or("basket positions must be a nonempty array")?;
    let mut symbols = HashSet::with_capacity(rows.len());
    let mut positions = Vec::with_capacity(rows.len());
    let (mut equity, mut total_weight) = (u128::from(cash), 0);
    for row in rows {
        let session = Session::parse(&row["case"])?;
        let shares = integer(&row["shares"], "shares")?;
        let target_bps = integer(&row["target_weight_bps"], "target_weight_bps")?;
        let mark = session.bars[0].open_fen;
        if !symbols.insert(session.symbol) || mark == 0 {
            return Err("basket needs unique symbols and positive arrival marks".into());
        }
        total_weight += target_bps;
        if total_weight > BPS {
            return Err("basket target weights exceed 10000 basis points".into());
        }
        if positions.first().is_some_and(|p: &Position<'_>| {
            p.session.date != session.date
                || p.session.bars[0].end_minute != session.bars[0].end_minute
                || p.session.bars.last().map(|b| b.end_minute)
                    != session.bars.last().map(|b| b.end_minute)
        }) {
            return Err("basket positions must share a replay date and time window".into());
        }
        equity += u128::from(shares) * u128::from(mark);
        positions.push(Position {
            session,
            shares,
            target_bps,
            mark,
        });
    }
    if equity == 0 {
        return Err("basket starting equity must be positive".into());
    }
    let starting_equity = money(equity)?;
    let mut cash_reserved = 0_u64;
    let mut plan = Vec::with_capacity(positions.len());
    for p in &positions {
        let gap = (equity * u128::from(p.target_bps)) as i128
            - i128::from(p.shares) * i128::from(p.mark) * i128::from(BPS);
        let lot = i128::from(p.session.lot);
        let delta = gap / (i128::from(p.mark) * i128::from(BPS) * lot) * lot;
        let quantity = u64::from(
            u32::try_from(delta.unsigned_abs())
                .map_err(|_| "basket trade exceeds unsigned 32-bit shares")?,
        );
        let budget = if delta > 0 {
            let price = p.session.trade_price(Side::Buy, p.mark);
            let gross = u128::from(price) * u128::from(quantity);
            // Reserving up to one extra fen per additional fill covers per-fill fee rounding.
            let rounding = if p.session.fee_bps == 0 {
                0
            } else {
                (quantity / p.session.lot).min(p.session.bars.len() as u64) - 1
            };
            let reserve = money(gross + p.session.fee(gross) + u128::from(rounding))?;
            if reserve > cash - cash_reserved {
                return Err("basket buys exceed starting cash including fee and slippage reserves; sell proceeds are not available".into());
            }
            cash_reserved += reserve;
            Some(reserve)
        } else {
            None
        };
        plan.push((delta as i64, quantity, budget));
    }
    let mut totals: [Cash; 3] = std::array::from_fn(|_| Cash::default());
    let mut items = Vec::with_capacity(positions.len());
    for (p, (delta, quantity, budget)) in positions.into_iter().zip(plan) {
        let side = if delta < 0 { Side::Sell } else { Side::Buy };
        let mut end_shares = [p.shares; 3];
        let replay = if quantity == 0 {
            Value::Null
        } else {
            let (report, runs) = p.session.evaluate(quantity, side, budget)?;
            for (i, run) in runs.into_iter().enumerate() {
                match side {
                    Side::Buy => {
                        end_shares[i] += run.filled;
                        totals[i].buys += run.notional + run.fee;
                    }
                    Side::Sell => {
                        end_shares[i] -= run.filled;
                        totals[i].sells += run.notional - run.fee;
                    }
                }
            }
            report
        };
        for (total, shares) in totals.iter_mut().zip(end_shares) {
            total.marked_positions += u128::from(shares) * u128::from(p.mark);
        }
        let planned = p
            .shares
            .checked_add_signed(delta)
            .ok_or("basket planned position out of range")?;
        let planned_weight = weight(u128::from(planned) * u128::from(p.mark), equity).unwrap();
        let mut row = json!({
            "symbol":p.session.symbol, "arrival_fen":p.mark, "starting_shares":p.shares,
            "target_weight_bps":p.target_bps, "planned_delta_shares":delta, "planned_shares":planned,
            "planned_weight_bps":planned_weight, "planned_weight_gap_bps":planned_weight - p.target_bps as f64,
            "buy_budget_fen":budget,
        });
        row["replay"] = replay;
        items.push((row, end_shares, p.mark, p.target_bps));
    }
    let projected_equity = std::array::from_fn::<_, 3, _>(|i| {
        u128::from(cash) - totals[i].buys + totals[i].sells + totals[i].marked_positions
    });
    let positions = items
        .into_iter()
        .map(|(mut row, shares, mark, target)| {
            for (i, mode) in MODES.into_iter().enumerate() {
                let projected = weight(
                    u128::from(shares[i]) * u128::from(mark),
                    projected_equity[i],
                );
                row["projected"][mode] = json!({"shares":shares[i], "weight_bps":projected,
                "weight_gap_bps":projected.map(|w| w - target as f64)});
            }
            row
        })
        .collect::<Vec<_>>();
    let mut report = json!({"starting_cash_fen":cash, "starting_equity_fen":starting_equity,
        "cash_reserved_fen":cash_reserved});
    report["positions"] = Value::Array(positions);
    for (i, mode) in MODES.into_iter().enumerate() {
        let left = u128::from(cash) - totals[i].buys;
        report[mode] = json!({"cash_without_sale_proceeds_fen":money(left)?,
            "cash_after_fen":money(left + totals[i].sells)?, "equity_at_arrival_marks_fen":money(projected_equity[i])?});
    }
    Ok(report)
}
