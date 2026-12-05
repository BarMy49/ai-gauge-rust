//! Browser is an authentication/data adapter, never the application UI.
//! Each provider gets a dedicated profile. CDP is bound to loopback only.
use crate::{model::*, providers, tr};
use anyhow::{anyhow, bail, ensure, Result};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    fs,
    hash::{Hash, Hasher},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tungstenite::{stream::MaybeTlsStream, Message, WebSocket};

type Process = Arc<Mutex<Option<Child>>>;
pub struct BrowserPool {
    root: PathBuf,
    sessions: Mutex<HashMap<Service, Arc<Mutex<Session>>>>,
    processes: Mutex<Vec<Process>>,
    stop: Arc<AtomicBool>,
}
impl BrowserPool {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            sessions: Mutex::new(HashMap::new()),
            processes: Mutex::new(vec![]),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
    fn session(&self, s: Service) -> Arc<Mutex<Session>> {
        self.sessions
            .lock()
            .unwrap()
            .entry(s)
            .or_insert_with(|| {
                let p = Arc::new(Mutex::new(None));
                self.processes.lock().unwrap().push(p.clone());
                Arc::new(Mutex::new(Session {
                    service: s,
                    root: self.root.join("browser").join(s.id()),
                    process: p,
                    port: 0,
                    visible: false,
                    manual: false,
                    browser: None,
                    stop: self.stop.clone(),
                }))
            })
            .clone()
    }
    pub fn login(&self, s: Service, cfg: &ServiceConfig) -> Result<()> {
        let session = self.session(s);
        let mut session = session.lock().unwrap();
        // Sign-in always happens in an ordinary browser window. A window started
        // with a remote-debugging port reports navigator.webdriver=true, and Google
        // (also behind "Continue with Google" on claude.ai) refuses such browsers.
        session.begin_manual(cfg)?;
        Ok(())
    }
    pub fn refresh(&self, s: Service, cfg: &ServiceConfig) -> Result<Vec<Metric>> {
        let session = self.session(s);
        let mut session = session.lock().unwrap();
        let result = session.read(cfg);
        if !session.visible {
            session.kill();
        }
        result
    }
    /// True when a browser sign-in was ever set up for `s`.
    pub fn has_profile(&self, s: Service) -> bool {
        self.root.join("browser").join(s.id()).exists()
    }
    pub fn clear(&self, s: Service) -> Result<()> {
        let session = self.session(s);
        let mut session = session.lock().unwrap();
        session.kill();
        if session.root.exists() {
            fs::remove_dir_all(&session.root).map_err(|_| anyhow!(tr!("browser.cannot_clear")))?;
        }
        Ok(())
    }
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        for p in self.processes.lock().unwrap().iter() {
            if let Some(mut c) = p.lock().unwrap().take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}
fn browser_exe(choice: &str) -> Result<PathBuf> {
    // A browser picked in settings that is not installed (for example Edge
    // removed from Windows) must not make sign-in impossible.
    find_browser(choice).or_else(|e| {
        if choice == "auto" {
            Err(e)
        } else {
            find_browser("auto")
        }
    })
}
fn find_browser(choice: &str) -> Result<PathBuf> {
    #[cfg(windows)]
    for var in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Some(root) = std::env::var_os(var) {
            for sub in [
                "Microsoft/Edge/Application/msedge.exe",
                "Google/Chrome/Application/chrome.exe",
            ] {
                if choice == "chrome" && !sub.contains("Chrome")
                    || choice == "edge" && !sub.contains("Edge")
                {
                    continue;
                }
                let p = PathBuf::from(&root).join(sub);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "msedge",
        "chrome",
    ] {
        if choice == "chrome" && !name.contains("chrome")
            || choice == "edge" && !name.contains("edge")
        {
            continue;
        }
        if let Ok(p) = which::which(name) {
            return Ok(p);
        }
    }
    bail!(tr!("browser.missing"))
}
struct Session {
    service: Service,
    root: PathBuf,
    process: Process,
    port: u16,
    visible: bool,
    manual: bool,
    browser: Option<PathBuf>,
    stop: Arc<AtomicBool>,
}
impl Session {
    fn begin_manual(&mut self, cfg: &ServiceConfig) -> Result<()> {
        ensure!(
            !(self.manual && self.running()),
            tr!("browser.already_open", service = self.service.name())
        );
        self.kill();
        let exe = browser_exe(&cfg.browser)?;
        self.browser = Some(exe.clone());
        fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        }
        let mut command = manual_command(&exe, &self.root, self.service.url());
        *self.process.lock().unwrap() = Some(
            command
                .spawn()
                .map_err(|_| anyhow!(tr!("browser.cannot_open")))?,
        );
        self.manual = true;
        self.visible = true;
        Ok(())
    }
    fn kill(&mut self) {
        if let Some(mut c) = self.process.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.port = 0;
    }
    fn running(&self) -> bool {
        self.process
            .lock()
            .unwrap()
            .as_mut()
            .map(|p| matches!(p.try_wait(), Ok(None)))
            .unwrap_or(false)
    }
    fn wait(&self, d: Duration) -> Result<()> {
        let until = Instant::now() + d;
        while Instant::now() < until {
            ensure!(!self.stop.load(Ordering::Relaxed), tr!("browser.closing"));
            std::thread::sleep(Duration::from_millis(50))
        }
        Ok(())
    }
    fn ensure(&mut self, visible: bool) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Relaxed), tr!("browser.closing"));
        if self.manual {
            ensure!(!self.running(), tr!("browser.window_open"));
            self.manual = false;
            self.visible = false;
        }
        if self.running() {
            if visible && !self.visible {
                self.kill()
            } else {
                if visible {
                    self.new_tab(self.service.url())?;
                }
                return Ok(());
            }
        }
        let exe = match &self.browser {
            Some(path) => path.clone(),
            None => browser_exe("auto")?,
        };
        fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        }
        let _ = fs::remove_file(self.root.join("DevToolsActivePort"));
        let mut cmd = Command::new(exe);
        cmd.arg("--remote-debugging-address=127.0.0.1")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", self.root.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if !visible {
            cmd.arg("--headless=new");
        }
        cmd.arg(if visible {
            self.service.url()
        } else {
            "about:blank"
        });
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        *self.process.lock().unwrap() = Some(
            cmd.spawn()
                .map_err(|_| anyhow!(tr!("browser.cannot_open")))?,
        );
        self.visible = visible;
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(self.root.join("DevToolsActivePort")) {
                if let Some(port) = text.lines().next().and_then(|s| s.parse::<u16>().ok()) {
                    if port > 0 {
                        self.port = port;
                        if self.tabs().is_ok() {
                            return Ok(());
                        }
                    }
                }
            }
            if !self.running() {
                break;
            }
            self.wait(Duration::from_millis(100))?;
        }
        self.kill();
        bail!(tr!("browser.cannot_connect"))
    }
    fn local(&self, path: &str, put: bool) -> Result<Value> {
        let c = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(4))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let url = format!("http://127.0.0.1:{}{path}", self.port);
        let response = if put { c.put(url) } else { c.get(url) }
            .send()
            .map_err(|_| {
                anyhow!(tr!(
                    "browser.technical",
                    detail = "no local browser session"
                ))
            })?;
        ensure!(
            response.status().is_success(),
            tr!("browser.technical", detail = "local browser session error")
        );
        response.json().map_err(|_| {
            anyhow!(tr!(
                "browser.technical",
                detail = "unknown browser session format"
            ))
        })
    }
    fn tabs(&self) -> Result<Vec<Value>> {
        Ok(self
            .local("/json/list", false)?
            .as_array()
            .ok_or_else(|| anyhow!(tr!("browser.technical", detail = "no browser tabs")))?
            .iter()
            .filter(|t| t["type"] == "page")
            .cloned()
            .collect())
    }
    fn new_tab(&self, url: &str) -> Result<Value> {
        let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
        self.local(&format!("/json/new?{encoded}"), true)
    }
    fn read(&mut self, cfg: &ServiceConfig) -> Result<Vec<Metric>> {
        if self.browser.is_none() {
            self.browser = Some(browser_exe(&cfg.browser)?);
        }
        self.ensure(false)?;
        let existing = self
            .tabs()?
            .into_iter()
            .find(|t| allowed(self.service, t["url"].as_str().unwrap_or("")));
        let own = existing.is_none();
        let tab = match existing {
            Some(t) => t,
            None => self.new_tab(self.service.url())?,
        };
        let ws = tab["webSocketDebuggerUrl"].as_str().ok_or_else(|| {
            anyhow!(tr!(
                "browser.technical",
                detail = "no page debugging channel"
            ))
        })?;
        let mut c = Cdp::new(ws, self.port)?;
        let result = (|| {
            for attempt in 0..15 {
                self.wait(Duration::from_millis(if attempt == 0 { 800 } else { 1000 }))?;
                let url = c
                    .eval("location.href")
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                if !allowed(self.service, &url) {
                    continue;
                }
                if self.service == Service::Claude {
                    let org = serde_json::to_string(&cfg.organization)?;
                    let js = format!(
                        r#"(async()=>{{const r=await fetch('/api/organizations',{{credentials:'same-origin'}});if(document.querySelector('script[src*="/challenge-platform/"][src*="chl_page"]'))return {{error:'challenge'}};if(!r.ok)return {{error:'login'}};const orgs=await r.json();if(!Array.isArray(orgs))return {{error:'format'}};const wanted={org};const o=wanted?orgs.find(o=>o.uuid===wanted):(orgs.length===1?orgs[0]:null);if(!o)return {{error:'organization'}};const u=await fetch('/api/organizations/'+encodeURIComponent(o.uuid)+'/usage',{{credentials:'same-origin'}});return u.ok?await u.json():{{error:'usage'}};}})()"#
                    );
                    let v = c.eval(&js)?;
                    if v["error"] == "challenge" && attempt >= 5 {
                        bail!(tr!("browser.cloudflare"))
                    }
                    if v["error"] == "organization" {
                        bail!(tr!("browser.pick_org"))
                    }
                    if v.get("error").is_none() {
                        return providers::claude(&v);
                    }
                } else {
                    let v = c.eval(include_str!("../assets/dashboard.js"))?;
                    if let Some(items) = v["items"].as_array() {
                        let mut rows = vec![];
                        for item in items {
                            let label = item["label"].as_str().unwrap_or("Limit");
                            let p = percent(item["percent"].as_f64().ok_or_else(|| {
                                anyhow!(tr!(
                                    "browser.technical",
                                    detail = "no percentage on the page"
                                ))
                            })?)?;
                            let mut hasher = DefaultHasher::new();
                            label.hash(&mut hasher);
                            let label = if self.service == Service::Chatgpt {
                                format!("Codex / {label}")
                            } else {
                                label.into()
                            };
                            rows.push(Metric::new(
                                self.service,
                                format!("web/{:x}", hasher.finish()),
                                label,
                                tr!("value.used", p = format!("{p:.0}")),
                                Some(p),
                                tr!("browser.source"),
                            ));
                        }
                        if !rows.is_empty() {
                            return Ok(rows);
                        }
                    }
                }
            }
            bail!(tr!("browser.no_limits"))
        })();
        if own {
            if let Some(id) = tab["id"].as_str() {
                let _ = self.local(&format!("/json/close/{id}"), false);
            }
        }
        result
    }
}
fn manual_command(exe: &std::path::Path, root: &std::path::Path, url: &str) -> Command {
    let mut command = Command::new(exe);
    command
        .arg(format!("--user-data-dir={}", root.display()))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-mode",
            "--new-window",
            url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}
fn allowed(s: Service, url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .map(|u| {
            u.scheme() == "https"
                && u.host_str() == Some(s.host())
                && u.username().is_empty()
                && u.password().is_none()
                && u.port_or_known_default() == Some(443)
        })
        .unwrap_or(false)
}
struct Cdp {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    id: u64,
}
impl Drop for Cdp {
    fn drop(&mut self) {
        let _ = self.socket.close(None);
    }
}
impl Cdp {
    fn new(raw: &str, port: u16) -> Result<Self> {
        let url = url::Url::parse(raw)?;
        ensure!(
            url.scheme() == "ws"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
                && url.port() == Some(port),
            tr!(
                "browser.technical",
                detail = "unexpected local browser address"
            )
        );
        let (socket, _) = tungstenite::connect(raw).map_err(|_| {
            anyhow!(tr!(
                "browser.technical",
                detail = "cannot open the local browser channel"
            ))
        })?;
        if let MaybeTlsStream::Plain(tcp) = socket.get_ref() {
            tcp.set_read_timeout(Some(Duration::from_secs(8)))?;
            tcp.set_write_timeout(Some(Duration::from_secs(4)))?;
        }
        Ok(Self { socket, id: 0 })
    }
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        self.socket
            .send(Message::Text(
                json!({"id":self.id,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))
            .map_err(|_| {
                anyhow!(tr!(
                    "browser.technical",
                    detail = "the local browser session closed"
                ))
            })?;
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            let msg = self.socket.read().map_err(|_| {
                anyhow!(tr!("browser.technical", detail = "browser read timed out"))
            })?;
            if let Message::Text(text) = msg {
                let v: Value = serde_json::from_str(&text)?;
                if v["id"].as_u64() == Some(self.id) {
                    ensure!(
                        v.get("error").is_none(),
                        tr!("browser.technical", detail = "the page refused the read")
                    );
                    return Ok(v["result"].clone());
                }
            }
        }
        bail!(tr!("browser.technical", detail = "page read timed out"))
    }
    fn eval(&mut self, expression: &str) -> Result<Value> {
        let frame = self.call("Page.getFrameTree", json!({}))?["frameTree"]["frame"]["id"].clone();
        let context = self.call(
            "Page.createIsolatedWorld",
            json!({"frameId":frame,"worldName":"ai-gauge-rust"}),
        )?["executionContextId"]
            .clone();
        let v=self.call("Runtime.evaluate",json!({"expression":expression,"contextId":context,"returnByValue":true,"awaitPromise":true}))?;
        ensure!(v.get("exceptionDetails").is_none(), tr!("browser.changed"));
        Ok(v["result"]["value"].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_google_login_has_no_automation_arguments() {
        let cmd = manual_command(
            std::path::Path::new("chrome"),
            std::path::Path::new("separate-profile"),
            Service::Claude.url(),
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "--user-data-dir=separate-profile"));
        assert_eq!(args.last().unwrap(), Service::Claude.url());
        assert!(!args.iter().any(|a| a.contains("debugging")
            || a.contains("headless")
            || a.contains("automation")));
    }
    #[test]
    fn official_origin_only() {
        assert!(allowed(Service::Claude, "https://claude.ai/settings/usage"));
        for u in [
            "https://claude.ai.evil.test/",
            "http://claude.ai/",
            "https://x@claude.ai/",
            "https://claude.ai:444/",
        ] {
            assert!(!allowed(Service::Claude, u));
        }
    }
}
