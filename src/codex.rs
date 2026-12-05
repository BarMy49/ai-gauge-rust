//! ChatGPT / Codex limits through the official Codex program.
//!
//! How it works: we start `codex app-server` (the same program the Codex CLI
//! and editor plugins use) and talk to it over JSON-RPC on stdin/stdout:
//! `account/read` (which also renews the sign-in) and then
//! `account/rateLimits/read`. Codex keeps its sign-in in its home folder:
//! normally `~/.codex`, shared with the `codex` CLI, so `codex login` in a
//! terminal is enough. Older versions of AI Gauge kept a separate sign-in in
//! their own data folder; it is still used when it is the only one.
use crate::{auth_client, diag, diag::Trace, terminal, tr};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub enum Progress {
    Message(String),
    Prompt {
        url: String,
        code: String,
    },
    /// A command the person can run themselves if no window opened.
    Command(String),
    Connected(String),
}

/// Where a Codex sign-in lives.
#[derive(Clone, Debug, PartialEq)]
pub struct Home {
    pub path: PathBuf,
    /// The person's own Codex folder, shared with the `codex` CLI.
    pub shared: bool,
}
fn user_home() -> Option<PathBuf> {
    match std::env::var_os("CODEX_HOME") {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => Some(directories::BaseDirs::new()?.home_dir().join(".codex")),
    }
}
fn signed_in(dir: &Path) -> bool {
    dir.join("auth.json").is_file()
}
/// The Codex CLI's own folder when it holds a sign-in (or when there is no
/// sign-in anywhere yet), otherwise the app's older private folder.
pub fn home(root: &Path) -> Home {
    let own = root.join("codex");
    match user_home() {
        Some(user) if signed_in(&user) || !signed_in(&own) => Home {
            path: user,
            shared: true,
        },
        _ => Home {
            path: own,
            shared: false,
        },
    }
}

struct Rpc {
    child: Child,
    input: ChildStdin,
    rx: Receiver<Value>,
    id: u64,
    inbox: VecDeque<Value>,
    cancel: Arc<AtomicBool>,
    stderr: Arc<Mutex<VecDeque<String>>>,
}
impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Rpc {
    fn new(
        root: &Path,
        home: &Home,
        download: bool,
        cancel: Arc<AtomicBool>,
        progress: &dyn Fn(Progress),
        trace: &mut Trace,
    ) -> Result<Self> {
        let program =
            auth_client::resolve(root, download, &cancel, &|m| progress(Progress::Message(m)))
                .inspect_err(|e| trace.step(format!("No Codex program to start: {e:#}")))?;
        trace.step(format!(
            "Starting {} {} with CODEX_HOME={} ({})",
            program.path.display(),
            if program.standalone { "" } else { "app-server" },
            home.path.display(),
            if home.shared {
                "the Codex CLI's own sign-in"
            } else {
                "AI Gauge's private sign-in from older versions"
            }
        ));
        Self::spawn_mode(
            &program.path,
            &home.path,
            home.shared,
            program.standalone,
            cancel,
            trace,
        )
    }
    #[cfg(all(test, unix))]
    fn spawn(path: &Path, root: &Path) -> Result<Self> {
        Self::spawn_mode(
            path,
            &root.join("codex"),
            false,
            false,
            Arc::new(AtomicBool::new(false)),
            &mut Trace::new(),
        )
    }
    fn spawn_mode(
        path: &Path,
        home: &Path,
        shared: bool,
        standalone: bool,
        cancel: Arc<AtomicBool>,
        trace: &mut Trace,
    ) -> Result<Self> {
        fs::create_dir_all(home)?;
        #[cfg(unix)]
        if !shared {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(home, fs::Permissions::from_mode(0o700))?;
        }
        let _ = shared;
        let mut cmd = Command::new(path);
        if !standalone {
            cmd.arg("app-server");
        }
        cmd.args(["--listen", "stdio://"])
            .env("CODEX_HOME", home)
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_AUTH_PATH")
            .env_remove("CODEX_CONNECTORS_TOKEN")
            .env_remove("CODEX_APPS_AUTHORIZATION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let mut child = cmd.spawn().map_err(|e| {
            trace.step(format!("Could not start {}: {e}", path.display()));
            anyhow!(tr!("codex.start_failed", error = e))
        })?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let errors = child.stderr.take().unwrap();
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let sink = stderr.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(errors).lines() {
                let Ok(line) = line else { break };
                let mut q = sink.lock().unwrap();
                if q.len() >= 40 {
                    q.pop_front();
                }
                q.push_back(diag::snippet(&line, 300));
            }
        });
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if line.len() > 4 * 1024 * 1024 {
                    break;
                }
                if let Ok(v) = serde_json::from_str(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        let mut rpc = Self {
            child,
            input,
            rx,
            id: 0,
            inbox: VecDeque::new(),
            cancel,
            stderr,
        };
        let init = rpc.request(
            "initialize",
            json!({"clientInfo":{"name":"ai_gauge_rust","title":"AI Gauge","version":env!("CARGO_PKG_VERSION")}}),
            trace,
        )?;
        if let Some(agent) = init["userAgent"].as_str() {
            trace.step(format!("Codex answered: {}", diag::snippet(agent, 160)));
        }
        writeln!(rpc.input, "{}", json!({"method":"initialized"}))?;
        rpc.input.flush()?;
        Ok(rpc)
    }
    /// Codex's own messages, for a report.
    fn stderr_tail(&self) -> String {
        let q = self.stderr.lock().unwrap();
        q.iter().cloned().collect::<Vec<_>>().join(" | ")
    }
    fn note_stderr(&self, trace: &mut Trace) {
        let tail = self.stderr_tail();
        if !tail.is_empty() {
            trace.step(format!("Codex's own messages: {tail}"));
        }
    }
    fn request(&mut self, method: &str, params: Value, trace: &mut Trace) -> Result<Value> {
        self.id += 1;
        let started = Instant::now();
        writeln!(
            self.input,
            "{}",
            json!({"id":self.id,"method":method,"params":params})
        )
        .map_err(|e| {
            trace.step(format!("{method}: cannot write to Codex: {e}"));
            self.note_stderr(trace);
            anyhow!(tr!("codex.closed", method = method))
        })?;
        self.input.flush()?;
        let until = started + Duration::from_secs(45);
        while Instant::now() < until {
            if self.cancel.load(Ordering::Relaxed) {
                bail!(tr!("login.cancelled"));
            }
            let v = match self.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(v) => v,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => {
                    let status = self.child.try_wait().ok().flatten();
                    trace.step(format!(
                        "{method}: Codex closed the connection after {} ms (exit: {})",
                        started.elapsed().as_millis(),
                        status
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "still running".into())
                    ));
                    std::thread::sleep(Duration::from_millis(150));
                    self.note_stderr(trace);
                    bail!(tr!("codex.closed", method = method))
                }
            };
            if v["id"].as_u64() == Some(self.id) {
                if let Some(err) = v.get("error") {
                    let message = err["message"].as_str().unwrap_or("").to_owned();
                    trace.step(format!(
                        "{method} → error {} after {} ms: {}",
                        err["code"],
                        started.elapsed().as_millis(),
                        diag::snippet(&err.to_string(), 400)
                    ));
                    self.note_stderr(trace);
                    bail!(tr!(
                        "codex.rejected",
                        method = method,
                        detail = if message.is_empty() {
                            err.to_string()
                        } else {
                            message
                        }
                    ));
                }
                trace.step(format!(
                    "{method} → ok in {} ms",
                    started.elapsed().as_millis()
                ));
                return Ok(v["result"].clone());
            }
            if v.get("method").is_some() {
                if self.inbox.len() >= 128 {
                    self.inbox.pop_front();
                }
                self.inbox.push_back(v);
            }
        }
        trace.step(format!("{method}: no answer within 45 s"));
        self.note_stderr(trace);
        bail!(tr!("codex.timeout", method = method))
    }
    fn account(&mut self, refresh: bool, trace: &mut Trace) -> Result<String> {
        let v = self.request("account/read", json!({"refreshToken":refresh}), trace)?;
        trace.step(format!(
            "Account type: {}, plan: {}",
            v["account"]["type"].as_str().unwrap_or("none"),
            v["account"]["planType"].as_str().unwrap_or("unknown")
        ));
        account_label(&v)
    }
}
fn account_label(v: &Value) -> Result<String> {
    match v["account"]["type"].as_str() {
        Some("chatgpt") => {}
        Some("apiKey") => bail!(tr!("codex.api_key_account")),
        _ => bail!(tr!("codex.not_signed_in")),
    }
    let email = v["account"]["email"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("codex.account"));
    let plan = v["account"]["planType"].as_str().unwrap_or("");
    Ok(if plan.is_empty() {
        email
    } else {
        format!("{email} · {plan}")
    })
}
fn trusted_login(raw: &str) -> Result<()> {
    let u = url::Url::parse(raw)?;
    if !(u.scheme() == "https"
        && matches!(
            u.host_str(),
            Some("auth.openai.com" | "auth0.openai.com" | "chatgpt.com")
        )
        && u.username().is_empty()
        && u.password().is_none()
        && u.port_or_known_default() == Some(443))
    {
        bail!(tr!("codex.unknown_login_address"));
    }
    Ok(())
}
pub fn limits(
    root: &Path,
    cancel: Arc<AtomicBool>,
    progress: &dyn Fn(Progress),
    trace: &mut Trace,
) -> Result<Value> {
    let home = home(root);
    let mut rpc = Rpc::new(root, &home, false, cancel, progress, trace)?;
    let label = rpc.account(true, trace)?;
    progress(Progress::Connected(label));
    let v = rpc.request("account/rateLimits/read", json!({}), trace)?;
    Ok(v)
}
/// Stops reading ChatGPT. A sign-in shared with the Codex CLI is left alone,
/// since signing out there would also sign the CLI out.
pub fn logout(root: &Path, trace: &mut Trace) -> Result<bool> {
    let home = home(root);
    if home.shared {
        trace.step("The sign-in is shared with the Codex CLI; leaving it in place");
        return Ok(false);
    }
    Rpc::new(
        root,
        &home,
        false,
        Arc::new(AtomicBool::new(false)),
        &|_| {},
        trace,
    )?
    .request("account/logout", json!({}), trace)?;
    Ok(true)
}

/// Signs in with the Codex CLI in a terminal (`codex login`), or, when the
/// CLI is not installed, through the official helper and the browser.
pub fn login(
    root: &Path,
    device: bool,
    cancel: Arc<AtomicBool>,
    progress: &dyn Fn(Progress),
    trace: &mut Trace,
) -> Result<Value> {
    match terminal::find_cli("codex") {
        Some(cli) => login_cli(root, &cli, device, cancel, progress, trace),
        None => {
            trace.step("Codex CLI not installed; signing in through the official helper instead");
            login_helper(root, device, cancel, progress, trace)
        }
    }
}

fn auth_marker(dir: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(dir.join("auth.json")).ok()?.modified().ok()
}

fn login_cli(
    root: &Path,
    cli: &Path,
    device: bool,
    cancel: Arc<AtomicBool>,
    progress: &dyn Fn(Progress),
    trace: &mut Trace,
) -> Result<Value> {
    // Sign in where the CLI keeps its sign-in, so both share it.
    let home = Home {
        path: user_home().ok_or_else(|| anyhow!(tr!("claude.no_home")))?,
        shared: true,
    };
    let args: &[&str] = if device {
        &["login", "--device-auth"]
    } else {
        &["login"]
    };
    let command = terminal::display(cli, args);
    let before = auth_marker(&home.path);
    trace.step(format!(
        "Signing in with {} {} (CODEX_HOME={}, existing sign-in: {})",
        cli.display(),
        args.join(" "),
        home.path.display(),
        if before.is_some() { "yes" } else { "no" }
    ));
    progress(Progress::Command(command.clone()));
    let env = [("CODEX_HOME", OsString::from(home.path.as_os_str()))];
    let mut child = terminal::open(cli, args, &env, trace)?;
    progress(Progress::Message(tr!(
        "login.terminal_open",
        command = command
    )));
    let until = Instant::now() + Duration::from_secs(600);
    let mut window_closed = false;
    while Instant::now() < until {
        if cancel.load(Ordering::Relaxed) {
            trace.step("Sign-in cancelled");
            bail!(tr!("login.cancelled"));
        }
        let now = auth_marker(&home.path);
        if now.is_some() && now != before {
            trace.step("Codex saved a new sign-in");
            progress(Progress::Message(tr!("login.checking")));
            let mut rpc = Rpc::new(root, &home, false, cancel.clone(), progress, trace)?;
            let label = rpc.account(true, trace)?;
            progress(Progress::Connected(label));
            return rpc.request("account/rateLimits/read", json!({}), trace);
        }
        if let Some(c) = child.as_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                trace.step(format!("The sign-in window closed ({status})"));
                child = None;
                window_closed = true;
                // Give the file a moment to appear before giving up.
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        }
        if window_closed {
            bail!(tr!("login.window_closed", command = command));
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
    trace.step("No new sign-in after 10 minutes");
    bail!(tr!("login.timeout"))
}

fn login_helper(
    root: &Path,
    device: bool,
    cancel: Arc<AtomicBool>,
    progress: &dyn Fn(Progress),
    trace: &mut Trace,
) -> Result<Value> {
    let home = Home {
        path: user_home().ok_or_else(|| anyhow!(tr!("claude.no_home")))?,
        shared: true,
    };
    let mut rpc = Rpc::new(root, &home, true, cancel.clone(), progress, trace)?;
    progress(Progress::Message(tr!("codex.waiting_authorization")));
    let params = if device {
        json!({"type":"chatgptDeviceCode"})
    } else {
        json!({"type":"chatgpt"})
    };
    let result = rpc.request("account/login/start", params, trace)?;
    let (url, code) = if device {
        (
            result["verificationUrl"]
                .as_str()
                .ok_or_else(|| anyhow!(tr!("codex.no_device_code")))?,
            result["userCode"]
                .as_str()
                .ok_or_else(|| anyhow!(tr!("codex.no_device_code")))?,
        )
    } else {
        (
            result["authUrl"]
                .as_str()
                .ok_or_else(|| anyhow!(tr!("codex.no_auth_url")))?,
            "",
        )
    };
    trusted_login(url)?;
    trace.step(format!("Sign-in page: {url}"));
    progress(Progress::Prompt {
        url: url.into(),
        code: code.into(),
    });
    if open::that(url).is_err() {
        trace.step("Could not open the browser by itself");
        progress(Progress::Message(tr!("codex.open_page_yourself")));
    }
    let login_id = result["loginId"].clone();
    let until = Instant::now() + Duration::from_secs(600);
    while Instant::now() < until {
        if cancel.load(Ordering::Relaxed) {
            let _ = writeln!(
                rpc.input,
                "{}",
                json!({"id":9000,"method":"account/login/cancel","params":{"loginId":login_id}})
            );
            let _ = rpc.input.flush();
            trace.step("Sign-in cancelled");
            bail!(tr!("login.cancelled"))
        }
        let next = if let Some(v) = rpc.inbox.pop_front() {
            Some(v)
        } else {
            match rpc.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(v) => Some(v),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(_) => {
                    rpc.note_stderr(trace);
                    bail!(tr!("codex.closed", method = "account/login"))
                }
            }
        };
        if let Some(v) = next {
            if v["method"] == "account/login/completed"
                && (login_id.is_null() || v["params"]["loginId"] == login_id)
            {
                trace.step(format!(
                    "account/login/completed: {}",
                    diag::snippet(&v["params"].to_string(), 300)
                ));
                if v["params"]["success"].as_bool() != Some(true) {
                    bail!(tr!(
                        "codex.login_refused",
                        detail = v["params"]["error"].as_str().unwrap_or("-")
                    ));
                }
                let label = rpc.account(true, trace)?;
                progress(Progress::Connected(label));
                return rpc.request("account/rateLimits/read", json!({}), trace);
            }
        }
    }
    trace.step("No sign-in after 10 minutes");
    bail!(tr!("login.timeout"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_false_authenticated_state() {
        assert!(account_label(&json!({"account":null})).is_err());
        assert!(account_label(&json!({"account":{"type":"apiKey"}})).is_err());
        assert_eq!(
            account_label(
                &json!({"account":{"type":"chatgpt","email":"test@example.test","planType":"plus"}})
            )
            .unwrap(),
            "test@example.test · plus"
        );
    }
    #[test]
    fn exact_authentication_hosts() {
        assert!(trusted_login("https://auth.openai.com/codex/device").is_ok());
        assert!(trusted_login("https://auth.openai.com.evil.test/").is_err());
        assert!(trusted_login("http://auth.openai.com/").is_err());
    }
    #[test]
    fn the_codex_cli_sign_in_is_preferred() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("user");
        let root = d.path().join("app");
        fs::create_dir_all(user.join("")).unwrap();
        fs::create_dir_all(root.join("codex")).unwrap();
        std::env::set_var("CODEX_HOME", &user);
        // Nothing signed in yet: new sign-ins go to the CLI's folder.
        assert_eq!(
            home(&root),
            Home {
                path: user.clone(),
                shared: true
            }
        );
        // Only the old private sign-in exists: keep using it.
        fs::write(root.join("codex/auth.json"), "{}").unwrap();
        assert_eq!(
            home(&root),
            Home {
                path: root.join("codex"),
                shared: false
            }
        );
        // Once the CLI is signed in, it wins.
        fs::write(user.join("auth.json"), "{}").unwrap();
        assert_eq!(
            home(&root),
            Home {
                path: user,
                shared: true
            }
        );
        std::env::remove_var("CODEX_HOME");
    }
    #[cfg(unix)]
    #[test]
    fn rpc_keeps_notifications_before_reply_and_waits_for_slow_start() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("fixture");
        fs::write(&p,r##"#!/bin/sh
while IFS= read -r line; do
 case "$line" in
  *'"method":"initialize"'*) sleep 1.2; printf '%s\n' '{"method":"account/login/completed","params":{"success":true}}' '{"id":1,"result":{}}';;
  *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"test@example.test"}}}';;
 esac
done
"##).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        let mut rpc = Rpc::spawn(&p, d.path()).unwrap();
        assert_eq!(rpc.inbox.len(), 1);
        assert_eq!(
            rpc.account(false, &mut Trace::new()).unwrap(),
            "test@example.test"
        );
    }
    #[cfg(unix)]
    #[test]
    fn rpc_errors_keep_codex_reason() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("fixture");
        fs::write(&p,r##"#!/bin/sh
while IFS= read -r line; do
 case "$line" in
  *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}';;
  *'"method":"account/read"'*) echo 'refresh token was revoked' >&2; printf '%s\n' '{"id":2,"error":{"code":-32603,"message":"token refresh failed: 401"}}';;
 esac
done
"##).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        let mut rpc = Rpc::spawn(&p, d.path()).unwrap();
        let mut trace = Trace::new();
        let e = rpc.account(true, &mut trace).unwrap_err().to_string();
        assert!(e.contains("token refresh failed: 401"), "{e}");
        std::thread::sleep(Duration::from_millis(200));
        rpc.note_stderr(&mut trace);
        assert!(trace
            .steps()
            .iter()
            .any(|s| s.contains("refresh token was revoked")));
    }
}
