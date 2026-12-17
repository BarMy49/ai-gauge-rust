#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
mod auth_client;
mod browser;
mod claude_code;
mod codex;
mod diag;
mod engine;
mod i18n;
mod icon;
mod model;
mod peak;
mod providers;
mod store;
mod terminal;
mod tray;
mod ui;
use anyhow::Result;
use std::{path::PathBuf, sync::Arc};

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let smoke = args.iter().any(|a| a == "--smoke-test");
    let visual = args.iter().any(|a| a == "--visual-test");
    let demo = smoke || visual || args.iter().any(|a| a == "--demo");
    let hidden = args.iter().any(|a| a == "--hidden");
    let root = args
        .windows(2)
        .find(|a| a[0] == "--data-dir")
        .map(|a| PathBuf::from(&a[1]));
    let temp = if demo {
        Some(tempfile::tempdir()?)
    } else {
        None
    };
    let store = Arc::new(store::Store::new(
        temp.as_ref().map(|p| p.path().to_path_buf()).or(root),
    )?);
    for problem in i18n::load_folder(&store.root) {
        diag::log(&store.root, &format!("Language file skipped: {problem}"));
    }
    if let Some(lang) = args.windows(2).find(|a| a[0] == "--lang") {
        i18n::set(&lang[1]);
    } else {
        // Before settings load, so a settings error is shown in the right language.
        let saved = std::fs::read(store.root.join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["language"].as_str().map(str::to_owned))
            .unwrap_or_default();
        i18n::set(&saved);
    }
    if args.iter().any(|a| a == "--check") {
        return check(store);
    }
    let _lock = store.lock()?;
    let mut config = store.load()?;
    if visual {
        if let Some(value) = args.windows(2).find(|a| a[0] == "--theme") {
            config.appearance = value[1].clone();
        }
        if let Some(value) = args.windows(2).find(|a| a[0] == "--text-scale") {
            config.text_scale = value[1].parse().unwrap_or(100);
        }
        config.validate()?;
    }
    if !demo {
        peak::load(&store.root);
    }
    let engine = engine::Engine::new(store, config, demo);
    if visual {
        if let Some(value) = args.windows(2).find(|a| a[0] == "--scenario") {
            engine.visual_fixture(&value[1]);
        }
    }
    if smoke {
        let quit = engine.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            quit.quit();
        });
    }
    ui::run(engine, hidden)?;
    Ok(())
}
/// `ai-gauge --check`: refresh every tracker once and print the result,
/// with the full technical report for anything that failed. Prints labels,
/// percentages and errors only, never keys or tokens.
fn check(store: Arc<store::Store>) -> Result<()> {
    use std::io::Write;
    // The release build is a GUI program; show the report in the terminal
    // that started it.
    #[cfg(windows)]
    unsafe {
        winapi::um::wincon::AttachConsole(winapi::um::wincon::ATTACH_PARENT_PROCESS);
    }
    let config = store.load()?;
    let root = store.root.clone();
    let engine = engine::Engine::new(store, config.clone(), false);
    let mut out = std::io::stdout().lock();
    let mut failed = false;
    for s in config.service_order.iter().copied() {
        let cfg = &config.services[&s];
        let cli = match s {
            model::Service::Claude => claude_code::available(),
            _ => false,
        };
        if !cfg.enabled && !cli {
            writeln!(out, "{}: {}", s.name(), tr!("check.skipped"))?;
            continue;
        }
        let mut trace = diag::Trace::new();
        match engine.read_now(s, &mut trace) {
            Ok(reading) => {
                writeln!(out, "{}: OK", s.name())?;
                for m in &reading.metrics {
                    writeln!(out, "  {}", m.line(config.interval, config.remaining()))?;
                }
                if let Some(note) = &reading.note {
                    writeln!(out, "  ! {note}")?;
                    let report = diag::report(s.name(), note, &trace, None);
                    diag::log(&root, &report);
                    writeln!(out, "{report}")?;
                }
            }
            Err(e) => {
                failed = true;
                writeln!(out, "{}: {} {e}", s.name(), tr!("check.error"))?;
                let report = diag::report(s.name(), &e.to_string(), &trace, Some(&e));
                diag::log(&root, &report);
                writeln!(out, "{report}")?;
            }
        }
    }
    engine.shutdown();
    if failed {
        std::process::exit(2);
    }
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        if std::env::args().any(|a| a == "--smoke-test" || a == "--visual-test") {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        ui::error(&format!("{error:#}"));
    }
}
