// SPDX-License-Identifier: MPL-2.0
//! Child-reported usage totals and a per-session budget gate (ADR-16400).
//!
//! A hosted child may print `{"kind":"usage",...}` lines. This module parses them,
//! sums tokens and decimal costs without floating point, and decides when that
//! session's mutation gate closes. Nothing here bills, stores a balance, or
//! contacts a provider.

use std::cmp::Ordering;

use serde_json::{Map, Value, json};

/// Most usage lines one session keeps. A further line stops the session.
pub(crate) const MAX_REPORTS: usize = 1024;
const MAX_AMOUNT_BYTES: usize = 24;
const MAX_NOTE_BYTES: usize = 256;
const MAX_TOTAL_DIGITS: usize = 64;

/// A non-negative decimal stored as digits, never as a float.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Money {
    /// Integer digits, most significant first, no leading zero unless the value is zero.
    whole: Vec<u8>,
    /// Fractional digits, most significant first, no trailing zero.
    frac: Vec<u8>,
}

impl Money {
    fn zero() -> Self {
        Self {
            whole: vec![0],
            frac: Vec::new(),
        }
    }

    /// Canonical decimal: no exponent, no trailing fractional zeros, `"0"` for zero.
    pub(crate) fn canonical(&self) -> String {
        let whole: String = self.whole.iter().map(|digit| char::from(b'0' + digit)).collect();
        if self.frac.is_empty() {
            return whole;
        }
        let frac: String = self.frac.iter().map(|digit| char::from(b'0' + digit)).collect();
        format!("{whole}.{frac}")
    }
}

/// One currency amount from a usage line or a budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cost {
    pub(crate) amount: Money,
    pub(crate) currency: String,
}

/// One accepted `usage` line. Absent token fields are zero. Absent cost is no currency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UsageReport {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cost: Option<Cost>,
    pub(crate) note: Option<String>,
    /// Unix day the line was recorded, when the history row stored one.
    pub(crate) day: Option<i64>,
}

/// How a stdout line relates to the usage kind.
#[derive(Debug)]
pub(crate) enum LineClass {
    /// Not a usage line. The existing message, plan and question parser still owns it.
    NotUsage,
    /// A well-formed usage line.
    Usage(UsageReport),
    /// `kind` is `usage`, but a field is missing, the wrong type, or out of range.
    Malformed,
}

/// A provider quote's optional estimate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuoteEstimate {
    pub(crate) amount: Money,
    pub(crate) currency: String,
    pub(crate) note: Option<String>,
}

impl QuoteEstimate {
    /// The review sentence. The amount is the canonical decimal, not a float.
    pub(crate) fn sentence(&self) -> String {
        let base = format!(
            "The provider estimates {} {}.",
            self.amount.canonical(),
            self.currency
        );
        match &self.note {
            Some(note) => format!("{base} {note}"),
            None => base,
        }
    }
}

/// What a provider tool returned to `quote`.
#[derive(Debug)]
pub(crate) enum QuoteClass {
    /// The ordinary `{path, license}` result, with no estimate.
    NoEstimate,
    /// A well-formed `estimate` object.
    Estimate(QuoteEstimate),
    /// `estimate` is present but not a decimal amount and a 3-letter currency, or the
    /// result is neither an estimate nor `{path, license}`.
    Malformed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CostTotal {
    currency: String,
    amount: Money,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DayBucket {
    day: Option<i64>,
    input_tokens: u64,
    output_tokens: u64,
    costs: Vec<CostTotal>,
}

/// Running totals for one hosted session. State stays on the session so parallel tests
/// do not share a map.
#[derive(Clone, Debug, Default)]
pub(crate) struct SessionUsage {
    input_tokens: u64,
    output_tokens: u64,
    costs: Vec<CostTotal>,
    days: Vec<DayBucket>,
    reports: Vec<UsageReport>,
    /// Costs copied when Continue reopened the gate. The gate stays open while every
    /// budgeted currency is still at or under this snapshot.
    acknowledged: Option<Vec<CostTotal>>,
}

impl SessionUsage {
    /// Sums usage rows from a history file. A row that does not parse is skipped.
    /// `overflow` is set when a total cannot be represented or the row cap is hit;
    /// the sums kept up to that point stay.
    pub(crate) fn from_history(bytes: &[u8]) -> (Self, bool) {
        let mut usage = Self::default();
        let mut overflow = false;
        for line in bytes.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if row.get("format_version").and_then(Value::as_u64) != Some(1) {
                continue;
            }
            let Some(body) = row.get("usage") else {
                continue;
            };
            let Some(mut report) = parse_usage_body(body) else {
                continue;
            };
            report.day = match row.get("day") {
                None => None,
                Some(day) => match day.as_i64() {
                    Some(day) => Some(day),
                    None => continue,
                },
            };
            if usage.record(report).is_err() {
                overflow = true;
                break;
            }
        }
        (usage, overflow)
    }

    /// Adds one report on `day` (a Unix day ordinal). `Err` means the token total,
    /// the decimal total, or the stored-line cap cannot take another line.
    pub(crate) fn record_on(&mut self, mut report: UsageReport, day: i64) -> Result<(), ()> {
        report.day = Some(day);
        self.record(report)
    }

    fn record(&mut self, report: UsageReport) -> Result<(), ()> {
        if self.reports.len() >= MAX_REPORTS {
            return Err(());
        }
        let input = self.input_tokens.checked_add(report.input_tokens).ok_or(())?;
        let output = self.output_tokens.checked_add(report.output_tokens).ok_or(())?;
        let mut costs = self.costs.clone();
        if let Some(cost) = &report.cost {
            add_cost(&mut costs, &cost.currency, &cost.amount)?;
        }
        let mut days = self.days.clone();
        add_day(&mut days, report.day, &report)?;
        self.input_tokens = input;
        self.output_tokens = output;
        self.costs = costs;
        self.days = days;
        self.reports.push(report);
        Ok(())
    }

    /// Remembers the current costs so a reached budget can stay open until a later
    /// line pushes a budgeted currency past this snapshot.
    pub(crate) fn acknowledge(&mut self) {
        self.acknowledged = Some(self.costs.clone());
    }

    /// True when a reported cost has reached `budget_text` and Continue has not
    /// covered that cost. An empty or unreadable budget never closes the gate.
    /// A currency with no reported cost has not reached its ceiling.
    pub(crate) fn mutation_blocked(&self, budget_text: &str) -> bool {
        let Ok(limits) = parse_budget(budget_text) else {
            return false;
        };
        for (currency, limit) in limits {
            let Some(cost) = self.amount_of(&currency) else {
                continue;
            };
            if cmp_money(cost, &limit) == Ordering::Less {
                continue;
            }
            if let Some(acknowledged) = &self.acknowledged {
                let covered = acknowledged
                    .iter()
                    .find(|total| total.currency == currency)
                    .map(|total| total.amount.clone())
                    .unwrap_or_else(Money::zero);
                if cmp_money(cost, &covered) != Ordering::Greater {
                    continue;
                }
            }
            return true;
        }
        false
    }

    fn amount_of(&self, currency: &str) -> Option<&Money> {
        self.costs
            .iter()
            .find(|total| total.currency == currency)
            .map(|total| &total.amount)
    }

    /// History rows for the lines stored here. They carry no `message` field, so a
    /// reader that only understands transcript rows skips them. `format_version` stays 1.
    pub(crate) fn history_rows(&self, session: u64, agent: &str) -> Vec<Value> {
        self.reports
            .iter()
            .map(|report| {
                let mut row = json!({
                    "format_version": 1,
                    "session": session,
                    "agent": agent,
                    "usage": report_body(report),
                });
                if let Some(day) = report.day {
                    row["day"] = json!(day);
                }
                row
            })
            .collect()
    }

    /// Snapshot pieces: the spec's `usage` object, whether any line was stored,
    /// per-day rows, and a one-line summary.
    pub(crate) fn snapshot_fields(&self, budget_text: &str) -> UsageSnapshot {
        UsageSnapshot {
            usage: json!({
                "input_tokens": self.input_tokens,
                "output_tokens": self.output_tokens,
                "cost": cost_json(&self.costs),
            }),
            budget_closed: self.mutation_blocked(budget_text),
            reported: !self.reports.is_empty(),
            summary: self.summary(),
            days: self
                .days
                .iter()
                .map(|bucket| {
                    json!({
                        "day": bucket.day.map(day_label).unwrap_or_else(|| "saved".to_string()),
                        "input_tokens": bucket.input_tokens,
                        "output_tokens": bucket.output_tokens,
                        "cost": cost_json(&bucket.costs),
                    })
                })
                .collect(),
        }
    }

    fn summary(&self) -> String {
        let mut text = format!(
            "Session: {} input, {} output{}",
            self.input_tokens,
            self.output_tokens,
            cost_phrase(&self.costs)
        );
        for bucket in &self.days {
            let label = bucket.day.map(day_label).unwrap_or_else(|| "saved".to_string());
            text.push_str(&format!(
                ". {label}: {} input, {} output{}",
                bucket.input_tokens,
                bucket.output_tokens,
                cost_phrase(&bucket.costs)
            ));
        }
        text
    }

    /// Short transcript line for one report, before redaction.
    pub(crate) fn report_line(report: &UsageReport) -> String {
        format!(
            "Usage reported: {} input, {} output{}",
            report.input_tokens,
            report.output_tokens,
            report
                .cost
                .as_ref()
                .map(|cost| format!(", {} {}", cost.amount.canonical(), cost.currency))
                .unwrap_or_default()
        )
    }
}

/// Fields a session snapshot adds for the panel.
pub(crate) struct UsageSnapshot {
    pub(crate) usage: Value,
    pub(crate) budget_closed: bool,
    pub(crate) reported: bool,
    pub(crate) summary: String,
    pub(crate) days: Vec<Value>,
}

/// Classifies one stdout line, including a trailing newline.
pub(crate) fn classify_line(line: &[u8]) -> LineClass {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return LineClass::NotUsage;
    };
    if value.get("kind").and_then(Value::as_str) != Some("usage") {
        return LineClass::NotUsage;
    }
    match parse_usage_body(&value) {
        Some(report) => LineClass::Usage(report),
        None => LineClass::Malformed,
    }
}

/// Reads a provider tool result from the `quote` call.
pub(crate) fn read_quote(value: &Value) -> QuoteClass {
    let Some(object) = value.as_object() else {
        return QuoteClass::Malformed;
    };
    if object.contains_key("estimate") {
        return match parse_estimate(&object["estimate"]) {
            Some(estimate) => QuoteClass::Estimate(estimate),
            None => QuoteClass::Malformed,
        };
    }
    let path = object.get("path").and_then(Value::as_str);
    let license = object.get("license").and_then(Value::as_str);
    if object.len() == 2 && path.is_some() && license.is_some() {
        QuoteClass::NoEstimate
    } else {
        QuoteClass::Malformed
    }
}

/// Empty text is an unset budget. Otherwise the text is a JSON object of currency
/// code to decimal amount. `Err` is a value the preference check refuses.
pub(crate) fn session_budget_ok(text: &str) -> bool {
    parse_budget(text).is_ok()
}

/// Unix day ordinal of the local clock, for labeling per-day totals. Tests pass
/// their own ordinal into [`SessionUsage::record_on`] and do not call this.
pub(crate) fn today_ordinal() -> i64 {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    i64::try_from(seconds / 86_400).unwrap_or(i64::MAX)
}

fn day_label(day: i64) -> String {
    regia_agent::render_job::utc_date_from_unix_days(day)
}

fn parse_budget(text: &str) -> Result<Vec<(String, Money)>, ()> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(text).map_err(|_| ())?;
    let Some(object) = value.as_object() else {
        return Err(());
    };
    let mut limits = Vec::with_capacity(object.len());
    for (key, amount) in object {
        let currency = normalize_currency(key).ok_or(())?;
        let amount = amount.as_str().ok_or(())?;
        let money = parse_money(amount).ok_or(())?;
        if limits.iter().any(|(existing, _)| existing == &currency) {
            return Err(());
        }
        limits.push((currency, money));
    }
    Ok(limits)
}

fn parse_usage_body(value: &Value) -> Option<UsageReport> {
    let object = value.as_object()?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "kind" | "input_tokens" | "output_tokens" | "cost" | "note"
        )
    }) {
        return None;
    }
    if let Some(kind) = object.get("kind")
        && kind.as_str() != Some("usage")
    {
        return None;
    }
    let input_tokens = optional_u64(object, "input_tokens")?;
    let output_tokens = optional_u64(object, "output_tokens")?;
    let cost = match object.get("cost") {
        None => None,
        Some(cost) => Some(parse_cost(cost)?),
    };
    let note = optional_note(object, "note")?;
    Some(UsageReport {
        input_tokens,
        output_tokens,
        cost,
        note,
        day: None,
    })
}

fn parse_estimate(value: &Value) -> Option<QuoteEstimate> {
    let object = value.as_object()?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "amount" | "currency" | "note"))
    {
        return None;
    }
    let amount = parse_money(object.get("amount").and_then(Value::as_str)?)?;
    let currency = normalize_currency(object.get("currency").and_then(Value::as_str)?)?;
    let note = optional_note(object, "note")?;
    Some(QuoteEstimate {
        amount,
        currency,
        note,
    })
}

fn parse_cost(value: &Value) -> Option<Cost> {
    let object = value.as_object()?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "amount" | "currency"))
    {
        return None;
    }
    let amount = object.get("amount").and_then(Value::as_str)?;
    let currency = object.get("currency").and_then(Value::as_str)?;
    Some(Cost {
        amount: parse_money(amount)?,
        currency: normalize_currency(currency)?,
    })
}

fn optional_u64(object: &Map<String, Value>, key: &str) -> Option<u64> {
    match object.get(key) {
        None => Some(0),
        Some(value) => value.as_u64(),
    }
}

fn optional_note(object: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match object.get(key) {
        None => Some(None),
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= MAX_NOTE_BYTES && !text.chars().any(char::is_control) =>
        {
            Some(Some(text.clone()))
        }
        Some(_) => None,
    }
}

fn normalize_currency(text: &str) -> Option<String> {
    if text.len() == 3 && text.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        Some(text.to_ascii_uppercase())
    } else {
        None
    }
}

/// `text` is a decimal of at most 24 bytes: digits, or digits, a dot, and digits.
/// No sign, exponent, leading zero, or empty side of the dot.
fn parse_money(text: &str) -> Option<Money> {
    if text.is_empty() || text.len() > MAX_AMOUNT_BYTES || !text.is_ascii() {
        return None;
    }
    let (whole_text, frac_text) = match text.split_once('.') {
        Some((whole, frac)) => {
            if whole.is_empty() || frac.is_empty() || text.bytes().filter(|byte| *byte == b'.').count() != 1 {
                return None;
            }
            (whole, frac)
        }
        None => (text, ""),
    };
    if !whole_text.bytes().all(|byte| byte.is_ascii_digit())
        || !frac_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    if whole_text.len() > 1 && whole_text.starts_with('0') {
        return None;
    }
    let whole: Vec<u8> = whole_text.bytes().map(|byte| byte - b'0').collect();
    let mut frac: Vec<u8> = frac_text.bytes().map(|byte| byte - b'0').collect();
    while frac.last() == Some(&0) {
        frac.pop();
    }
    if whole.is_empty() {
        return None;
    }
    Some(Money { whole, frac })
}

fn cmp_money(left: &Money, right: &Money) -> Ordering {
    match cmp_digits(&left.whole, &right.whole) {
        Ordering::Equal => cmp_frac(&left.frac, &right.frac),
        other => other,
    }
}

fn cmp_digits(left: &[u8], right: &[u8]) -> Ordering {
    let left = trim_leading_zeros(left);
    let right = trim_leading_zeros(right);
    match left.len().cmp(&right.len()) {
        Ordering::Equal => left.cmp(right),
        other => other,
    }
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let rest = digits
        .iter()
        .position(|digit| *digit != 0)
        .unwrap_or(digits.len().saturating_sub(1));
    if digits.is_empty() {
        digits
    } else {
        &digits[rest.min(digits.len() - 1)..]
    }
}

fn cmp_frac(left: &[u8], right: &[u8]) -> Ordering {
    let width = left.len().max(right.len());
    let mut index = 0;
    while index < width {
        let left_digit = left.get(index).copied().unwrap_or(0);
        let right_digit = right.get(index).copied().unwrap_or(0);
        match left_digit.cmp(&right_digit) {
            Ordering::Equal => index += 1,
            other => return other,
        }
    }
    Ordering::Equal
}

fn add_cost(costs: &mut Vec<CostTotal>, currency: &str, amount: &Money) -> Result<(), ()> {
    if let Some(total) = costs.iter_mut().find(|total| total.currency == currency) {
        total.amount = add_money(&total.amount, amount)?;
    } else {
        costs.push(CostTotal {
            currency: currency.to_string(),
            amount: amount.clone(),
        });
        costs.sort_by(|left, right| left.currency.cmp(&right.currency));
    }
    Ok(())
}

fn add_day(days: &mut Vec<DayBucket>, day: Option<i64>, report: &UsageReport) -> Result<(), ()> {
    let bucket = if let Some(bucket) = days.iter_mut().find(|bucket| bucket.day == day) {
        bucket
    } else {
        days.push(DayBucket {
            day,
            input_tokens: 0,
            output_tokens: 0,
            costs: Vec::new(),
        });
        days.sort_by_key(|bucket| bucket.day);
        days.iter_mut().find(|bucket| bucket.day == day).ok_or(())?
    };
    bucket.input_tokens = bucket.input_tokens.checked_add(report.input_tokens).ok_or(())?;
    bucket.output_tokens = bucket.output_tokens.checked_add(report.output_tokens).ok_or(())?;
    if let Some(cost) = &report.cost {
        add_cost(&mut bucket.costs, &cost.currency, &cost.amount)?;
    }
    Ok(())
}

fn add_money(left: &Money, right: &Money) -> Result<Money, ()> {
    let width = left.frac.len().max(right.frac.len());
    let mut frac = vec![0u8; width];
    let mut carry = 0u8;
    let mut index = width;
    while index > 0 {
        index -= 1;
        let sum = u16::from(left.frac.get(index).copied().unwrap_or(0))
            + u16::from(right.frac.get(index).copied().unwrap_or(0))
            + u16::from(carry);
        frac[index] = u8::try_from(sum % 10).map_err(|_| ())?;
        carry = u8::try_from(sum / 10).map_err(|_| ())?;
    }
    while frac.last() == Some(&0) {
        frac.pop();
    }
    let whole = add_digits(&left.whole, &right.whole, carry)?;
    if whole.len() + frac.len() > MAX_TOTAL_DIGITS {
        return Err(());
    }
    Ok(Money { whole, frac })
}

fn add_digits(left: &[u8], right: &[u8], mut carry: u8) -> Result<Vec<u8>, ()> {
    let mut reversed = Vec::new();
    let mut index = 0usize;
    loop {
        let left_digit = left.iter().rev().nth(index).copied();
        let right_digit = right.iter().rev().nth(index).copied();
        if left_digit.is_none() && right_digit.is_none() && carry == 0 {
            break;
        }
        if index > MAX_TOTAL_DIGITS {
            return Err(());
        }
        let sum = u16::from(left_digit.unwrap_or(0)) + u16::from(right_digit.unwrap_or(0)) + u16::from(carry);
        reversed.push(u8::try_from(sum % 10).map_err(|_| ())?);
        carry = u8::try_from(sum / 10).map_err(|_| ())?;
        index += 1;
    }
    if reversed.is_empty() {
        reversed.push(0);
    }
    while reversed.last() == Some(&0) && reversed.len() > 1 {
        reversed.pop();
    }
    reversed.reverse();
    Ok(reversed)
}

fn cost_json(costs: &[CostTotal]) -> Vec<Value> {
    costs
        .iter()
        .map(|total| {
            json!({
                "amount": total.amount.canonical(),
                "currency": total.currency,
            })
        })
        .collect()
}

fn cost_phrase(costs: &[CostTotal]) -> String {
    let mut text = String::new();
    for total in costs {
        text.push_str(&format!(", {} {}", total.amount.canonical(), total.currency));
    }
    text
}

fn report_body(report: &UsageReport) -> Value {
    let mut body = json!({
        "input_tokens": report.input_tokens,
        "output_tokens": report.output_tokens,
    });
    if let Some(cost) = &report.cost {
        body["cost"] = json!({
            "amount": cost.amount.canonical(),
            "currency": cost.currency,
        });
    }
    if let Some(note) = &report.note {
        body["note"] = json!(note);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Canonical line for a report, used by the round-trip test.
    fn report_line_json(report: &UsageReport) -> String {
        let mut body = report_body(report);
        if let Some(object) = body.as_object_mut() {
            object.insert("kind".to_string(), json!("usage"));
        }
        body.to_string()
    }

    fn cost_report(amount: &str, currency: &str) -> UsageReport {
        let LineClass::Usage(report) = classify_line(
            format!(r#"{{"kind":"usage","cost":{{"amount":"{amount}","currency":"{currency}"}}}}"#)
                .as_bytes(),
        ) else {
            panic!("cost line");
        };
        report
    }

    #[test]
    fn usage_line_parse_round_trips_canonical_decimal() {
        let line = br#"{"kind":"usage","input_tokens":10,"output_tokens":1,"cost":{"amount":"0.042","currency":"usd"},"note":"batch"}"#;
        let LineClass::Usage(report) = classify_line(line) else {
            panic!("usage");
        };
        let cost = report.cost.clone().expect("cost");
        assert_eq!(cost.amount.canonical(), "0.042");
        assert_eq!(cost.currency, "USD");
        assert_eq!(report.note.as_deref(), Some("batch"));
        let LineClass::Usage(again) = classify_line(report_line_json(&report).as_bytes()) else {
            panic!("round trip");
        };
        assert_eq!(again.input_tokens, report.input_tokens);
        assert_eq!(again.output_tokens, report.output_tokens);
        assert_eq!(again.cost, report.cost);
        assert_eq!(again.note, report.note);
        assert_eq!(parse_money("1.000").expect("money").canonical(), "1");
        assert_eq!(parse_money("0.010").expect("money").canonical(), "0.01");
    }

    #[test]
    fn three_usage_lines_sum_exactly_without_float() {
        let lines = [
            r#"{"kind":"usage","input_tokens":10,"output_tokens":1,"cost":{"amount":"0.010","currency":"USD"}}"#,
            r#"{"kind":"usage","output_tokens":2,"cost":{"amount":"0.020","currency":"USD"}}"#,
            r#"{"kind":"usage","input_tokens":5,"cost":{"amount":"0.030","currency":"USD"},"note":"batch"}"#,
        ];
        let mut usage = SessionUsage::default();
        for line in lines {
            let LineClass::Usage(report) = classify_line(line.as_bytes()) else {
                panic!("line");
            };
            usage.record_on(report, 0).expect("record");
        }
        let fields = usage.snapshot_fields("");
        assert_eq!(fields.usage["input_tokens"], 15);
        assert_eq!(fields.usage["output_tokens"], 3);
        assert_eq!(fields.usage["cost"][0]["amount"], "0.06");
        assert_eq!(fields.usage["cost"][0]["currency"], "USD");
        assert_eq!(fields.days.len(), 1);
        assert_eq!(fields.days[0]["day"], "1970-01-01");
        assert!(fields.reported);
        assert!(fields.summary.contains("0.06 USD"));
    }

    #[test]
    fn per_day_totals_do_not_mix_and_the_session_sums_both() {
        let mut usage = SessionUsage::default();
        usage.record_on(cost_report("0.010", "USD"), 0).expect("day 0");
        usage.record_on(cost_report("0.020", "EUR"), 1).expect("day 1");
        let fields = usage.snapshot_fields("");
        assert_eq!(fields.usage["cost"].as_array().expect("costs").len(), 2);
        assert_eq!(fields.usage["cost"][0]["amount"], "0.02");
        assert_eq!(fields.usage["cost"][0]["currency"], "EUR");
        assert_eq!(fields.usage["cost"][1]["amount"], "0.01");
        assert_eq!(fields.usage["cost"][1]["currency"], "USD");
        assert_eq!(fields.days[0]["cost"][0]["currency"], "USD");
        assert_eq!(fields.days[1]["cost"][0]["currency"], "EUR");
        assert_eq!(fields.days[0]["day"], "1970-01-01");
        assert_eq!(fields.days[1]["day"], "1970-01-02");
    }

    #[test]
    fn malformed_usage_lines_are_rejected_and_other_kinds_are_not_usage() {
        assert!(matches!(
            classify_line(br#"{"kind":"usage","input_tokens":1.5}"#),
            LineClass::Malformed
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"usage","cost":{"amount":".1","currency":"USD"}}"#),
            LineClass::Malformed
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"usage","cost":{"amount":"01","currency":"USD"}}"#),
            LineClass::Malformed
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"usage","cost":{"amount":"1","currency":"US"}}"#),
            LineClass::Malformed
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"usage","extra":1}"#),
            LineClass::Malformed
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"usage","note":""}"#),
            LineClass::Malformed
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"message","text":"hi"}"#),
            LineClass::NotUsage
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"plan","steps":["a"]}"#),
            LineClass::NotUsage
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"question","text":"?"}"#),
            LineClass::NotUsage
        ));
        assert!(matches!(
            classify_line(br#"{"kind":"future"}"#),
            LineClass::NotUsage
        ));
        assert!(matches!(classify_line(b"not json"), LineClass::NotUsage));
        let LineClass::Usage(empty) = classify_line(br#"{"kind":"usage"}"#) else {
            panic!("empty usage is valid");
        };
        assert_eq!(empty.input_tokens, 0);
        assert!(empty.cost.is_none());
    }

    #[test]
    fn budget_closes_at_the_limit_and_not_before() {
        let budget = r#"{"USD":"1.000"}"#;
        let mut usage = SessionUsage::default();
        assert!(!usage.mutation_blocked(budget));
        assert!(!usage.mutation_blocked(""));
        usage.record_on(cost_report("0.999", "USD"), 0).expect("under");
        assert!(!usage.mutation_blocked(budget), "one unit under stays open");
        usage.record_on(cost_report("0.001", "USD"), 0).expect("at limit");
        assert!(usage.mutation_blocked(budget), "the limit closes the gate");
        usage.acknowledge();
        assert!(
            !usage.mutation_blocked(budget),
            "Continue reopens at the acknowledged total"
        );
        usage.record_on(cost_report("0.001", "USD"), 0).expect("past");
        assert!(
            usage.mutation_blocked(budget),
            "a later line past the snapshot closes it again"
        );
        assert!(!usage.mutation_blocked(""), "an unset budget never closes");

        let mut mixed = SessionUsage::default();
        let both = r#"{"usd":"1.00","EUR":"5"}"#;
        mixed.record_on(cost_report("0.50", "EUR"), 0).expect("eur");
        mixed.record_on(cost_report("1.00", "USD"), 0).expect("usd");
        assert!(mixed.mutation_blocked(both));
        let mut tokens = SessionUsage::default();
        let LineClass::Usage(report) = classify_line(br#"{"kind":"usage","input_tokens":9}"#) else {
            panic!("tokens");
        };
        tokens.record_on(report, 0).expect("tokens");
        assert!(!tokens.mutation_blocked(r#"{"USD":"0.01"}"#));
    }

    #[test]
    fn history_rows_round_trip_the_totals() {
        let mut usage = SessionUsage::default();
        usage.record_on(cost_report("0.010", "USD"), 4).expect("one");
        usage.record_on(cost_report("0.020", "USD"), 4).expect("two");
        let mut bytes = Vec::new();
        for row in usage.history_rows(7, "Fixture") {
            serde_json::to_writer(&mut bytes, &row).expect("row");
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(br#"{"format_version":1,"session":7,"agent":"Fixture","message":{"role":"agent","text":"hi","mode":"act"}}"#);
        bytes.push(b'\n');
        let (loaded, overflow) = SessionUsage::from_history(&bytes);
        assert!(!overflow);
        let fields = loaded.snapshot_fields("");
        assert_eq!(fields.usage["cost"][0]["amount"], "0.03");
        assert_eq!(fields.days[0]["day"], "1970-01-05");
        assert!(loaded.history_rows(7, "Fixture")[0].get("message").is_none());
    }

    #[test]
    fn quote_estimate_path_result_and_malformed_result() {
        match read_quote(&json!({"estimate":{"amount":"0.042","currency":"usd","note":"list"}})) {
            QuoteClass::Estimate(estimate) => {
                assert_eq!(estimate.amount.canonical(), "0.042");
                assert_eq!(estimate.currency, "USD");
                assert_eq!(estimate.sentence(), "The provider estimates 0.042 USD. list");
            }
            other => panic!("estimate, got {other:?}"),
        }
        assert!(matches!(
            read_quote(&json!({"path":".regia/generative/result.png","license":"CC0-1.0"})),
            QuoteClass::NoEstimate
        ));
        assert!(matches!(
            read_quote(&json!({"estimate":{"amount":"nope","currency":"USD"}})),
            QuoteClass::Malformed
        ));
        assert!(matches!(
            read_quote(&json!({"unexpected":true})),
            QuoteClass::Malformed
        ));
    }

    #[test]
    fn session_budget_text_accepts_empty_and_currency_map_only() {
        assert!(session_budget_ok(""));
        assert!(session_budget_ok(r#"{"USD":"1.00","eur":"0.5"}"#));
        assert!(!session_budget_ok("1.00"));
        assert!(!session_budget_ok(r#"{"US":"1"}"#));
        assert!(!session_budget_ok(r#"{"USD":1}"#));
        assert!(!session_budget_ok(r#"{"USD":"1.00","usd":"2"}"#));
    }
}
