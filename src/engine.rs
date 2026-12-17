use crate::{
    browser::BrowserPool, claude_code, codex, diag, diag::Trace, model::*, providers, store::Store,
    tr,
};
use anyhow::{anyhow, ensure, Result};
use chrono::Local;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// How the person wants to sign in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LoginMethod {
    /// The official CLI in a terminal (`claude auth login`, `codex login`).
    Cli,
    /// The CLI with a one-time code (`codex login --device-auth`).
    Device,
    /// Claude only: the older separate browser window.
    Browser,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Job {
    Refresh { manual: bool },
    Login(LoginMethod),
    Logout,
}

#[derive(Clone)]
pub struct Snapshot {
    pub busy: HashSet<Service>,
    pub auth_message: String,
    pub auth_url: String,
    pub auth_code: String,
    pub auth_command: String,
    pub account_label: String,
    pub auth_busy: bool,
    pub config: Config,
    pub metrics: Vec<Metric>,
    pub status: BTreeMap<Service, String>,
    /// True when the status line describes something that went wrong.
    pub problem: BTreeMap<Service, bool>,
    /// Technical details of the last read or sign-in, for bug reports.
    pub report: BTreeMap<Service, String>,
    pub message: String,
    pub revision: u64,
}
struct Data {
    auth_message: String,
    auth_url: String,
    auth_code: String,
    auth_command: String,
    auth_service: Option<Service>,
    account_label: String,
    auth_busy: bool,
    config: Config,
    metrics: BTreeMap<String, Metric>,
    status: BTreeMap<Service, String>,
    problem: BTreeMap<Service, bool>,
    report: BTreeMap<Service, String>,
    busy: HashSet<Service>,
    busy_since: BTreeMap<Service, chrono::DateTime<Local>>,
    last: BTreeMap<Service, Instant>,
    generation: BTreeMap<Service, u64>,
    message: String,
    revision: u64,
}
struct Inner {
    data: Mutex<Data>,
    store: Arc<Store>,
    browser: BrowserPool,
    demo: bool,
    login_cancel: Mutex<Option<Arc<AtomicBool>>>,
    show: AtomicBool,
    quit: AtomicBool,
}
#[derive(Clone)]
pub struct Engine(Arc<Inner>);
impl Engine {
    pub fn data_dir(&self) -> std::path::PathBuf {
        self.0.store.root.clone()
    }
    pub fn new(store: Arc<Store>, mut config: Config, demo: bool) -> Self {
        config
            .services
            .get_mut(&Service::Chatgpt)
            .unwrap()
            .browser_auth = false;
        if demo {
            for c in config.services.values_mut() {
                c.enabled = true;
            }
            config.selected = "chatgpt:demo-5h".into();
        }
        let mut data = Data {
            auth_message: String::new(),
            auth_url: String::new(),
            auth_code: String::new(),
            auth_command: String::new(),
            auth_service: None,
            account_label: String::new(),
            auth_busy: false,
            config,
            metrics: BTreeMap::new(),
            status: Service::ALL
                .into_iter()
                .map(|s| (s, tr!("status.not_set_up")))
                .collect(),
            problem: BTreeMap::new(),
            report: BTreeMap::new(),
            busy: HashSet::new(),
            busy_since: BTreeMap::new(),
            last: BTreeMap::new(),
            generation: BTreeMap::new(),
            message: if demo {
                tr!("demo.notice")
            } else {
                tr!("app.welcome")
            },
            revision: 1,
        };
        if demo {
            let hours = |n: i64| tr!("window.hours", n = n);
            for (s, id, label, p, reset) in [
                (
                    Service::Chatgpt,
                    "demo-5h",
                    format!("Codex / {}", hours(5)),
                    37.,
                    "18:20",
                ),
                (
                    Service::Chatgpt,
                    "demo-week",
                    format!("Codex / {}", tr!("window.days", n = 7)),
                    62.,
                    "09:00",
                ),
                (Service::Openai, "month", tr!("cost.label"), 42., ""),
                (
                    Service::Deepseek,
                    "USD",
                    tr!("deepseek.balance", currency = "USD"),
                    31.4,
                    "",
                ),
                (
                    Service::Claude,
                    "five_hour",
                    tr!("claude.five_hour"),
                    24.,
                    "19:00",
                ),
                (
                    Service::Claude,
                    "seven_day",
                    tr!("claude.week"),
                    81.,
                    "10.12 10:00",
                ),
                (Service::Anthropic, "month", tr!("cost.label"), 16., ""),
            ] {
                let value = match s {
                    Service::Openai => "8.40 USD".to_string(),
                    Service::Deepseek => "13.72 USD".to_string(),
                    Service::Anthropic => "3.20 USD".to_string(),
                    _ => tr!("value.used", p = format!("{p:.0}")),
                };
                let mut m = Metric::new(s, id, label, value, Some(p), "DEMO");
                if !reset.is_empty() {
                    m.reset = tr!("value.reset", time = reset);
                }
                data.metrics.insert(m.identity(), m);
                data.status.insert(s, "DEMO".into());
            }
        }
        Self(Arc::new(Inner {
            browser: BrowserPool::new(store.root.clone()),
            store,
            data: Mutex::new(data),
            demo,
            login_cancel: Mutex::new(None),
            show: AtomicBool::new(false),
            quit: AtomicBool::new(false),
        }))
    }
    pub fn snapshot(&self) -> Snapshot {
        let d = self.0.data.lock().unwrap();
        Snapshot {
            busy: d.busy.clone(),
            auth_message: d.auth_message.clone(),
            auth_url: d.auth_url.clone(),
            auth_code: d.auth_code.clone(),
            auth_command: d.auth_command.clone(),
            account_label: d.account_label.clone(),
            auth_busy: d.auth_busy,
            config: d.config.clone(),
            metrics: d.metrics.values().cloned().collect(),
            status: d.status.clone(),
            problem: d.problem.clone(),
            report: d.report.clone(),
            message: d.message.clone(),
            revision: d.revision,
        }
    }
    pub fn visual_fixture(&self, scenario: &str) {
        if !self.0.demo {
            return;
        }
        let mut d = self.0.data.lock().unwrap();
        match scenario {
            "empty" => d.config.hidden_services = Service::ALL.to_vec(),
            "stale" => {
                for m in d.metrics.values_mut() {
                    m.fetched -= chrono::Duration::hours(1);
                }
                d.status.insert(
                    Service::Claude,
                    tr!("claude.limited", reading = "10:42", retry = "11:05"),
                );
                d.problem.insert(Service::Claude, true);
            }
            "error" => {
                let text = tr!(
                    "claude.network",
                    error = tr!(
                        "net.connect",
                        detail = "dns error: failed to lookup address"
                    )
                );
                for m in d.metrics.values_mut() {
                    m.error = Some(text.clone());
                }
                for s in Service::ALL {
                    d.status.insert(s, text.clone());
                    d.problem.insert(s, true);
                }
                let mut t = Trace::new();
                t.step(
                    "GET https://api.anthropic.com/api/oauth/usage failed: error sending request",
                );
                d.report.insert(
                    Service::Claude,
                    diag::report(
                        Service::Claude.name(),
                        &text,
                        &t,
                        Some(&anyhow!(text.clone())),
                    ),
                );
            }
            "loading" => {
                d.metrics.clear();
                for status in d.status.values_mut() {
                    *status = tr!("status.reading");
                }
                d.busy = Service::ALL.into_iter().collect();
            }
            _ => {}
        }
        d.revision += 1;
    }
    pub fn message(&self, text: impl Into<String>) {
        let mut d = self.0.data.lock().unwrap();
        d.message = text.into();
        d.revision += 1;
    }
    fn preferences(&self, change: impl FnOnce(&mut Config), message: String) {
        let mut d = self.0.data.lock().unwrap();
        let mut config = d.config.clone();
        change(&mut config);
        config.normalize_layout();
        match if self.0.demo {
            Ok(())
        } else {
            self.0.store.save(&config)
        } {
            Ok(()) => {
                d.config = config;
                d.message = message;
            }
            Err(e) => d.message = tr!("settings.save_failed", error = e),
        }
        d.revision += 1;
    }
    pub fn visibility(&self, service: Service, visible: bool) {
        self.preferences(
            |c| {
                c.hidden_services.retain(|s| *s != service);
                if !visible {
                    c.hidden_services.push(service);
                }
            },
            if visible {
                tr!("customize.shown", service = service.name())
            } else {
                tr!("customize.hidden", service = service.name())
            },
        );
    }
    pub fn reorder(&self, service: Service, position: usize) {
        self.preferences(
            |c| {
                c.service_order.retain(|s| *s != service);
                c.service_order
                    .insert(position.min(c.service_order.len()), service);
            },
            tr!(
                "customize.moved",
                service = service.name(),
                position = position.min(Service::ALL.len() - 1) + 1,
                count = Service::ALL.len()
            ),
        );
    }
    pub fn reset_layout(&self) {
        self.preferences(
            |c| {
                c.service_order = Service::ALL.to_vec();
                c.hidden_services.clear();
            },
            tr!("customize.reset_done"),
        );
    }
    pub fn appearance(&self, appearance: String, text_scale: u16) {
        self.preferences(
            |c| {
                c.appearance = appearance;
                c.text_scale = text_scale;
            },
            tr!("settings.appearance_saved"),
        );
    }
    /// Switches the interface language and remembers it.
    pub fn language(&self, code: &str) {
        let used = crate::i18n::set(code);
        let name = crate::i18n::languages()
            .into_iter()
            .find(|(c, _)| *c == used)
            .map(|(_, n)| n)
            .unwrap_or(used);
        let code = code.to_owned();
        self.preferences(
            move |c| c.language = code,
            tr!("settings.language_saved", language = name),
        );
    }
    pub fn claude_auto_renew(&self, on: bool) {
        self.preferences(
            |c| c.claude_auto_renew = on,
            if on {
                tr!("claude.auto_renew_on")
            } else {
                tr!("claude.auto_renew_off")
            },
        );
    }
    pub fn pin(&self, id: &str) {
        let mut d = self.0.data.lock().unwrap();
        if let Some(label) = d
            .metrics
            .get(id)
            .filter(|m| m.percent.is_some())
            .map(|m| m.label.clone())
        {
            d.config.selected = id.into();
            d.message = tr!("tray.pinned", label = label);
            d.revision += 1;
            if !self.0.demo {
                if let Err(e) = self.0.store.save(&d.config) {
                    d.message = tr!("settings.save_failed", error = e);
                }
            }
        }
    }
    pub fn save(&self, s: Service, cfg: ServiceConfig, key: String, remember: bool) {
        if self.0.demo {
            self.message(tr!("demo.no_save"));
            return;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let result = (|| {
                ensure!(
                    decimal(&cfg.budget)? >= rust_decimal::Decimal::ZERO,
                    tr!("settings.negative_budget")
                );
                if !key.trim().is_empty() {
                    this.0.store.set_key(s, key.trim().to_owned(), remember)?;
                }
                let mut d = this.0.data.lock().unwrap();
                d.config.services.insert(s, cfg);
                *d.generation.entry(s).or_default() += 1;
                d.metrics.retain(|_, m| m.service != s);
                this.0.store.save(&d.config)?;
                d.message = tr!("settings.service_saved", service = s.name());
                d.revision += 1;
                Ok(())
            })();
            if let Err(e) = result {
                this.message(format!("{e}"))
            } else {
                this.start(s, Job::Refresh { manual: true });
            }
        });
    }
    pub fn general(
        &self,
        interval: u64,
        hidden: bool,
        show_remaining: bool,
        show_api_remaining: bool,
    ) {
        let mut d = self.0.data.lock().unwrap();
        d.config.interval = interval.clamp(60, 3600);
        d.config.hidden = hidden;
        d.config.show_remaining = show_remaining;
        d.config.show_api_remaining = show_api_remaining;
        d.revision += 1;
        d.message = match if self.0.demo {
            Ok(())
        } else {
            self.0.store.save(&d.config)
        } {
            Ok(()) => tr!("settings.general_saved"),
            Err(e) => tr!("settings.save_failed", error = e),
        };
    }
    pub fn delete_key(&self, s: Service) {
        if self.0.demo {
            return;
        }
        let this = self.clone();
        std::thread::spawn(move || match this.0.store.delete_key(s) {
            Ok(()) => {
                let mut d = this.0.data.lock().unwrap();
                *d.generation.entry(s).or_default() += 1;
                d.metrics.retain(|_, m| m.service != s);
                d.status.insert(s, tr!("settings.key_deleted"));
                d.revision += 1;
                d.message = tr!("settings.key_deleted");
            }
            Err(e) => this.message(e.to_string()),
        });
    }
    pub fn tick(&self) {
        if self.0.demo || self.quitting() {
            return;
        }
        let due = {
            let d = self.0.data.lock().unwrap();
            // Peak hours are read only for people who track DeepSeek.
            if d.config.services[&Service::Deepseek].enabled {
                crate::peak::refresh_if_due(&self.0.store.root);
            }
            Service::ALL
                .into_iter()
                .filter(|s| {
                    d.config.services[s].enabled
                        && !d.busy.contains(s)
                        && d.last
                            .get(s)
                            .map(|t| t.elapsed() >= Duration::from_secs(d.config.interval))
                            .unwrap_or(true)
                })
                .collect::<Vec<_>>()
        };
        for s in due {
            self.start(s, Job::Refresh { manual: false })
        }
    }
    /// Refresh asked for by the person: every monitored service.
    pub fn refresh_all(&self) {
        let enabled: Vec<_> = {
            let d = self.0.data.lock().unwrap();
            Service::ALL
                .into_iter()
                .filter(|s| d.config.services[s].enabled)
                .collect()
        };
        if enabled.is_empty() && !self.0.demo {
            self.message(tr!("status.nothing_enabled"));
        }
        for s in enabled {
            self.start(s, Job::Refresh { manual: true })
        }
        if self.0.demo {
            self.message(tr!("demo.no_connections"));
        }
    }
    /// Refresh of one service asked for by the person.
    pub fn refresh(&self, s: Service) {
        self.start(s, Job::Refresh { manual: true })
    }
    pub fn login(&self, s: Service, method: LoginMethod) {
        if s.api() {
            let _ = open::that(s.url());
            return;
        }
        self.start(s, Job::Login(method))
    }
    pub fn login_config(&self, s: Service, cfg: ServiceConfig, method: LoginMethod) {
        if self.0.demo {
            self.message(tr!("demo.no_login"));
            return;
        }
        if s.api() {
            self.login(s, method);
            return;
        }
        {
            let mut d = self.0.data.lock().unwrap();
            d.config.services.insert(s, cfg);
            *d.generation.entry(s).or_default() += 1;
            d.revision += 1;
            if let Err(e) = self.0.store.save(&d.config) {
                d.message = tr!("settings.save_failed", error = e);
                return;
            }
        }
        self.login(s, method);
    }
    pub fn logout(&self, s: Service) {
        self.start(s, Job::Logout)
    }
    fn start(&self, s: Service, job: Job) {
        if self.0.demo {
            self.message(tr!("demo.no_connections"));
            return;
        }
        let manual = !matches!(job, Job::Refresh { manual: false });
        let (cfg, generation, auto_renew) = {
            let mut d = self.0.data.lock().unwrap();
            if matches!(job, Job::Refresh { .. }) && !d.config.services[&s].enabled {
                if manual {
                    let text = tr!("status.disabled", service = s.name());
                    d.status.insert(s, text.clone());
                    d.message = text;
                    d.revision += 1;
                }
                return;
            }
            if d.busy.contains(&s) {
                if manual {
                    d.message = tr!(
                        "status.busy",
                        service = s.name(),
                        since = d
                            .busy_since
                            .get(&s)
                            .map(|t| t.format("%H:%M:%S").to_string())
                            .unwrap_or_default()
                    );
                    d.revision += 1;
                }
                return;
            }
            if let Job::Login(_) = job {
                d.auth_busy = true;
                d.auth_service = Some(s);
                if s == Service::Chatgpt {
                    d.account_label.clear();
                }
                d.auth_message = tr!("login.preparing");
                d.auth_url.clear();
                d.auth_code.clear();
                d.auth_command.clear();
            }
            d.busy.insert(s);
            d.busy_since.insert(s, Local::now());
            d.last.insert(s, Instant::now());
            d.status.insert(
                s,
                match job {
                    Job::Login(_) => tr!("status.signing_in"),
                    Job::Logout => tr!("status.disconnecting"),
                    Job::Refresh { .. } => tr!(
                        "status.reading_since",
                        time = Local::now().format("%H:%M:%S")
                    ),
                },
            );
            d.revision += 1;
            (
                d.config.services[&s].clone(),
                *d.generation.get(&s).unwrap_or(&0),
                d.config.claude_auto_renew,
            )
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Job::Login(_) = job {
            *self.0.login_cancel.lock().unwrap() = Some(cancel.clone());
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let progress = |p| this.auth_progress(p);
            let mut trace = Trace::new();
            trace.step(format!("{} · {:?}", s.name(), job));
            let result = this.run(s, job, &cfg, auto_renew, cancel, &progress, &mut trace);
            this.finish(s, job, generation, result, trace);
        });
    }
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        s: Service,
        job: Job,
        cfg: &ServiceConfig,
        auto_renew: bool,
        cancel: Arc<AtomicBool>,
        progress: &dyn Fn(codex::Progress),
        trace: &mut Trace,
    ) -> Result<Reading> {
        let root = &self.0.store.root;
        let manual = !matches!(job, Job::Refresh { manual: false });
        match job {
            Job::Logout => {
                let note = if s == Service::Chatgpt {
                    if codex::logout(root, trace)? {
                        tr!("status.disconnected")
                    } else {
                        tr!("status.disconnected_codex_shared")
                    }
                } else {
                    self.0.browser.clear(s)?;
                    if s == Service::Claude {
                        tr!("status.disconnected_claude")
                    } else {
                        tr!("status.disconnected")
                    }
                };
                Ok(Reading {
                    metrics: vec![],
                    note: Some(note),
                })
            }
            _ if s.api() => {
                let key = self.0.store.key(s)?;
                trace.step("Asking the provider's API with the saved key");
                Ok(providers::api(s, &key, cfg)
                    .inspect_err(|e| trace.step(format!("Failed: {e}")))?
                    .into())
            }
            Job::Login(method) if s == Service::Chatgpt => {
                let v = codex::login(root, method == LoginMethod::Device, cancel, progress, trace)?;
                Ok(providers::codex(&v)?.into())
            }
            Job::Refresh { .. } if s == Service::Chatgpt => {
                let v = codex::limits(root, cancel, progress, trace)?;
                let rows = providers::codex(&v)?;
                trace.step(format!("Read {} limits", rows.len()));
                Ok(rows.into())
            }
            Job::Login(LoginMethod::Browser) => {
                trace.step("Opening a separate browser window for signing in to claude.ai");
                self.0.browser.login(s, cfg)?;
                Ok(Reading {
                    metrics: vec![],
                    note: Some(tr!("browser.finish_login")),
                })
            }
            Job::Login(_) => {
                claude_code::login(cancel, progress, trace)?;
                claude_code::read(
                    root,
                    &claude_code::Options {
                        manual: true,
                        auto_renew,
                    },
                    trace,
                )
            }
            Job::Refresh { .. } => {
                if claude_code::available() {
                    claude_code::read(root, &claude_code::Options { manual, auto_renew }, trace)
                } else if self.0.browser.has_profile(s) {
                    trace.step("Claude Code is not signed in on this computer; reading claude.ai in the separate browser profile");
                    Ok(self.0.browser.refresh(s, cfg)?.into())
                } else {
                    trace.step(format!(
                        "No Claude Code sign-in ({}) and no browser sign-in",
                        if claude_code::cli().is_some() {
                            "Claude Code is installed"
                        } else {
                            "Claude Code program not found"
                        }
                    ));
                    Err(anyhow!(if claude_code::cli().is_some() {
                        tr!("claude.not_signed_in")
                    } else {
                        tr!("claude.cli_missing")
                    }))
                }
            }
        }
    }
    fn finish(&self, s: Service, job: Job, generation: u64, result: Result<Reading>, trace: Trace) {
        let root = &self.0.store.root;
        let mut d = self.0.data.lock().unwrap();
        d.busy.remove(&s);
        d.busy_since.remove(&s);
        if let Job::Login(_) = job {
            d.auth_busy = false;
            d.auth_service = None;
            d.auth_message.clear();
            d.auth_url.clear();
            d.auth_code.clear();
            d.auth_command.clear();
        }
        if job == Job::Logout {
            if s == Service::Chatgpt {
                d.account_label.clear();
            }
            d.config.services.get_mut(&s).unwrap().enabled = false;
            if !self.0.demo {
                let _ = self.0.store.save(&d.config);
            }
        }
        if d.generation.get(&s).copied().unwrap_or(0) != generation {
            trace_log(
                root,
                s,
                "settings changed during the read; result dropped",
                &trace,
                None,
            );
            d.last.remove(&s);
            d.revision += 1;
            return;
        }
        match result {
            Ok(reading) => {
                let has_rows = !reading.metrics.is_empty();
                if has_rows || job == Job::Logout {
                    d.metrics.retain(|_, m| m.service != s);
                }
                let count = reading.metrics.len();
                for m in reading.metrics {
                    d.metrics.insert(m.identity(), m);
                }
                let problem = reading.note.is_some() && job != Job::Logout;
                let text = reading
                    .note
                    .unwrap_or_else(|| tr!("status.updated", time = Local::now().format("%H:%M")));
                d.report
                    .insert(s, diag::report(s.name(), &text, &trace, None));
                if problem {
                    trace_log(root, s, &text, &trace, None);
                } else {
                    diag::log(
                        root,
                        &format!(
                            "{} {}: {} ({count} limits)",
                            Local::now().format("%Y-%m-%d %H:%M:%S"),
                            s.name(),
                            diag::scrub(&text)
                        ),
                    );
                }
                d.status.insert(s, text.clone());
                d.problem.insert(s, problem);
                d.message = format!("{}: {text}", s.name());
                if matches!(job, Job::Login(_)) {
                    d.config.services.get_mut(&s).unwrap().enabled = true;
                    let _ = self.0.store.save(&d.config);
                }
            }
            Err(e) => {
                let text = e.to_string();
                d.report
                    .insert(s, diag::report(s.name(), &text, &trace, Some(&e)));
                trace_log(root, s, &text, &trace, Some(&e));
                d.status.insert(s, text.clone());
                d.problem.insert(s, true);
                for m in d.metrics.values_mut().filter(|m| m.service == s) {
                    m.error = Some(text.clone());
                }
                d.message = format!("{}: {text}", s.name());
            }
        }
        d.revision += 1;
    }
    fn auth_progress(&self, p: codex::Progress) {
        let mut d = self.0.data.lock().unwrap();
        match p {
            codex::Progress::Message(text) => {
                d.auth_message = text.clone();
                d.message = text;
            }
            codex::Progress::Command(command) => d.auth_command = command,
            codex::Progress::Prompt { url, code } => {
                d.auth_url = url;
                d.auth_code = code;
                d.auth_message = if d.auth_code.is_empty() {
                    tr!("login.finish_in_browser")
                } else {
                    tr!("login.enter_code")
                };
            }
            codex::Progress::Connected(label) => {
                d.account_label = label;
                d.auth_message = tr!("login.confirmed");
            }
        }
        d.revision += 1;
    }
    /// One synchronous read of a service, as a background refresh does it.
    /// Used by `--check` to test every tracker without the window.
    pub fn read_now(&self, s: Service, trace: &mut Trace) -> Result<Reading> {
        let (cfg, auto_renew) = {
            let d = self.0.data.lock().unwrap();
            (d.config.services[&s].clone(), d.config.claude_auto_renew)
        };
        self.run(
            s,
            Job::Refresh { manual: true },
            &cfg,
            auto_renew,
            Arc::new(AtomicBool::new(false)),
            &|_| {},
            trace,
        )
    }
    pub fn cancel_login(&self) {
        if let Some(cancel) = self.0.login_cancel.lock().unwrap().as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.message(tr!("login.cancelling"));
    }
    pub fn request_show(&self) {
        self.0.show.store(true, Ordering::Relaxed)
    }
    pub fn take_show(&self) -> bool {
        self.0.show.swap(false, Ordering::Relaxed)
    }
    pub fn quit(&self) {
        self.0.quit.store(true, Ordering::Relaxed)
    }
    pub fn quitting(&self) -> bool {
        self.0.quit.load(Ordering::Relaxed)
    }
    pub fn shutdown(&self) {
        if let Some(c) = self.0.login_cancel.lock().unwrap().as_ref() {
            c.store(true, Ordering::Relaxed);
        }
        self.quit();
        self.0.browser.shutdown();
        let until = Instant::now() + Duration::from_secs(2);
        while self.0.data.lock().unwrap().busy.contains(&Service::Chatgpt) && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

fn trace_log(
    root: &std::path::Path,
    s: Service,
    outcome: &str,
    trace: &Trace,
    e: Option<&anyhow::Error>,
) {
    diag::log(root, &diag::report(s.name(), outcome, trace, e));
}

pub fn selected(s: &Snapshot) -> Option<&Metric> {
    s.metrics.iter().find(|m| m.identity() == s.config.selected)
}
pub fn tray_percent(s: &Snapshot) -> Option<f64> {
    selected(s)
        .filter(|m| s.config.services[&m.service].enabled && m.current(s.config.interval))
        .and_then(|m| m.display_percent(s.config.remaining()))
}
pub fn tooltip(s: &Snapshot) -> String {
    match selected(s) {
        Some(m) => format!(
            "{}: {} / {}{}",
            m.display_value(s.config.remaining()),
            m.service.name(),
            m.label,
            if m.current(s.config.interval) {
                String::new()
            } else {
                format!(" [{}]", tr!("value.stale_tag"))
            }
        ),
        None => tr!("tray.pick"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout_preferences_persist_without_changing_monitoring_or_pin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::new(Some(dir.path().to_path_buf())).unwrap());
        let mut cfg = Config {
            selected: "claude:week".into(),
            ..Default::default()
        };
        cfg.services.get_mut(&Service::Claude).unwrap().enabled = true;
        let engine = Engine::new(store.clone(), cfg, false);
        engine.reorder(Service::Claude, 0);
        engine.visibility(Service::Claude, false);
        engine.appearance("dark".into(), 200);
        let saved = store.load().unwrap();
        assert_eq!(saved.service_order[0], Service::Claude);
        assert!(saved.hidden_services.contains(&Service::Claude));
        assert!(saved.services[&Service::Claude].enabled);
        assert_eq!(saved.selected, "claude:week");
        assert_eq!((saved.appearance.as_str(), saved.text_scale), ("dark", 200));
        engine.reset_layout();
        let saved = store.load().unwrap();
        assert_eq!(saved.service_order, Service::ALL);
        assert!(saved.hidden_services.is_empty());
        assert_eq!(saved.selected, "claude:week");
    }
    #[test]
    fn demo_pin_does_not_write_or_contact_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::new(Some(dir.path().to_path_buf())).unwrap());
        let engine = Engine::new(store, Config::default(), true);
        assert_eq!(engine.snapshot().metrics.len(), 7);
        engine.pin("claude:seven_day");
        engine.refresh_all();
        engine.general(300, false, true, false);
        assert_eq!(engine.snapshot().config.selected, "claude:seven_day");
        assert_eq!(tray_percent(&engine.snapshot()), Some(19.));
        assert!(!dir.path().join("settings.json").exists());
    }
    #[test]
    fn remaining_preference_is_saved_and_refreshes_display() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::new(Some(dir.path().to_path_buf())).unwrap());
        let engine = Engine::new(store.clone(), Config::default(), false);
        let revision = engine.snapshot().revision;
        engine.general(300, false, true, false);
        assert!(engine.snapshot().revision > revision);
        assert!(store.load().unwrap().show_remaining);
        let restarted = Engine::new(store.clone(), store.load().unwrap(), false);
        assert!(restarted.snapshot().config.show_remaining);
        restarted.general(300, false, false, true);
        assert!(!store.load().unwrap().show_remaining);
        assert!(store.load().unwrap().show_api_remaining);
    }
    #[test]
    fn tray_and_tooltip_agree_without_treating_unknown_as_remaining() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::new(Some(dir.path().to_path_buf())).unwrap());
        let engine = Engine::new(store, Config::default(), true);
        let mut s = engine.snapshot();
        assert_eq!(tray_percent(&s), Some(37.));
        assert!(tooltip(&s).contains(&tr!("value.used", p = 37)));
        s.config.show_remaining = true;
        assert_eq!(tray_percent(&s), Some(63.));
        assert!(tooltip(&s).contains(&tr!("value.left", p = 63)));
        let id = s.config.selected.clone();
        let m = s.metrics.iter_mut().find(|m| m.identity() == id).unwrap();
        m.label = "Long provider limit name ".repeat(10);
        assert!(tooltip(&s)
            .chars()
            .take(120)
            .collect::<String>()
            .contains(&tr!("value.left", p = 63)));
        let m = s.metrics.iter_mut().find(|m| m.identity() == id).unwrap();
        m.fetched -= chrono::Duration::seconds(1000);
        assert_eq!(tray_percent(&s), None);
        assert!(tooltip(&s).contains(&tr!("value.stale_tag")));
        let m = s.metrics.iter_mut().find(|m| m.identity() == id).unwrap();
        m.fetched = chrono::Utc::now();
        m.error = Some("offline".into());
        assert_eq!(tray_percent(&s), None);
        let m = s.metrics.iter_mut().find(|m| m.identity() == id).unwrap();
        m.error = None;
        m.percent = None;
        m.value = "Brak danych".into();
        assert_eq!(tray_percent(&s), None);
        assert!(!tooltip(&s).contains("100%"));
    }
    #[test]
    fn stale_data_never_counts_as_current() {
        let mut m = Metric::new(
            Service::Claude,
            "week",
            "Tydzien",
            "20%",
            Some(20.),
            "fixture",
        );
        m.fetched -= chrono::Duration::seconds(1000);
        assert!(!m.current(300));
        m.fetched = chrono::Utc::now();
        m.error = Some("offline".into());
        assert!(!m.current(300));
    }
}
