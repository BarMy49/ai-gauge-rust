use crate::{diag, model::*, tr};
use anyhow::{anyhow, bail, ensure, Result};
use chrono::{Datelike, TimeZone, Utc};
use reqwest::blocking::{Client, RequestBuilder};
use rust_decimal::Decimal;
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use std::io::Read;
use std::{collections::HashSet, time::Duration};

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("AI-Gauge/", env!("CARGO_PKG_VERSION")))
        .build()?)
}
/// A plain-language reason for a failed connection.
pub fn net_reason(e: &reqwest::Error) -> String {
    let detail = diag::snippet(&format!("{e:#}"), 200);
    if e.is_timeout() {
        tr!("net.timeout", detail = detail)
    } else if e.is_connect() {
        tr!("net.connect", detail = detail)
    } else {
        tr!("net.other", detail = detail)
    }
}
pub fn response(r: RequestBuilder) -> Result<Value> {
    let r = r.send().map_err(|e| anyhow!(net_reason(&e)))?;
    let status = r.status();
    if !status.is_success() {
        let body = r.text().unwrap_or_default();
        let server = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                v["error"]["message"]
                    .as_str()
                    .or(v["error"].as_str())
                    .or(v["message"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| body.clone());
        bail!(tr!(
            "api.http",
            status = status.as_u16(),
            hint = match status.as_u16() {
                401 => tr!("api.hint_401"),
                403 => tr!("api.hint_403"),
                429 => tr!("api.hint_429"),
                _ => tr!("api.hint_other"),
            },
            detail = diag::snippet(&server, 200)
        ))
    }
    let mut bytes = Vec::new();
    r.take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| anyhow!(tr!("api.read_failed", error = e)))?;
    ensure!(bytes.len() < 8 * 1024 * 1024, tr!("api.too_big"));
    serde_json::from_slice(&bytes).map_err(|e| anyhow!(tr!("api.bad_json", error = e)))
}
pub fn api(s: Service, key: &str, cfg: &ServiceConfig) -> Result<Vec<Metric>> {
    validate_key(key)?;
    let client = client()?;
    if s == Service::Deepseek {
        return deepseek(
            &response(
                client
                    .get("https://api.deepseek.com/user/balance")
                    .bearer_auth(key),
            )?,
            cfg,
        );
    }
    let now = Utc::now();
    let start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap();
    let budget = decimal(&cfg.budget)?;
    let mut total = Decimal::ZERO;
    let mut seen = HashSet::new();
    let mut cursor = None;
    for _ in 0..100 {
        let req = match s {
            Service::Openai => client
                .get("https://api.openai.com/v1/organization/costs")
                .bearer_auth(key)
                .query(&[
                    ("start_time", start.timestamp().to_string()),
                    ("end_time", now.timestamp().to_string()),
                    ("bucket_width", "1d".into()),
                    ("limit", "31".into()),
                ]),
            Service::Anthropic => client
                .get("https://api.anthropic.com/v1/organizations/cost_report")
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .query(&[
                    ("starting_at", start.to_rfc3339()),
                    ("ending_at", now.to_rfc3339()),
                    ("limit", "31".into()),
                ]),
            _ => bail!("not an API service"),
        };
        let req = if let Some(ref p) = cursor {
            req.query(&[("page", p)])
        } else {
            req
        };
        let v = response(req)?;
        total += costs_page(s, &v)?;
        if !v.get("has_more").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(vec![cost_metric(s, total, budget)?]);
        }
        let next = v
            .get("next_page")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow!(tr!("api.incomplete")))?;
        ensure!(seen.insert(next.to_owned()), tr!("api.incomplete"));
        cursor = Some(next.to_owned());
    }
    bail!(tr!("api.too_many_pages"))
}
pub fn costs_page(s: Service, v: &Value) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for bucket in v["data"]
        .as_array()
        .ok_or_else(|| anyhow!(tr!("api.bad_format")))?
    {
        for row in bucket["results"]
            .as_array()
            .ok_or_else(|| anyhow!(tr!("api.bad_format")))?
        {
            if s == Service::Openai {
                ensure!(
                    row["amount"]["currency"]
                        .as_str()
                        .unwrap_or("usd")
                        .eq_ignore_ascii_case("usd"),
                    tr!("api.not_usd")
                );
                total += numeric(&row["amount"]["value"])?;
            } else {
                ensure!(
                    row["currency"]
                        .as_str()
                        .unwrap_or("USD")
                        .eq_ignore_ascii_case("USD"),
                    tr!("api.not_usd")
                );
                total += numeric(&row["amount"])? / Decimal::from(100);
            }
        }
    }
    Ok(total)
}
pub fn numeric(v: &Value) -> Result<Decimal> {
    match v {
        Value::String(s) => decimal(s),
        Value::Number(n) => decimal(&n.to_string()),
        _ => bail!(tr!("api.bad_format")),
    }
}
pub fn deepseek(v: &Value, c: &ServiceConfig) -> Result<Vec<Metric>> {
    let mut rows = vec![];
    let base = decimal(&c.budget)?;
    for r in v["balance_infos"]
        .as_array()
        .ok_or_else(|| anyhow!(tr!("api.bad_format")))?
    {
        let currency = r["currency"]
            .as_str()
            .ok_or_else(|| anyhow!(tr!("api.bad_format")))?;
        ensure!(["USD", "CNY"].contains(&currency), tr!("api.bad_format"));
        let balance = numeric(&r["total_balance"])?;
        ensure!(balance >= Decimal::ZERO, tr!("api.bad_format"));
        let p = if c.currency == currency {
            ratio((base - balance).max(Decimal::ZERO), base)
        } else {
            None
        };
        let mut m = Metric::new(
            Service::Deepseek,
            currency,
            tr!("deepseek.balance", currency = currency),
            format!("{balance:.2} {currency}"),
            p,
            tr!("deepseek.source"),
        );
        m.reset = tr!(
            "deepseek.parts",
            granted = r["granted_balance"].as_str().unwrap_or("?"),
            topped = r["topped_up_balance"].as_str().unwrap_or("?")
        );
        rows.push(m);
    }
    ensure!(!rows.is_empty(), tr!("api.bad_format"));
    Ok(rows)
}
/// Readable length of a limit window, e.g. 300 -> "5 h", 10080 -> "7 dni".
fn window(mins: i64) -> String {
    match mins {
        1440 => tr!("window.day"),
        m if m >= 1440 && m % 1440 == 0 => tr!("window.days", n = m / 1440),
        m if m >= 60 && m % 60 == 0 => tr!("window.hours", n = m / 60),
        m => tr!("window.minutes", n = m),
    }
}
pub fn codex(v: &Value) -> Result<Vec<Metric>> {
    let map = v["rateLimitsByLimitId"]
        .as_object()
        .cloned()
        .unwrap_or_else(|| serde_json::Map::from_iter([("codex".into(), v["rateLimits"].clone())]));
    let mut rows = vec![];
    for (id, b) in map {
        for k in ["primary", "secondary"] {
            if b[k].is_null() {
                continue;
            }
            let p = percent(
                b[k]["usedPercent"]
                    .as_f64()
                    .ok_or_else(|| anyhow!(tr!("codex.bad_limits")))?,
            )?;
            let mins = b[k]["windowDurationMins"].as_i64().unwrap_or(0);
            let name = b["limitName"].as_str().unwrap_or(&id);
            let mut m = Metric::new(
                Service::Chatgpt,
                format!("codex/{id}/{k}"),
                format!("Codex: {name} / {}", window(mins)),
                tr!("value.used", p = format!("{p:.0}")),
                Some(p),
                tr!("codex.source"),
            );
            if let Some(t) = b[k]["resetsAt"].as_i64() {
                if let Some(t) = Utc.timestamp_opt(t, 0).single() {
                    m.reset = tr!(
                        "value.reset",
                        time = t.with_timezone(&chrono::Local).format("%d.%m %H:%M")
                    );
                }
            }
            rows.push(m)
        }
        if let Some(balance) = b["credits"]["balance"].as_str() {
            rows.push(Metric::new(
                Service::Chatgpt,
                format!("codex/{id}/credits"),
                tr!("codex.credits"),
                balance,
                None,
                tr!("codex.source"),
            ))
        }
    }
    ensure!(!rows.is_empty(), tr!("codex.no_limits"));
    Ok(rows)
}
pub fn claude(v: &Value) -> Result<Vec<Metric>> {
    let mut out = vec![];
    for (k, value) in v
        .as_object()
        .ok_or_else(|| anyhow!(tr!("claude.bad_answer")))?
    {
        if !value.is_object()
            || value.get("utilization").is_none()
            || value["utilization"].is_null()
        {
            continue;
        }
        let label = match k.as_str() {
            "five_hour" => tr!("claude.five_hour"),
            "seven_day" => tr!("claude.week"),
            "seven_day_sonnet" => tr!("claude.week_sonnet"),
            "seven_day_opus" => tr!("claude.week_opus"),
            "seven_day_oauth_apps" => tr!("claude.week_oauth"),
            "extra_usage" => tr!("claude.extra"),
            _ => k.replace('_', " "),
        };
        let p = percent(
            v[k]["utilization"]
                .as_f64()
                .ok_or_else(|| anyhow!(tr!("claude.bad_answer")))?,
        )?;
        let mut m = Metric::new(
            Service::Claude,
            k,
            label,
            tr!("value.used", p = format!("{p:.0}")),
            Some(p),
            tr!("claude.source_web"),
        );
        if let Some(r) = v[k]["resets_at"].as_str() {
            m.reset = DateTime::parse_from_rfc3339(r)
                .map(|d| {
                    tr!(
                        "value.reset",
                        time = d.with_timezone(&chrono::Local).format("%d.%m %H:%M")
                    )
                })
                .unwrap_or_default();
        }
        out.push(m)
    }
    ensure!(!out.is_empty(), tr!("claude.no_limits"));
    Ok(out)
}
use chrono::DateTime;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn currencies_and_cents() {
        let a = json!({"data":[{"results":[{"amount":"1234.5","currency":"USD"}]}]});
        assert_eq!(
            costs_page(Service::Anthropic, &a).unwrap(),
            decimal("12.345").unwrap()
        );
        let bad = json!({"data":[{"results":[{"amount":{"currency":"eur","value":1}}]}]});
        assert!(costs_page(Service::Openai, &bad).is_err());
    }
    #[test]
    fn two_currencies() {
        let v = json!({"balance_infos":[{"currency":"USD","total_balance":"15"},{"currency":"CNY","total_balance":"80"}]});
        let c = ServiceConfig {
            budget: "20".into(),
            ..Default::default()
        };
        let m = deepseek(&v, &c).unwrap();
        assert_eq!(m[0].percent, Some(25.));
        assert_eq!(m[1].percent, None);
    }
    #[test]
    fn multiple_codex_windows() {
        let m=codex(&json!({"rateLimitsByLimitId":{"x":{"primary":{"usedPercent":0,"windowDurationMins":300},"secondary":{"usedPercent":82,"windowDurationMins":10080}}}})).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].percent, Some(0.));
    }
    #[test]
    fn codex_windows_read_naturally() {
        assert_eq!(window(300), tr!("window.hours", n = 5));
        assert_eq!(window(10080), tr!("window.days", n = 7));
        assert_eq!(window(1440), tr!("window.day"));
        assert_eq!(window(45), tr!("window.minutes", n = 45));
    }
    #[test]
    fn empty_is_not_zero() {
        assert!(claude(&json!({})).is_err());
        assert!(codex(&json!({})).is_err());
        assert!(deepseek(&json!({}), &Default::default()).is_err());
    }
}
