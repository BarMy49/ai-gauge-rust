//! What happened during a read or sign-in, in enough detail for a bug report.
//! Steps are written in English on purpose: they are meant for whoever fixes
//! the bug, whatever language the window uses. Tokens and keys never reach a
//! step: everything passes through `scrub` first.
use chrono::Local;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

#[derive(Default, Clone, Debug)]
pub struct Trace {
    steps: Vec<String>,
}
impl Trace {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn step(&mut self, text: impl AsRef<str>) {
        if self.steps.len() < 200 {
            self.steps.push(format!(
                "{}  {}",
                Local::now().format("%H:%M:%S"),
                scrub(text.as_ref())
            ));
        }
    }
    pub fn steps(&self) -> &[String] {
        &self.steps
    }
}

/// Hides anything that looks like a secret, and the user's home folder.
pub fn scrub(text: &str) -> String {
    let home = directories::BaseDirs::new().map(|d| d.home_dir().display().to_string());
    let mut out = String::with_capacity(text.len());
    for (i, word) in text.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&scrub_word(word));
    }
    match home {
        Some(h) if h.len() > 3 => out.replace(&h, "~"),
        _ => out,
    }
}
fn scrub_word(word: &str) -> String {
    // Split on characters that cannot be part of a token, keep the rest.
    let mut out = String::new();
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        if looks_secret(token) {
            out.push_str("[hidden]");
        } else {
            out.push_str(token);
        }
        token.clear();
    };
    for c in word.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/') {
            token.push(c);
        } else {
            flush(&mut token, &mut out);
            out.push(c);
        }
    }
    flush(&mut token, &mut out);
    out
}
fn looks_secret(t: &str) -> bool {
    let t = t.trim_matches(|c: char| c == '.' || c == '/');
    t.starts_with("sk-")
        || t.starts_with("eyJ")
        || t.starts_with("sess-")
        || (t.len() >= 32
            && t.chars().any(|c| c.is_ascii_digit())
            && t.chars().any(|c| c.is_ascii_alphabetic())
            && !t.contains('/')
            && !t.contains('.'))
}

/// The first `max` characters of a server answer, for a step.
pub fn snippet(text: &str, max: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s: String = one_line.chars().take(max).collect();
    if one_line.chars().count() > max {
        s.push('…');
    }
    scrub(&s)
}

pub fn header() -> String {
    format!(
        "AI Gauge {} · {} {} · {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        Local::now().format("%Y-%m-%d %H:%M:%S %:z")
    )
}

/// A full report: header, outcome, steps and the error chain.
pub fn report(
    service: &str,
    outcome: &str,
    trace: &Trace,
    error: Option<&anyhow::Error>,
) -> String {
    let mut r = format!(
        "{}\nService: {service}\nResult: {}\n",
        header(),
        scrub(outcome)
    );
    if let Some(e) = error {
        r.push_str("Error chain:\n");
        for (i, cause) in e.chain().enumerate() {
            r.push_str(&format!("  {}. {}\n", i + 1, scrub(&cause.to_string())));
        }
    }
    if !trace.steps().is_empty() {
        r.push_str("Steps:\n");
        for s in trace.steps() {
            r.push_str("  ");
            r.push_str(s);
            r.push('\n');
        }
    }
    r
}

const LOG_LIMIT: u64 = 512 * 1024;
pub fn log_dir(root: &Path) -> std::path::PathBuf {
    root.join("logs")
}
/// Appends to `logs/ai-gauge.log`, keeping one older file.
pub fn log(root: &Path, text: &str) {
    let dir = log_dir(root);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("ai-gauge.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = fs::rename(&path, dir.join("ai-gauge.old.log"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}\n", text.trim_end());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets_never_reach_a_report() {
        let s = scrub("Bearer sk-ant-oat01-abcdef123 token=eyJhbGciOi.x.y ok 200");
        assert!(!s.contains("sk-ant"));
        assert!(!s.contains("eyJ"));
        assert!(s.contains("ok 200"));
        assert!(scrub("a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6").contains("[hidden]"));
        assert_eq!(
            scrub("HTTP 429 Too Many Requests"),
            "HTTP 429 Too Many Requests"
        );
        assert!(scrub("{\"access_token\":\"sk-ant-ort01-zzz\"}").contains("[hidden]"));
    }
    #[test]
    fn report_has_steps_and_causes() {
        let mut t = Trace::new();
        t.step("GET https://example.test → HTTP 429");
        let e = anyhow::anyhow!("inner").context("outer");
        let r = report("Claude", "failed", &t, Some(&e));
        assert!(r.contains("1. outer") && r.contains("2. inner"));
        assert!(r.contains("HTTP 429"));
        assert!(r.starts_with("AI Gauge "));
    }
}
