# Changelog

Every release on GitHub uses the section for its version from this file as its
release notes. Add a section here before tagging a new version.

## 4.0.4 — 2026-12-18

### Changed
- **DeepSeek prices by the hour, as a chart.** The DeepSeek page now opens with a panel that
  shows the price of every hour of the next 7 days as a bar chart, in your own time zone,
  starting today. Off-peak hours are green bars and peak hours are red bars. Because peak only
  costs twice as much, the cheapest hours reach half the chart's height and the dearest reach
  the full height, with `1×` and `2×` (of the off-peak price) marked on the left, so the
  difference is easy to see at a glance.
- The chart scrolls sideways: drag it, or use the scroll bar under it, to see later days. It
  opens a few hours before the current time, and a dark line marks the current minute. Each
  day starts with a line and its name (Today, Tomorrow, then for example "Sat 19.12"), and the
  hours are labelled every 6 hours.
- Above the chart, one line says what the hour under the mouse costs, for example
  "Today 10:00–11:00: peak price, 2× the off-peak price". Without the mouse on the chart it
  describes the current hour. In time zones that are a half hour off UTC, an hour that is only
  partly peak gets a bar in between and says for how many minutes peak prices apply.
- The panel's heading still says whether peak or off-peak prices apply now ("Peak hours now"
  is now red to match the chart) and when that changes next. The note that weekends and Chinese
  public holidays are off-peak all day is under the chart, followed by where the schedule
  came from.
- The old "Peak and off-peak hours" card at the bottom of the DeepSeek page is gone, together
  with its text list of peak hours, which the chart replaces.

## 4.0.3 — 2026-12-17

### Added
- **DeepSeek peak and off-peak hours.** The DeepSeek page has a new card that says whether
  peak or off-peak prices apply right now, when that changes next (for example "Next change:
  tomorrow 02:00 (in 9 h 13 min)"), and the peak hours of the week converted to your own time
  zone, so `01:00–04:00 and 06:00–10:00 UTC` shows as `02:00–05:00, 07:00–11:00` in Poland in
  winter. The DeepSeek tile on the overview shows "Peak hours now" or "Off-peak now" next to the
  balance. DeepSeek charges twice the off-peak price at peak, Monday to Friday; weekends are
  off-peak all day.
- **The schedule updates itself.** While DeepSeek is monitored, the app reads DeepSeek's official
  pricing page (`api-docs.deepseek.com/quick_start/pricing`) once a day and keeps the result in
  `deepseek-peak.json`, so if DeepSeek moves its peak hours the app follows without a new
  release. If the page can't be read, or no longer states the hours in a way the app
  recognises, it keeps the last schedule it read (or the built-in one from December 2026) and
  writes the reason to the log. The card says where its schedule came from and when it was
  checked.
- OpenAI and Anthropic API prices don't depend on the time of day, so they get no such card.
- Known limit: Chinese public holidays are off-peak all day, but the app doesn't know their
  dates, so on those days it may still say peak. The card says so.

## 4.0.2 — 2026-12-05

### Fixed
- **Claude stuck on "Dane nieaktualne – odśwież" and Refresh doing nothing.** Two causes:
  - Claude's usage address limits frequent requests (HTTP 429). The app then kept showing
    the last reading, which after 11 minutes counted as out of date, and **Odśwież** went
    through the same 5-minute wait and 429 pause, so it returned the same old reading and
    even reported "Aktualne". Now the status line says exactly what is happening (for example
    "Claude is limiting requests (HTTP 429). Showing the reading from 10:42; next try at
    11:05"), and **Refresh** always asks Claude again, at most once a minute.
  - Claude Code's sign-in token runs out a few hours after Claude Code was last used, and only
    Claude Code renews it. That is why the gauge worked while Claude Code was in use and went
    stale when idle. The app now has Claude Code renew it: it runs `claude -p` once in the
    background, with settings, hooks, tools and MCP servers switched off and nothing saved. This
    sends one very short message to Claude Haiku, at most once every few hours. It can be
    switched off with **Renew the Claude Code sign-in automatically**. The app still never
    writes Claude Code's sign-in file itself.
- **ChatGPT / Codex ignored `codex login`.** The app kept its own separate sign-in inside its
  data folder, so signing in with the Codex CLI in a terminal (as the help text said) did not
  count. It now uses the Codex CLI's own sign-in in `~/.codex`. A private sign-in made by an
  older version is still used when it is the only one. The installed Codex CLI is now
  preferred over the downloaded helper.
- Refresh on a service page refreshes only that service. Refreshing a service whose monitoring
  is off, or one that is still busy, now says so instead of doing nothing.

### Added
- **English.** The whole app, tray menu and `--check` output are available in English and
  Polish. By default the app follows the system language; **Settings → Language** changes it.
- **Languages from JSON files.** All texts live in `locales/en.json` and `locales/pl.json`. New
  languages can be added without rebuilding: **Open language folder** creates
  `en.json.template`; copy it to e.g. `de.json`, translate it and restart. Missing texts fall
  back to English. `--lang <code>` picks a language for one run.
- **Sign-in through the official CLIs.** **Sign in with Claude Code** and **Sign in with Codex**
  open a terminal window running `claude auth login` or `codex login` (`codex login
  --device-auth` for **Sign in with a code**) and continue by themselves once the new sign-in is
  saved. The command is also shown in the app, in case no terminal window can be opened. The
  old Claude browser window is still available under "Without Claude Code".
- **Detailed status and bug-report details.** Every read records its steps: which sign-in was
  used and when its token expires, each request with its HTTP status, `retry-after` and the
  server's message, what Codex answered, Codex's own error output, and how long each step took.
  The service page shows what went wrong in plain words; **Show details** shows the full report
  with **Copy details**. Reports also go to `logs/ai-gauge.log` in the data folder (**Open log
  folder**). Tokens, keys and the home folder path are removed from every report.
  `ai-gauge --check` prints the same report for anything that failed and writes it to the log.
- Network errors say whether the server could not be reached, timed out or failed otherwise,
  with the underlying reason. API errors include the server's own message.

### Changed
- "Zaloguj w przeglądarce" is now **Sign in with Claude Code** / **Zaloguj przez Claude Code**,
  and "Zaloguj się z ChatGPT" is **Sign in with Codex** / **Zaloguj przez Codex**.
- "Wyloguj konto" is now **Disconnect**. It no longer signs the Codex CLI out when the sign-in
  is shared with it, and never touches Claude Code's sign-in.
- After HTTP 429 without a stated wait, Claude is asked again after 10 minutes instead of 15.

## 4.0.1 — 2026-11-28

### Fixed
- **ChatGPT / Codex sign-in on ARM computers.** Without Codex CLI installed, the app
  downloaded OpenAI's x86_64 sign-in helper even on arm64 Linux, where it cannot run.
  It now downloads the helper built for the computer's processor: aarch64 or x86_64 on
  Linux, and arm64 or x64 on Windows.
- A wrong-processor helper saved by an older version is no longer used. Click
  **Zaloguj się z ChatGPT** once and the right one is downloaded.

## 4.0.0 — 2026-11-28

### Changed
- **New look for the whole window.** The app has its own light and dark color theme
  that matches the tray icon (mint accent on deep navy), instead of the plain gray
  system style.
  - **Przegląd** shows each service as a card with a colored badge, the value in large
    type, a usage bar and a status dot (green: fresh data, amber: stale, gray: none).
    Cards sit in two columns when the window is wide enough and in one column otherwise.
  - The sidebar has icons, a highlighted current page, the app version and
    **Schowaj do tray** at the bottom. Narrow windows keep the compact top bar.
  - Service pages switch between **Limity** and **Konto i ustawienia** with tabs.
    Each limit is a card; the pinned one carries a "Na ikonie tray" label.
    Sign-out and key removal sit in their own section in red.
  - **Ustawienia** is split into cards. Theme and text size are picked with
    segmented buttons, on/off options use switches with their explanation underneath.
  - **Dostosuj usługi** uses compact rows with a drag handle, a visibility switch
    and arrow buttons.
  - **O aplikacji** shows the app icon, version, license and the small Slint badge.
  - Status messages appear in a bar at the bottom of the window instead of between
    the page content.
- Every feature, option and keyboard shortcut works as before.

### Fixed
- Moving a service reported "pozycja N z 6" although there are 5 services. It now
  counts the real number of services.

## 0.3.2 — 2026-11-27

### Fixed
- **Claude Code no longer runs into "HTTP 429: limit zapytań".** Claude limits were
  requested at every refresh (every 60 seconds with a short interval), which the
  Claude usage service rejects as too frequent. The app now asks at most once every
  5 minutes, whatever the refresh interval is.
- After a 429 the app waits as long as Claude asks (`Retry-After`), or 15 minutes if
  Claude does not say, instead of retrying every refresh.

### Changed
- The last successful Claude reading is saved in the app's data folder
  (`claude-usage.json`) and shown while the app waits, together with the time it
  was read. It survives restarts, so the Claude tile no longer drops to
  "Brak odczytanych limitów" after a rate limit.
- **O aplikacji** shows the real version of the build (taken from `Cargo.toml`)
  instead of a fixed "0.3".
- The #MadeWithSlint badge on **O aplikacji** is now small instead of filling the page.

### Upgrade notes
- Close any older copy of AI Gauge before starting this one. Older copies keep asking
  Claude every refresh and prolong the rate limit for the whole account.

## 0.3.1 — 2026-11-27

### Added
- Trackers read usage through the providers' own command-line tools:
  - **ChatGPT / Codex** through Codex CLI (`codex login`).
  - **Claude Code / Claude** through Claude Code's sign-in (`claude`, then `/login`).
    The sign-in is only read, never changed.
- `ai-gauge --check` refreshes every tracker once and prints each reading or error
  (no keys or tokens). On Windows the report appears in the terminal that started it.
- README section **Required CLI tools** explains what to install and sign in with.
- Fedora releases are **.rpm packages** (`ai-gauge-<version>-1.fc43.<arch>.rpm`) for
  x86_64 and aarch64. Install with `sudo dnf install ./ai-gauge-*.rpm`; dnf pulls in
  the desktop libraries, and the app appears in the app menu with its icon.

### Changed
- Codex limit windows read naturally ("5 h", "7 dni", "30 dni") instead of minutes
  ("43200 min").
- ChatGPT's in-app help describes the Codex CLI route.
- Fedora aarch64 builds run on GitHub's native ARM runner instead of emulation.
- Rebuilding a release replaces its files instead of mixing old and new ones.

### Removed
- **Gemini** is removed completely: tracker, browser sign-in, settings and docs.
  Settings files from older versions that still mention Gemini load normally.

## 0.3.0 — 2026-11-27

### Fixed
- **Browser sign-in for Claude and Google works again.** The sign-in window was
  started with Chrome's remote debugging enabled, so Chrome reported itself as
  automated and Google refused the sign-in (including "Continue with Google" on
  claude.ai). Sign-in now opens an ordinary browser window.
- If the browser chosen in settings (for example Edge) is not installed, any
  installed Chrome, Chromium or Edge is used instead of failing.
- When claude.ai answers background reads with a Cloudflare check, the app says so
  instead of "Brak liczników".

### Added
- Claude limits can be read through Claude Code's sign-in, which avoids the
  Cloudflare check on claude.ai.
- New option in **Ustawienia**: show how many percent of the reference amount is
  **left** for currency-metered APIs (DeepSeek balance, OpenAI and Anthropic
  budgets), separate from the option for subscription limits. Over budget shows 0%.
- Release workflow building a Windows .exe, Fedora x86_64 and aarch64 packages and
  an x86_64 AppImage, published with SHA256 checksums.
