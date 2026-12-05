//! Finding the official CLIs and running their sign-in in a terminal window,
//! where the person can see and answer what the CLI asks.
use crate::{diag::Trace, tr};
use anyhow::{bail, Result};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

/// The CLI on PATH, or in the places its installers use when PATH was not
/// updated for programs started from the desktop.
pub fn find_cli(name: &str) -> Option<PathBuf> {
    if let Ok(p) = which::which(name) {
        return Some(p);
    }
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    let mut candidates = vec![
        home.join(".local/bin").join(&exe),
        home.join(format!(".{name}/local")).join(&exe),
        home.join(".npm-global/bin").join(&exe),
        home.join(".bun/bin").join(&exe),
    ];
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            candidates.push(
                PathBuf::from(appdata)
                    .join("npm")
                    .join(format!("{name}.cmd")),
            );
        }
    } else {
        candidates.push(PathBuf::from("/usr/local/bin").join(name));
        candidates.push(home.join(".volta/bin").join(name));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// The command as a person would type it, for messages.
pub fn display(program: &Path, args: &[&str]) -> String {
    let name = program
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    std::iter::once(name)
        .chain(args.iter().map(|a| a.to_string()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(not(windows))]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Opens a terminal window running `program args`. The window stays open
/// if the command fails so its message can be read. Returns the window's
/// process when it can be followed.
pub fn open(
    program: &Path,
    args: &[&str],
    env: &[(&str, OsString)],
    trace: &mut Trace,
) -> Result<Option<Child>> {
    #[cfg(windows)]
    let opened = {
        use std::os::windows::process::CommandExt;
        // cmd /s /c "<line>" strips exactly the outer quotes, so the program
        // path can hold spaces. `|| pause` keeps a failed sign-in readable.
        let line = format!("\"\"{}\" {} || pause\"", program.display(), args.join(" "));
        let mut cmd = Command::new("cmd.exe");
        cmd.raw_arg("/d /s /c").raw_arg(&line);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE
        trace.step(format!("Opening a console window: cmd.exe /d /s /c {line}"));
        match cmd.spawn() {
            Ok(child) => Ok(Some(child)),
            Err(e) => Err(anyhow::anyhow!(tr!("terminal.failed", error = e))),
        }
    };
    #[cfg(not(windows))]
    let opened = (|| {
        let script = format!(
            "{} || {{ echo; printf '%s' {}; read -r _; }}",
            std::iter::once(program.display().to_string())
                .chain(args.iter().map(|a| a.to_string()))
                .map(|a| sh_quote(&a))
                .collect::<Vec<_>>()
                .join(" "),
            sh_quote(&tr!("terminal.press_enter")),
        );
        let mut candidates: Vec<(String, Vec<String>)> = vec![];
        if let Some(t) = std::env::var_os("TERMINAL").filter(|t| !t.is_empty()) {
            candidates.push((t.to_string_lossy().into_owned(), vec!["-e".into()]));
        }
        for (name, flags) in [
            ("ptyxis", vec!["--new-window", "--"]),
            ("gnome-terminal", vec!["--wait", "--"]),
            ("kgx", vec!["--"]),
            ("konsole", vec!["-e"]),
            ("xfce4-terminal", vec!["--disable-server", "-x"]),
            ("mate-terminal", vec!["-x"]),
            ("tilix", vec!["-e"]),
            ("kitty", vec![]),
            ("alacritty", vec!["-e"]),
            ("foot", vec![]),
            ("wezterm", vec!["start", "--"]),
            ("x-terminal-emulator", vec!["-e"]),
            ("xterm", vec!["-e"]),
        ] {
            candidates.push((name.into(), flags.into_iter().map(String::from).collect()));
        }
        let mut tried = vec![];
        for (name, flags) in candidates {
            let Ok(path) = which::which(&name) else {
                continue;
            };
            let mut cmd = Command::new(&path);
            cmd.args(&flags)
                .args(["sh", "-c", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for (k, v) in env {
                cmd.env(k, v);
            }
            trace.step(format!(
                "Opening a terminal: {} {} sh -c <{}>",
                path.display(),
                flags.join(" "),
                display(program, args)
            ));
            match cmd.spawn() {
                Ok(mut child) => {
                    // A terminal that rejects its options exits at once.
                    std::thread::sleep(Duration::from_millis(1200));
                    match child.try_wait() {
                        Ok(Some(status)) if !status.success() => {
                            trace.step(format!(
                                "{name} exited at once with {status}; trying the next terminal"
                            ));
                            tried.push(name);
                            continue;
                        }
                        Ok(Some(_)) => return Ok(None),
                        _ => return Ok(Some(child)),
                    }
                }
                Err(e) => {
                    trace.step(format!("{name} could not start: {e}"));
                    tried.push(name);
                }
            }
        }
        trace.step(format!(
            "No usable terminal found (tried: {})",
            tried.join(", ")
        ));
        bail!(tr!("terminal.none", command = display(program, args)))
    })();
    opened
}

/// Runs a command without a window and waits up to `limit`, returning
/// `(exit code, stdout, stderr)`.
pub fn run_hidden(
    program: &Path,
    args: &[&str],
    dir: &Path,
    remove_env: &[&str],
    limit: Duration,
) -> Result<(Option<i32>, String, String)> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in remove_env {
        cmd.env_remove(k);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn()?;
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = Vec::new();
            if let Some(p) = pipe {
                let _ = std::io::Read::read_to_end(&mut std::io::Read::take(p, 64 * 1024), &mut s);
            }
            String::from_utf8_lossy(&s).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as _));
    let err = read(child.stderr.take().map(|p| Box::new(p) as _));
    let until = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    match status {
        Some(s) => Ok((s.code(), out, err)),
        None => bail!(
            "{} did not finish within {} s and was stopped",
            display(program, args),
            limit.as_secs()
        ),
    }
}
