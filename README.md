# AI Gauge

Native Rust desktop app for monitoring AI usage limits and API balances in the system tray. Uses Slint with a software renderer; Python, Node.js, Qt, and a webview are not required.

Supports **Windows x64 (MSVC)** and **Linux x86-64**. macOS is not supported. The application interface is currently in Polish. See the [Polish user guide](README.pl.md) for detailed account setup and usage.

## Install a release

Download the file for your system from [Releases](https://github.com/BarMy49/ai-gauge-rust/releases):

- **Windows x64:** `AI-Gauge-Windows-x64.exe`. Run it directly; no installer is needed.
- **Fedora x86_64 / aarch64:** `ai-gauge-<version>-1.fc43.<arch>.rpm`. Install it with
  `sudo dnf install ./ai-gauge-*.rpm`; dnf pulls in the needed desktop libraries. Start
  **AI Gauge** from the app menu or run `ai-gauge`. Remove it with `sudo dnf remove ai-gauge`.
- **Other Linux (x86_64):** `AI-Gauge-x86_64.AppImage`. Make it executable
  (`chmod +x AI-Gauge-x86_64.AppImage`) and run it.

`SHA256SUMS.txt` lists the checksums of all files. Then install the CLIs described in
[Required CLI tools](#required-cli-tools).

## Clone and run

Install [Git](https://git-scm.com/) and [Rust through rustup](https://rustup.rs/), plus the prerequisites below. `rust-toolchain.toml` selects Rust 1.97.0 and the formatting/lint tools automatically. Keep `Cargo.lock` to use the tested dependency versions.

### Windows

Install **Build Tools for Visual Studio** with **Desktop development with C++**, including the MSVC x64 compiler and Windows SDK. Use the default `x86_64-pc-windows-msvc` Rust host. Restart your terminal after installation.

In PowerShell:

```powershell
git clone https://github.com/BarMy49/ai-gauge-rust.git
cd ai-gauge-rust
cargo run --locked --release -- --demo
```

The first compilation downloads dependencies and can take several minutes. The executable is `target\release\ai-gauge.exe`.

### Linux

Use a graphical desktop session. On Ubuntu 24.04 / Debian-based systems:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libfontconfig1-dev \
  libxkbcommon0 libxkbcommon-x11-0 libx11-6 libxcursor1 libxi6 libxrandr2 \
  libxcb-shape0 libxcb-xfixes0 dbus-x11 gnome-keyring
```

On Fedora:

```bash
sudo dnf install gcc gcc-c++ fontconfig-devel pkgconf-pkg-config \
  libxkbcommon libX11 libXcursor libXi libXrandr dbus-daemon gnome-keyring
```

Then:

```bash
git clone https://github.com/BarMy49/ai-gauge-rust.git
cd ai-gauge-rust
cargo run --locked --release -- --demo
```

The executable is `target/release/ai-gauge`. GNOME needs the **AppIndicator and KStatusNotifierItem Support** extension for the tray icon. KDE supports it directly. Without tray support the window stays available. A running, unlocked Secret Service (such as GNOME Keyring) is needed to remember API keys.

## First real launch

The demo uses temporary sample data and requires no accounts or network access at runtime. To use your own accounts, omit `--demo`:

```bash
cargo run --locked --release
```

Select a service, open **Konto i ustawienia**, sign in or enter the appropriate key, enable monitoring, and save. No `.env` file or configuration editing is required.

### Required CLI tools

The subscription trackers read usage through each provider's own command-line tool. **Install the CLI and sign in with it once** on the same computer and user account as AI Gauge:

| Tracker | CLI to install | Sign in once with |
| --- | --- | --- |
| ChatGPT / Codex | [Codex CLI](https://github.com/openai/codex) (`codex` on `PATH`) | `codex login`, or **Sign in with Codex** in the app |
| Claude Code / Claude | [Claude Code](https://code.claude.com/docs/en/setup) | `claude auth login`, or **Sign in with Claude Code** in the app |

The sign-in buttons open a terminal window running that command, and the app notices the new sign-in by itself. AI Gauge reads these sign-ins (`~/.codex`, `~/.claude/.credentials.json`) and never writes Claude Code's file.

How each tracker reads usage:

- **Claude:** the access token from Claude Code's sign-in is sent to the same address Claude Code's `/usage` uses. That address answers HTTP 429 when asked often, so background reads ask at most every 5 minutes and wait as long as the server says after a 429; meanwhile the last reading is shown with its time and the reason. **Refresh** always asks again (at most once a minute). Claude Code's token runs out a few hours after Claude Code was last used. With **Renew the Claude Code sign-in automatically** on (the default), the app then runs `claude -p` once in the background with settings, tools and MCP switched off, which makes Claude Code renew its own sign-in; this sends one very short message to Claude Haiku.
- **ChatGPT / Codex:** the app starts `codex app-server` (or the official helper downloaded from OpenAI's releases when the CLI is not installed) and asks it for the account and its rate limits. It uses the Codex CLI's own sign-in in `~/.codex`; a private sign-in made by AI Gauge before 4.1 is still used when it is the only one.

When something fails, the service page says what happened and why, and **Show details** lists every step with the server's answer, ready to copy into a bug report. The same reports go to `logs/ai-gauge.log` in the app's data folder (**Open log folder**). Tokens and keys are never included.

To test every tracker from a terminal, run `ai-gauge --check`. It refreshes each service once and prints the readings, plus the full report for anything that failed (no keys or tokens).

### Languages

The app is available in English and Polish and follows the system language by default; **Settings → Language** changes it. Texts live in flat JSON files ([`locales/en.json`](locales/en.json), [`locales/pl.json`](locales/pl.json)). To add a language without rebuilding, click **Open language folder**, copy `en.json.template` to e.g. `de.json`, translate the values (keep `{placeholders}`), and restart the app. A file with the name of a built-in language overrides single texts. Missing keys fall back to English. `--lang <code>` picks a language for one run.

| Service | Required access |
| --- | --- |
| ChatGPT / Codex | ChatGPT sign-in; displays the account's Codex limits |
| OpenAI API | Organization admin API key for cost reports |
| DeepSeek API | Standard API key for balance reads |
| Claude | Claude Code signed in on this computer (preferred), or browser sign-in to the usage panel |
| Anthropic API | Organization admin API key for cost reports |

If Claude Code is signed in on this computer, Claude limits are read through its sign-in. claude.ai blocks background browser reads with a Cloudflare check, so the browser route is only a fallback. The fallback Claude sign-in opens an ordinary browser window without automation, so "Continue with Google" works. The DeepSeek page also shows whether peak or off-peak prices apply right now and the peak hours in your own time zone; the schedule is read once a day from DeepSeek's pricing page. Under **Settings**, a separate option shows how much of the reference amount is left for the DeepSeek balance and the OpenAI/Anthropic budgets.

Browser sign-in needs a system installation of Edge, Chrome, or Chromium; if the browser chosen in settings is not installed, any installed one is used. They use separate browser profiles; Flatpak browsers are not detected automatically. ChatGPT sign-in uses Codex CLI from `PATH`, or downloads the official authentication helper on demand. Initial download and sign-in require internet access. The app does not send generation prompts. Provider page changes can break browser integrations.

Closing the window hides it in the tray; use the tray menu or the application's exit button to quit. Windows may put the icon in the hidden-icons area.

Settings and browser sessions are stored in the OS application data directory. API keys are stored in Windows Credential Manager or Linux Secret Service when requested. To choose a data directory:

```bash
cargo run --locked --release -- --data-dir ./local-data
```

Do not commit or share that directory: browser and Codex profiles contain login sessions. See the [Polish guide](README.pl.md) for logout, budget calculations, and authentication details.

## Checks and builds

```bash
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked --release
cargo run --locked --release -- --smoke-test
```

The smoke test opens the GUI with offline sample data and exits after three seconds. On headless Linux, install `xvfb` and `xauth`, then run:

```bash
dbus-run-session -- xvfb-run -a target/release/ai-gauge --smoke-test
```

[GitHub Actions](.github/workflows/build.yml) runs formatting, tests, Clippy, release builds, and GUI startup checks on Windows and Ubuntu for pushes and pull requests. Successful runs upload executable artifacts. The UI, icons, and page adapter are embedded, so source assets need not accompany the executable. Linux executables still require the desktop libraries listed above.

### Releasing

1. Bump `version` in `Cargo.toml`.
2. Add a `## <version> — <date>` section to [CHANGELOG.md](CHANGELOG.md) describing every change.
3. Push a tag `v<version>`. The [Release workflow](.github/workflows/release.yml) refuses to build without a changelog section, then publishes that section as the release notes together with the files.

Editing `CHANGELOG.md` on `master` later updates the notes of existing releases automatically.

## Troubleshooting

- **Cargo not found:** restart the terminal after installing rustup and check that its Cargo bin directory is on `PATH`.
- **Missing link.exe or Windows SDK:** install the C++ Build Tools components above and use the MSVC Rust toolchain.
- **Fontconfig or linker errors on Linux:** install the build prerequisites above, including `pkg-config` and Fontconfig development headers.
- **Window cannot open:** use a graphical desktop session, or the headless smoke-test command.
- **Key storage fails:** unlock/start your desktop keyring, or enter the key for the current session without enabling storage.
- **App already running:** restore the existing window from its tray icon or quit that instance first.
- **Build runs out of memory:** retry with `cargo build --locked --release -j 2`.

The [validation notes](VALIDATION.md) describe previous checks and integration limitations. Offline tests do not verify live provider accounts.

## License

Application source: [MIT](LICENSE). Slint and other dependencies retain their own licenses; see [THIRD-PARTY.md](THIRD-PARTY.md), the [Slint royalty-free license](licenses/LicenseRef-Slint-Royalty-free-2.0.md), the [Slint software license](licenses/LicenseRef-Slint-Software-3.0.md), and [GPL-3.0](licenses/GPL-3.0-only.txt).
