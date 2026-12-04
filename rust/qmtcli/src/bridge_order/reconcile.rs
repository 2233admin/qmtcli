use super::{Bridge, read_failure, temporary_transport};
use crate::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Default)]
pub struct RebalanceExposure {
    pub pending_buy: u64,
    pub pending_sell: u64,
    pub filled_buy: u64,
    pub filled_sell: u64,
}

pub struct RebalanceAccount {
    pub asset: Value,
    pub holdings: Value,
    pub exposure: BTreeMap<String, RebalanceExposure>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Buy,
    Sell,
}

#[derive(PartialEq, Eq)]
struct Order<'a> {
    instrument: &'a str,
    side: Side,
    status: u64,
    total: u64,
    filled: u64,
    remaining: u64,
    active: bool,
}

type OrderKey<'a> = (&'a str, &'a str);
type Orders<'a> = BTreeMap<OrderKey<'a>, Order<'a>>;

fn field<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    row[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("QMT book is missing {key}").into())
}

fn quantity(row: &Value, key: &str) -> Result<u64> {
    row[key]
        .as_u64()
        .ok_or_else(|| format!("QMT book has invalid {key}").into())
}

fn fields<'a>(row: &'a Value, class: &str, account: &str) -> Result<&'a Value> {
    let fields = &row["fields"];
    if row["$type"] != "sdk-object" || row["class"] != class || fields["m_strAccountID"] != account
    {
        return Err("invalid QMT book row or account mismatch".into());
    }
    Ok(fields)
}

fn side(row: &Value) -> Result<Side> {
    // A real stock BUY fill reported offset=49 and direction=48.
    match row["m_nDirection"].as_i64() {
        Some(48) => Ok(Side::Buy),
        Some(49) => Ok(Side::Sell),
        _ => Err("unknown QMT book direction".into()),
    }
}

fn order_key(row: &Value) -> Result<OrderKey<'_>> {
    let exchange = field(row, "m_strExchangeID")?;
    let id = field(row, "m_strOrderSysID")
        .map_err(|_| read_failure("QMT book row has no system order ID yet".into(), true))?;
    Ok((exchange, id))
}

fn orders<'a>(rows: &'a [Value], account: &str) -> Result<Orders<'a>> {
    let mut orders = BTreeMap::new();
    for row in rows {
        let row = fields(row, "COrderDetail", account)?;
        let status = quantity(row, "m_nOrderStatus")?;
        // QMT EEntrustStatus: a cancel request is still open until confirmed.
        let active = match status {
            49..=52 | 55 => true,
            53 | 54 | 56 | 57 => false,
            _ => return Err(format!("unknown QMT order status {status}").into()),
        };
        let total = quantity(row, "m_nVolumeTotalOriginal")?;
        let filled = quantity(row, "m_nVolumeTraded")?;
        let remaining = quantity(row, "m_nVolumeTotal")?;
        let unfilled = total.checked_sub(filled).ok_or("QMT order overfilled")?;
        if (active && (unfilled == 0 || remaining != unfilled))
            || (status == 56 && (unfilled != 0 || remaining != 0))
        {
            return Err(read_failure(
                "QMT order quantities are inconsistent".into(),
                true,
            ));
        }
        let order = Order {
            instrument: field(row, "m_strInstrumentID")?,
            side: side(row)?,
            status,
            total,
            filled,
            remaining,
            active,
        };
        if orders.insert(order_key(row)?, order).is_some() {
            return Err("duplicate QMT system order ID in an exchange".into());
        }
    }
    Ok(orders)
}

fn reconcile(
    orders: &Orders<'_>,
    deals: &[Value],
    account: &str,
) -> Result<BTreeMap<String, RebalanceExposure>> {
    let mut filled_by_order: BTreeMap<OrderKey<'_>, u64> = BTreeMap::new();
    let mut deal_ids = BTreeSet::new();
    for row in deals {
        let row = fields(row, "CDealDetail", account)?;
        let key = order_key(row)?;
        let trade_id = field(row, "m_strTradeID")?;
        let instrument = field(row, "m_strInstrumentID")?;
        let direction = side(row)?;
        let shares = quantity(row, "m_nVolume")?;
        if shares == 0 || !deal_ids.insert((key.0, trade_id)) {
            return Err("invalid or duplicate QMT deal".into());
        }
        if !orders
            .get(&key)
            .is_some_and(|o| o.instrument == instrument && o.side == direction)
        {
            return Err(read_failure(
                "QMT deal has no matching order yet".into(),
                true,
            ));
        }
        let total = filled_by_order.entry(key).or_default();
        *total = total.checked_add(shares).ok_or("QMT deal total overflow")?;
    }
    let mut by_symbol: BTreeMap<(&str, &str), RebalanceExposure> = BTreeMap::new();
    for (&key, order) in orders {
        if order.filled != filled_by_order.get(&key).copied().unwrap_or_default() {
            return Err(read_failure(
                "QMT order fill count does not match deals".into(),
                true,
            ));
        }
        if !order.active && order.filled == 0 {
            continue;
        }
        let exposure = by_symbol.entry((order.instrument, key.0)).or_default();
        let (pending, filled) = match order.side {
            Side::Buy => (&mut exposure.pending_buy, &mut exposure.filled_buy),
            Side::Sell => (&mut exposure.pending_sell, &mut exposure.filled_sell),
        };
        if order.active {
            *pending = pending
                .checked_add(order.remaining)
                .ok_or("QMT pending share total overflow")?;
        }
        *filled = filled
            .checked_add(order.filled)
            .ok_or("QMT filled share total overflow")?;
    }
    Ok(by_symbol
        .into_iter()
        .map(|((code, exchange), exposure)| (format!("{code}.{exchange}"), exposure))
        .collect())
}

impl Bridge {
    fn read_stock_book(&self, datatype: &str) -> Result<Vec<Value>> {
        // This SDK query preserves null and native fields; the legacy normalized GETs do not.
        let (status, mut reply) = self.send_json("POST", "/api/call", &json!({
            "api":"global.get_trade_detail_data", "params":{
                "accountID":self.account,"strAccountType":"STOCK","strDatatype":datatype
            }
        })).map_err(|error| {
            read_failure(format!("QMT {datatype} read failed"),
                error.downcast_ref::<ureq::Error>().is_some_and(|err| matches!(err, ureq::Error::Transport(transport) if temporary_transport(transport))))
        })?;
        if status != 200 || reply["ok"] != true {
            return Err(read_failure(
                format!("QMT {datatype} read failed (HTTP {status})"),
                matches!(status, 502..=504),
            ));
        }
        match reply.get_mut("data").map(Value::take) {
            Some(Value::Array(rows)) => Ok(rows),
            Some(Value::Null) => Err(read_failure(
                format!("QMT {datatype} data is unavailable"),
                true,
            )),
            _ => Err(format!("invalid QMT {datatype} response").into()),
        }
    }

    pub(super) fn reconciled_account(&self) -> Result<RebalanceAccount> {
        let opening = self.read_stock_book("ORDER")?;
        let before = orders(&opening, &self.account)?;
        let (asset, holdings) = self.bound_account()?;
        let deals = self.read_stock_book("DEAL")?;
        let closing = self.read_stock_book("ORDER")?;
        if before != orders(&closing, &self.account)? {
            return Err(read_failure(
                "QMT order book changed during account read".into(),
                true,
            ));
        }
        let exposure = reconcile(&before, &deals, &self.account)?;
        Ok(RebalanceAccount {
            asset,
            holdings,
            exposure,
        })
    }
}
