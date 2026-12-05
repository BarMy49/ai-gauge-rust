//! Claude subscription limits read through Claude Code's own sign-in.
//!
//! How it works: Claude Code keeps its sign-in in `~/.claude/.credentials.json`.
//! We read the short-lived access token from it (never write the file) and
//! ask the same usage address that Claude Code's `/usage` command asks.
//!
//! Two things make this fragile, and both are handled here:
//! * The usage address answers HTTP 429 when asked often, so it is asked at
//!   most every few minutes and the last answer is kept on disk.
//! * The access token lasts a few hours and only Claude Code renews it, with
//!   its own locking. When Claude Code has not run for a while the token
//!   expires. We then run Claude Code once in the background (one tiny
//!   message) so it renews the sign-in itself, instead of touching the file.
use crate::{diag, diag::Trace, model::*, providers, terminal, tr};
use anyhow::{anyhow, bail, Result};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

fn config_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => Some(directories::BaseDirs::new()?.home_dir().join(".claude")),
    }
}
fn credentials_path() -> Option<PathBuf> {
    Some(config_dir()?.join(".credentials.json"))
}

/// True when Claude Code has stored a sign-in on this computer.
pub fn available() -> bool {
    credentials_path().is_some_and(|p| p.is_file())
}
/// The Claude Code program, if installed.
pub fn cli() -> Option<PathBuf> {
    terminal::find_cli("claude")
}

struct Sign {
    token: Zeroizing<String>,
    expires_ms: Option<i64>,
}

fn token_from(v: &Value) -> Result<Sign> {
    let o = &v["claudeAiOauth"];
    let token = o["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!(tr!("claude.no_account")))?;
    Ok(Sign {
        token: Zeroizing::new(token.to_owned()),
        expires_ms: o["expiresAt"].as_i64(),
    })
}
fn expired(s: &Sign, now_ms: i64) -> bool {
    s.expires_ms.is_some_and(|e| e <= now_ms + 60_000)
}

fn load_sign(trace: &mut Trace) -> Result<Sign> {
    let path = credentials_path().ok_or_else(|| anyhow!(tr!("claude.no_home")))?;
    let raw = Zeroizing::new(fs::read(&path).map_err(|e| {
        trace.step(format!("Cannot read {}: {e}", path.display()));
        anyhow!(tr!("claude.not_signed_in"))
    })?);
    let v: Value = serde_json::from_slice(&raw).map_err(|e| {
        trace.step(format!("{} is not valid JSON: {e}", path.display()));
        anyhow!(tr!("claude.bad_credentials"))
    })?;
    let sign = token_from(&v)?;
    trace.step(format!(
        "Read Claude Code sign-in from {} (subscription: {}, token expires: {})",
        path.display(),
        v["claudeAiOauth"]["subscriptionType"]
            .as_str()
            .unwrap_or("unknown"),
        sign.expires_ms
            .map(|e| local_datetime(e / 1000))
            .unwrap_or_else(|| "not stated".into())
    ));
    Ok(sign)
}

/// The usage address is rate-limited (HTTP 429), so background reads ask it
/// at most this often. Between requests the last answer, kept on disk, is shown.
const MIN_REQUEST_GAP_SECS: i64 = 5 * 60;
/// A refresh the person asks for may ask again after this long.
const MANUAL_GAP_SECS: i64 = 60;
/// Wait after a 429 when the server does not say how long.
const DEFAULT_BACKOFF_SECS: i64 = 10 * 60;
/// Background renewals of the sign-in are tried at most this often.
const RENEW_GAP_SECS: i64 = 15 * 60;
/// A reading this old is reported as old in the status line.
const OLD_AFTER_SECS: i64 = 11 * 60;
const CACHE_FILE: &str = "claude-usage.json";

#[derive(Debug, PartialEq)]
enum Plan {
    Request,
    Wait { blocked: bool },
}
fn plan(last_request: Option<i64>, blocked_until: Option<i64>, now: i64, manual: bool) -> Plan {
    let since = last_request.map(|t| now - t);
    if manual {
        // Asked by the person: try now, unless we asked a moment ago.
        return match since {
            Some(s) if s < MANUAL_GAP_SECS => Plan::Wait {
                blocked: blocked_until.is_some_and(|b| now < b),
            },
            _ => Plan::Request,
        };
    }
    if blocked_until.is_some_and(|b| now < b) {
        return Plan::Wait { blocked: true };
    }
    match since {
        Some(s) if s < MIN_REQUEST_GAP_SECS => Plan::Wait { blocked: false },
        _ => Plan::Request,
    }
}

fn load_cache(root: &Path) -> Value {
    fs::read(root.join(CACHE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}
fn save_cache(root: &Path, v: &Value) {
    if let Ok(bytes) = serde_json::to_vec(v) {
        let _ = fs::write(root.join(CACHE_FILE), bytes);
    }
}
pub fn local_time(ts: i64) -> String {
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}
fn local_datetime(ts: i64) -> String {
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Rows from the last successful answer, marked with when it was read.
fn cached_rows(cache: &Value) -> Result<(Vec<Metric>, i64)> {
    let fetched = cache["fetched"]
        .as_i64()
        .ok_or_else(|| anyhow!("no saved reading"))?;
    let mut rows = providers::claude(&cache["usage"])?;
    let when = Utc
        .timestamp_opt(fetched, 0)
        .single()
        .unwrap_or_else(Utc::now);
    for m in &mut rows {
        m.fetched = when;
        m.source = tr!("claude.source_saved", time = local_time(fetched));
    }
    Ok((rows, fetched))
}

enum Answer {
    Usage(Value),
    Limited { wait_secs: i64, said: bool },
    Unauthorized,
}

fn request(token: &str, trace: &mut Trace) -> Result<Answer> {
    let started = Instant::now();
    let r = providers::client()?
        .get(USAGE_URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .map_err(|e| {
            trace.step(format!("GET {USAGE_URL} failed: {e:#}"));
            anyhow!(tr!("claude.network", error = providers::net_reason(&e)))
        })?;
    let status = r.status().as_u16();
    let retry_after = r
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned);
    let body = r.text().unwrap_or_default();
    trace.step(format!(
        "GET {USAGE_URL} → HTTP {status} in {} ms{}",
        started.elapsed().as_millis(),
        retry_after
            .as_deref()
            .map(|r| format!(", retry-after: {r}"))
            .unwrap_or_default()
    ));
    if !(200..300).contains(&status) {
        trace.step(format!("Server answer: {}", diag::snippet(&body, 400)));
    }
    match status {
        429 => {
            let said = retry_after
                .as_deref()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|s| (1..=24 * 3600).contains(s));
            Ok(Answer::Limited {
                wait_secs: said.unwrap_or(DEFAULT_BACKOFF_SECS),
                said: said.is_some(),
            })
        }
        401 => Ok(Answer::Unauthorized),
        200..=299 => Ok(Answer::Usage(serde_json::from_str(&body).map_err(|e| {
            trace.step(format!(
                "Answer is not the expected JSON: {e}; {}",
                diag::snippet(&body, 300)
            ));
            anyhow!(tr!("claude.bad_answer"))
        })?)),
        _ => bail!(tr!(
            "claude.http_error",
            status = status,
            detail = server_message(&body)
        )),
    }
}
/// The error message an Anthropic server put in its answer, if any.
fn server_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
        .map(|m| diag::snippet(&m, 200))
        .unwrap_or_else(|| diag::snippet(body, 120))
}

/// Runs Claude Code once in the background so it renews its own sign-in.
/// It sends one very short message to the smallest model; that is the only
/// way Claude Code offers to renew without a window. Settings, hooks, MCP
/// servers and tools are switched off for this run and nothing is saved.
pub fn renew(trace: &mut Trace) -> Result<()> {
    let exe = cli().ok_or_else(|| {
        trace.step("Claude Code program not found on PATH or in its usual install folders");
        anyhow!(tr!("claude.cli_missing"))
    })?;
    let dir = tempfile::tempdir()?;
    let args = [
        "-p",
        "Reply with the single word OK.",
        "--model",
        "haiku",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--tools",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--max-turns",
        "1",
    ];
    trace.step(format!(
        "Asking Claude Code to renew its sign-in: {} -p <short message> --model haiku (settings, tools and MCP off)",
        exe.display()
    ));
    let started = Instant::now();
    // An API key in the environment would be used instead of the sign-in.
    let result = terminal::run_hidden(
        &exe,
        &args,
        dir.path(),
        &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ],
        Duration::from_secs(90),
    );
    match result {
        Ok((code, out, err)) => {
            trace.step(format!(
                "Claude Code finished in {:.1} s with exit code {}; output: {}{}",
                started.elapsed().as_secs_f32(),
                code.map(|c| c.to_string()).unwrap_or_else(|| "none".into()),
                diag::snippet(&out, 160),
                if err.trim().is_empty() {
                    String::new()
                } else {
                    format!("; errors: {}", diag::snippet(&err, 400))
                }
            ));
            if code != Some(0) {
                let reason = if err.trim().is_empty() { out } else { err };
                bail!(tr!(
                    "claude.renew_failed",
                    detail = diag::snippet(&reason, 200)
                ));
            }
            Ok(())
        }
        Err(e) => {
            trace.step(format!("Claude Code could not run: {e:#}"));
            bail!(tr!("claude.renew_failed", detail = e.to_string()))
        }
    }
}

pub struct Options {
    pub manual: bool,
    pub auto_renew: bool,
}

/// Claude limits, asking the server at most every few minutes and backing
/// off after a 429. The last answer survives restarts in the data folder.
pub fn read(root: &Path, opt: &Options, trace: &mut Trace) -> Result<Reading> {
    let now = Utc::now().timestamp();
    let mut cache = load_cache(root);
    let blocked = cache["blocked_until"].as_i64().filter(|b| now < *b);
    let last = cache["requested"].as_i64();
    trace.step(format!(
        "{} read. Last request: {}. Last good answer: {}. Server pause until: {}",
        if opt.manual { "Manual" } else { "Background" },
        last.map(|t| format!("{} s ago", now - t))
            .unwrap_or_else(|| "never".into()),
        cache["fetched"]
            .as_i64()
            .map(local_datetime)
            .unwrap_or_else(|| "none".into()),
        blocked.map(local_time).unwrap_or_else(|| "none".into()),
    ));
    if let Plan::Wait {
        blocked: is_blocked,
    } = plan(last, blocked, now, opt.manual)
    {
        trace.step(if is_blocked {
            "Not asking: Claude asked us to wait (HTTP 429 earlier)".to_string()
        } else {
            format!(
                "Not asking: the last request was {} s ago (limit: one per {} s)",
                last.map(|t| now - t).unwrap_or(0),
                if opt.manual {
                    MANUAL_GAP_SECS
                } else {
                    MIN_REQUEST_GAP_SECS
                }
            )
        });
        if let Ok((rows, fetched)) = cached_rows(&cache) {
            let note = if let Some(b) = blocked {
                Some(tr!(
                    "claude.limited",
                    reading = local_time(fetched),
                    retry = local_time(b)
                ))
            } else if opt.manual {
                Some(tr!(
                    "claude.too_soon",
                    seconds = MANUAL_GAP_SECS - last.map(|t| now - t).unwrap_or(0)
                ))
            } else if now - fetched > OLD_AFTER_SECS {
                Some(tr!("claude.old_reading", reading = local_time(fetched)))
            } else {
                None
            };
            return Ok(Reading {
                metrics: rows,
                note,
            });
        }
        if let Some(b) = blocked {
            bail!(tr!("claude.limited_nothing", retry = local_time(b)));
        }
        if opt.manual {
            bail!(tr!(
                "claude.too_soon",
                seconds = MANUAL_GAP_SECS - last.map(|t| now - t).unwrap_or(0)
            ));
        }
    }

    // A valid sign-in first; renew it through Claude Code if it ran out.
    let mut sign = load_sign(trace)?;
    let mut renewed = false;
    if expired(&sign, Utc::now().timestamp_millis()) {
        let when = sign
            .expires_ms
            .map(|e| local_datetime(e / 1000))
            .unwrap_or_default();
        trace.step(format!("The access token expired at {when}"));
        sign = renew_and_reload(root, &mut cache, opt, trace, now, &when)?;
        renewed = true;
    }

    cache["requested"] = json!(now);
    save_cache(root, &cache);
    let mut answer = request(&sign.token, trace)?;
    if matches!(answer, Answer::Unauthorized) && !renewed {
        trace.step("Claude rejected the token (HTTP 401); it may have been replaced or revoked");
        sign = renew_and_reload(root, &mut cache, opt, trace, now, "")?;
        answer = request(&sign.token, trace)?;
    }
    match answer {
        Answer::Usage(usage) => {
            let mut rows = providers::claude(&usage).inspect_err(|_| {
                trace.step(format!(
                    "Answer had no known limits: {}",
                    diag::snippet(&usage.to_string(), 300)
                ));
            })?;
            trace.step(format!("Read {} limits", rows.len()));
            cache["usage"] = usage;
            cache["fetched"] = json!(now);
            cache["blocked_until"] = Value::Null;
            save_cache(root, &cache);
            for m in &mut rows {
                m.source = tr!("claude.source_live");
            }
            Ok(Reading {
                metrics: rows,
                note: renewed.then(|| tr!("claude.renewed")),
            })
        }
        Answer::Limited { wait_secs, said } => {
            let until = now + wait_secs;
            trace.step(format!(
                "Claude is limiting requests (HTTP 429). Waiting {} min ({}) before asking again",
                wait_secs / 60,
                if said {
                    "as the server asked"
                } else {
                    "the server did not say how long; default"
                }
            ));
            cache["blocked_until"] = json!(until);
            save_cache(root, &cache);
            match cached_rows(&cache) {
                Ok((rows, fetched)) => Ok(Reading {
                    metrics: rows,
                    note: Some(tr!(
                        "claude.limited",
                        reading = local_time(fetched),
                        retry = local_time(until)
                    )),
                }),
                Err(_) => bail!(tr!("claude.limited_nothing", retry = local_time(until))),
            }
        }
        Answer::Unauthorized => bail!(tr!("claude.rejected")),
    }
}

fn renew_and_reload(
    root: &Path,
    cache: &mut Value,
    opt: &Options,
    trace: &mut Trace,
    now: i64,
    when: &str,
) -> Result<Sign> {
    if !opt.auto_renew {
        trace.step("Automatic renewal is switched off in settings");
        bail!(tr!("claude.expired_no_renew", time = when));
    }
    let last = cache["renew_tried"].as_i64();
    if !opt.manual && last.is_some_and(|t| now - t < RENEW_GAP_SECS) {
        trace.step(format!(
            "Not renewing again: the last attempt was {} s ago and failed",
            now - last.unwrap_or(now)
        ));
        bail!(tr!("claude.expired_waiting", time = when));
    }
    cache["renew_tried"] = json!(now);
    save_cache(root, cache);
    renew(trace)?;
    let sign = load_sign(trace)?;
    if expired(&sign, Utc::now().timestamp_millis()) {
        trace.step("Claude Code ran, but the saved token is still expired");
        bail!(tr!("claude.renew_no_effect"));
    }
    cache["renew_tried"] = Value::Null;
    save_cache(root, cache);
    trace.step("Claude Code renewed its sign-in");
    Ok(sign)
}

/// A fingerprint of the saved sign-in, to notice when a new one is written.
fn sign_marker() -> Option<String> {
    let raw = Zeroizing::new(fs::read(credentials_path()?).ok()?);
    let v: Value = serde_json::from_slice(&raw).ok()?;
    let t = v["claudeAiOauth"]["accessToken"].as_str()?;
    use sha2::{Digest, Sha256};
    Some(format!("{:x}", Sha256::digest(t.as_bytes())))
}

/// Signs in through Claude Code: opens a terminal running
/// `claude auth login` and waits until a new sign-in is saved.
pub fn login(
    cancel: Arc<AtomicBool>,
    progress: &dyn Fn(crate::codex::Progress),
    trace: &mut Trace,
) -> Result<()> {
    use crate::codex::Progress;
    let exe = cli().ok_or_else(|| {
        trace.step("Claude Code program not found on PATH or in its usual install folders");
        anyhow!(tr!("claude.cli_missing"))
    })?;
    let args = ["auth", "login"];
    let command = terminal::display(&exe, &args);
    let before = sign_marker();
    trace.step(format!(
        "Signing in with {} (existing sign-in: {})",
        exe.display(),
        if before.is_some() { "yes" } else { "no" }
    ));
    progress(Progress::Command(command.clone()));
    let mut child = terminal::open(&exe, &args, &[], trace)?;
    progress(Progress::Message(tr!(
        "login.terminal_open",
        command = command
    )));
    let until = Instant::now() + Duration::from_secs(600);
    while Instant::now() < until {
        if cancel.load(Ordering::Relaxed) {
            trace.step("Sign-in cancelled");
            bail!(tr!("login.cancelled"));
        }
        let now = sign_marker();
        if now.is_some() && now != before {
            trace.step("Claude Code saved a new sign-in");
            return Ok(());
        }
        if let Some(c) = child.as_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                trace.step(format!("The sign-in window closed ({status})"));
                std::thread::sleep(Duration::from_secs(2));
                let now = sign_marker();
                if now.is_some() && now != before {
                    trace.step("Claude Code saved a new sign-in");
                    return Ok(());
                }
                bail!(tr!("login.window_closed", command = command));
            }
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
    trace.step("No new sign-in after 10 minutes");
    bail!(tr!("login.timeout"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn token_requires_a_claude_account_and_knows_expiry() {
        let now = 1_000_000;
        let ok = json!({"claudeAiOauth":{"accessToken":"t","expiresAt":now+3_600_000}});
        let s = token_from(&ok).unwrap();
        assert_eq!(s.token.as_str(), "t");
        assert!(!expired(&s, now));
        let old = json!({"claudeAiOauth":{"accessToken":"t","expiresAt":now-1}});
        assert!(expired(&token_from(&old).unwrap(), now));
        assert!(token_from(&json!({})).is_err());
        assert!(token_from(&json!({"claudeAiOauth":{"accessToken":""}})).is_err());
    }
    #[test]
    fn background_reads_are_spaced_out_and_paused_after_429() {
        let now = 10_000;
        assert_eq!(plan(None, None, now, false), Plan::Request);
        assert_eq!(
            plan(Some(now - 60), None, now, false),
            Plan::Wait { blocked: false }
        );
        assert_eq!(
            plan(Some(now - MIN_REQUEST_GAP_SECS), None, now, false),
            Plan::Request
        );
        assert_eq!(
            plan(Some(now - 3600), Some(now + 10), now, false),
            Plan::Wait { blocked: true }
        );
        assert_eq!(
            plan(Some(now - 3600), Some(now - 1), now, false),
            Plan::Request
        );
    }
    #[test]
    fn a_manual_refresh_really_asks_unless_it_just_did() {
        let now = 10_000;
        // The old behaviour: a click within 5 minutes or during a pause did nothing.
        assert_eq!(plan(Some(now - 120), None, now, true), Plan::Request);
        assert_eq!(
            plan(Some(now - 120), Some(now + 600), now, true),
            Plan::Request
        );
        assert_eq!(
            plan(Some(now - 10), None, now, true),
            Plan::Wait { blocked: false }
        );
    }
    #[test]
    fn last_answer_is_shown_with_its_own_time() {
        let cache = json!({"fetched": 1_000, "usage": {"five_hour":{"utilization":20.0}}});
        let (rows, fetched) = cached_rows(&cache).unwrap();
        assert_eq!(rows[0].percent, Some(20.));
        assert_eq!(rows[0].fetched.timestamp(), 1_000);
        assert_eq!(fetched, 1_000);
        assert!(cached_rows(&json!({})).is_err());
    }
    #[test]
    fn usage_response_parses_like_the_web_panel() {
        let v = json!({
            "five_hour":{"utilization":12.0,"resets_at":"2026-11-27T18:00:00+00:00"},
            "seven_day":{"utilization":40.5,"resets_at":"2026-12-01T10:00:00+00:00"},
            "seven_day_opus":null,
            "extra_usage":{"is_enabled":false,"utilization":null}
        });
        let rows = providers::claude(&v).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|m| m.percent == Some(40.5)));
    }
    #[test]
    fn server_error_text_is_extracted() {
        assert_eq!(
            server_message(
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#
            ),
            "Rate limited"
        );
    }
}
