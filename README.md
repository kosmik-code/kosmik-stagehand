# Kosmik Stagehand

**Your stream software, started for you when OBS opens.**

You open OBS, and Stagehand starts the rest: Streamer.bot, Speaker.bot, StreamLinkr, and whatever else you add, one after another, each one only when the previous one is ready. It sits in the tray and waits, so you don't have to remember anything before going live.

![The Stagehand status board](docs/status-board.png)

- **Any program you want.** Pick Streamer.bot, Speaker.bot, StreamLinkr, Kosmik Voice or Kosmik Layouts from the presets, or add any other program with **Browse…**.
- **Started in order.** Programs that are already running are left alone, and one that fails to start doesn't hold up the rest.
- **A real status board.** See what's running, for how long, and what went wrong, with Start, Restart and Close for each program.
- **A pre-flight check** before you go live: OBS, its WebSocket server, Discord, free disk space, internet, and your programs.
- **Your choice when OBS closes:** leave everything open, close what Stagehand opened, or ask you.
- **Administrator launches** for programs that need them, such as StreamLinkr.
- **Out of your way.** Programs that only need to be running can start minimized, or hidden from the screen and the taskbar; **Show** on the status board brings them back.
- **Profiles** for different setups (streaming, recording only, testing), switchable from the page, the tray or a hotkey, and **Stream Deck hooks** so one button does it.
- **Web pages too.** A profile can open pages after its programs, such as your Twitch dashboard or the chat pop-out.
- **Skip once.** Opening OBS just to fix a scene? Tick *Don't start the programs next time OBS opens* in the tray or on the page.

The page is in Spanish or English and comes in three looks (Studio, Daylight, Pixel), shared with [Kosmik Voice](https://github.com/kosmik-code/kosmik-voice) and [Kosmik Layouts](https://github.com/kosmik-code/kosmik-layouts).

## What you need

- Windows 10 or 11.
- OBS, any version: Stagehand only watches for its program. (The pre-flight check's WebSocket test needs OBS 28 or newer.)

## Install

1. Download **`Kosmik-Stagehand_…_x64-setup.exe`** from the [latest release](https://github.com/kosmik-code/kosmik-stagehand/releases/latest) and run it. No admin rights needed.
2. Windows may say *"Windows protected your PC"*, because the installer isn't signed yet. Press **More info → Run anyway**.
3. The control page opens in your browser. Stagehand now lives in the tray, next to the clock: click its icon to open the page again, right-click it to *Start everything*, choose the profile, quit, or stop it starting with Windows.

It's tiny: about a 2.5 MB download, and a few MB of memory while it waits in the tray. It starts with Windows, so it's already waiting when you open OBS. To build and launch it yourself, see [Run from source](#run-from-source).

## Set it up

1. **Add your programs.** On the **Programs** tab, press **Add program**, then pick a preset or choose *Another program…* and press **Browse…** to find its `.exe`. Presets find the program by themselves when it's installed in the usual place. Press **Add** and it joins the active profile. The **In Stream** chip on each program (named after your active profile) says whether that profile starts it.
2. **Say when each one is ready.** Under **Advanced options**, choose what to wait for:
   - **The process is up** (the usual choice)
   - **A port answers** (for example Streamer.bot's WebSocket port)
   - **A web address answers** (for the Kosmik pages)
   - **A few seconds** (for programs with no better signal)

   Each has a time limit. The next program starts when this one is ready, or when it gives up. Drag a program by its handle, or use the arrows, to change the order.
   **Start window** sets how it opens: *Normal*, *Minimized* (in the taskbar, without taking the focus) or *Hidden* (not even in the taskbar).
3. **Let it open OBS too, if you like.** Under **Settings**, set the OBS program. Then the tray's *Start everything* opens OBS first and starts the rest when OBS is up.
4. **Choose what happens when OBS closes.** Under **Settings**: *Leave everything running*, *Close the programs Stagehand started*, or *Ask me* (the page asks, and if you don't answer, they stay open). Any program can choose otherwise in its own settings.
5. **Optionally, add profiles.** A profile is a set of programs. Keep *Stream* for everything and add, say, *Recording only* with the programs you need for that.
6. **Optionally, add pages.** Under the program list, **Pages to open** takes one web address per line (`https://` only). They open in your default browser after the profile's programs, when OBS opens or you press *Start everything*.

Then run the **Pre-flight** check once, and open OBS: the status board shows each program starting.

## Good to know

- **Skipping one OBS session.** *Don't start the programs next time OBS opens* (tray menu or Status tab) lets the next OBS opening pass without starting anything, then switches itself off. It isn't saved, so quitting Stagehand also clears it.
- **Programs that also start with Windows.** If a program is set to start with Windows by itself, the pre-flight check warns you, since Stagehand would start it anyway. The Kosmik Voice and Kosmik Layouts presets start them with `--autostart`, so they go straight to the tray without opening their page.
- **Starting Stagehand while OBS is already open doesn't start anything.** Stagehand acts when OBS opens, or when you press *Start everything* / *Start the programs*. Nothing happens behind your back at launch.
- **Automatic closing.** When OBS closes (or you press *Stop all*), Stagehand closes only what it opened during this OBS session, newest first.
- **Closing a program.** Stagehand asks the program to close as if you clicked its X. If it's still running a few seconds later, or has no window (tray apps such as Kosmik Voice and Kosmik Layouts), Stagehand asks it to quit the way Windows does when you sign out. A program that is showing a question, such as "save changes?", is left for you to answer. If a program stays open, the status board offers a one-time **Force close…** with confirmation. **Force it closed if it doesn't close in time** is a separate per-program setting. Force-closing can lose unsaved changes.
- **Minimized and hidden programs.** Many programs ignore a request to start minimized, so for the first moments after starting one, Stagehand minimizes or hides its windows as they appear. Restoring one by hand soon after it starts may need a second try. A hidden program comes back with **Show** on the status board (or its own tray icon, if it has one), and before Stagehand closes it. If it's still open when you quit Stagehand, it comes back minimized, so nothing is left out of reach. Only programs Stagehand starts are affected; ones that were already running are left as they are.
- **Launch failures.** A program that can't start is marked as failed and the rest still start. Standard launches can retry once. Elevated launches get one attempt per start request.
- **Crash restart is opt-in and limited.** For a program you trust with it, Stagehand can start it again if it crashes while OBS is open: at most three times per OBS session, then it stops and says so. Note that a program you close yourself looks the same as a crash, so it would be started again.
- **A launcher that hands off counts as running.** Some programs start a second process and quit. Stagehand then treats the program as already running: it is not closed when OBS closes, and not restarted.
- **Administrator launches.** In the program editor, enable **Run as administrator** for an app such as StreamLinkr. Approve Kosmik Stagehand in the Windows prompt. Stagehand can then ask that program to close when OBS exits or when you select **Close** on the status board.
- **Stagehand never edits other programs' settings or files.**
- **The pre-flight check never changes anything.** It looks at OBS, its WebSocket server, Discord, free disk space, the internet and your programs. It reads only whether the OBS WebSocket server is on and on which port; the password is never read.
- **Hotkeys:** **Ctrl+Alt+Shift+S** starts everything. *Stop all* and *Next profile* are off until you set them, on the **Settings** tab, where you can also change or turn off *Start everything*. (Kosmik Layouts already uses Ctrl+Alt+Shift+L and N, and Kosmik Voice Ctrl+Alt+Shift+H; the page tells you if a combination is taken.) A Stream Deck's *Hotkey* action can press them.
- **Stream Deck hooks:** the **Settings** tab lists a web address per action (start everything, start the programs, stop all, pre-flight, restart one program, switch profile). In Stream Deck, use *System › Website* with *Access in background*, so the button doesn't open a browser tab. The addresses contain a secret code, which the page hides so it's safe to show on stream (**Copy** still copies the whole address); if one leaks, press **Make new addresses** and the old ones stop working. Since these addresses act on a simple visit, don't open them in a browser window yourself.
- **Quitting Stagehand closes nothing.** It also never closes programs when it quits or when Windows shuts down.
- **Which programs it knows about:** the ones in the profile you picked, plus a collapsed *Other programs* list for the rest. Switched-off programs are never started.
- **Settings** live in `%APPDATA%\Kosmik Stagehand`. Uninstalling keeps them unless you tick *Delete the application data*.
- **Updates:** the tray menu shows *Install update* when there's a new version, and the page shows a banner. One click installs it and Stagehand restarts by itself; your programs and settings are kept.

## Status

This is an early version that does one thing well. Things it doesn't do yet: backing up your OBS and Streamer.bot settings before a stream, actions when you actually go live or end the stream, and one combined log across all your programs. Ideas are welcome in the issues.

---

## Technical details

### How it works

- **Watching for OBS.** Every second Stagehand reads the Windows process list and looks for `obs64.exe`, `obs32.exe` or `obs.exe`. An OBS that opens while Stagehand is running starts the active profile, unless Stagehand is the one that just started OBS.
- **Starting a program.** Standard launches use `CreateProcessW`. For **Run as administrator**, Windows approves a Stagehand helper that starts one configured program and handles close requests for its child over a local named pipe. If launched elevated itself, Stagehand restarts with the Windows desktop's permissions before serving its control page.
- **Start window.** *Minimized* and *Hidden* programs start with `SW_SHOWMINNOACTIVE`. Programs that ignore it are watched for up to 60 seconds after the start (10 seconds after their first window): each main window that shows up is minimized (`SW_MINIMIZE`) or hidden (`SW_HIDE`), at most three times per window. Stagehand remembers the windows it hid: **Show** restores them and brings the first to the front. Before a close, after an update and on quitting, they come back minimized. For administrator programs, the elevated helper does all of this.
- **Ready checks.** Stagehand can check the process list, connect to a local TCP port, request a web address or wait a fixed amount of time. Each program has a time limit.
- **Already running.** A program whose file is already in the process list is never started again; Stagehand adopts it and shows it as running. If a program's tracked process disappears but another process runs the same file, Stagehand follows the new one and treats the program as already running, not as one it started.
- **Closing.** Stagehand posts `WM_CLOSE` to the program's visible main windows, never to hidden helper or tool windows: closing those can remove a tray app's icon and leave it running. If the process is still alive after up to 3 seconds (at most half its close timeout), or had no such window, Stagehand sends `WM_QUERYENDSESSION` and then `WM_ENDSESSION` with `ENDSESSION_CLOSEAPP` to all of its top-level windows, as the Restart Manager does. That step is skipped while one of its windows shows a dialog. For admin programs the elevated helper sends these messages. Before force-closing, it verifies the executable on the process handle. For an automatic force-close, it also checks the OBS session.
- **The page** polls `GET /api/state` every 1.5 seconds and rebuilds only what changed, so buttons don't flicker and text you are typing stays put.

### The app

The installed app is a small Rust program ([Tauri](https://tauri.app/) for the tray, the installer and starting with Windows). It has no window of its own: it runs the local server, and the control page opens in your normal browser, so nothing heavy stays loaded while it waits in the tray. The page is built into the program.

Data lives in `%APPDATA%\Kosmik Stagehand`:

- `config.json`: your programs, profiles, the OBS setting, the pre-flight minimum. Written atomically; a file that can't be read is moved aside as `config.broken-<milliseconds>.json` and Stagehand starts with the defaults.
- `hotkeys.json`: your hotkeys.
- `kosmik-stagehand.log`: what happened, replaced on each start. No secrets are written to it.
- `app-first-run.done` and `updated.flag`: small markers, one for the first run and one for "just updated, don't open another tab". Both harmless.

### The local server

`http://127.0.0.1:7431`, loopback only. Kosmik Voice uses 7429 and Kosmik Layouts 7430, so all three can run together.

- Every request must carry a local `Host` header (`127.0.0.1` or `localhost`), so a website can't reach it through DNS tricks.
- Every change (`POST`, `PUT`, `DELETE`) must come from the page itself: another website's requests are refused. The page sends its origin, so this fixes which origin is allowed.
- The one exception is the **Stream Deck hooks**: `GET` or `POST` `http://127.0.0.1:7431/hook/<secret>/<action>`, where the secret is what protects them. They are compared in constant time, and a wrong secret gets exactly the same "not found" answer as a page that doesn't exist, so nothing is given away. Actions: `start-everything`, `start-programs`, `stop-all`, `preflight`, `restart/<program id>`, `profile/<profile id>`. Log lines name the action and never the address. The page reads the addresses from `GET /api/hooks` and makes new ones with `POST /api/hooks/token`.
- The state never includes the hook secret.

### Environment variables

- `SH_PORT`: another port (default 7431).
- `SH_DATA_DIR`: another data folder.
- `SH_PUBLIC_DIR`: serve the page from a folder instead of the built-in copy (development).
- `SH_UPDATE_CHECK=0`: don't look for updates.
- `SH_UPDATE_URL`: check updates against this `latest.json` instead of GitHub.

### Run from source

On Windows, install [Rust](https://rustup.rs/) and the Visual Studio C++ Build Tools. Quit any running copy of Stagehand first so port 7431 is free. From the repository root:

```powershell
cd app
cargo test                 # the whole test suite
cargo run                  # the tray app; the page opens in your browser
cargo run -- --headless    # just the local server, no tray and no hotkeys; Ctrl+C stops it
```

While working on the page, set `SH_PUBLIC_DIR` to the `public` folder and reload the browser to see changes, with no rebuild. The page is plain JavaScript with no build step.

### Releases

To build the installer the way the release workflow does, run this from `app/` (it needs Node.js for `npx`):

```powershell
$env:TAURI_SIGNING_PRIVATE_KEY = "$HOME\.tauri\kosmik-voice.key"
npx --yes @tauri-apps/cli@2 build   # installer in app/target/release/bundle/nsis/
```

Pushing a `v*` tag that matches the version in `app/Cargo.toml` tests, builds and signs the installer on GitHub and publishes it with `latest.json` as a release (`.github/workflows/release.yml`); installed apps offer it from then on. The signing key lives outside the repository (`~/.tauri/kosmik-voice.key`, shared with Kosmik Voice and Kosmik Layouts, also the repository secret `TAURI_SIGNING_PRIVATE_KEY`). Keep a backup: without it, installed copies can't be updated automatically.

| Path | Role |
|---|---|
| `app/src/engine.rs` | Starting, watching and closing programs; what happens when OBS opens and closes |
| `app/src/procs.rs`, `app/src/elevated.rs` | The Windows process list and launches; the administrator helper |
| `app/src/server.rs` | The local server, its checks and the Stream Deck hooks |
| `app/src/config.rs`, `app/src/presets.rs` | Settings and their validation; the built-in program presets |
| `app/src/preflight.rs`, `app/src/browse.rs` | The pre-flight check; the *Browse…* file window |
| `app/src/main.rs`, `app/src/hotkeys.rs`, `app/src/updates.rs` | Tray, hotkeys and the in-app updater |
| `app/tauri.conf.json`, `app/windows/hooks.nsh` | Installer settings; uninstall removes the autostart entry |
| `public/` | The control page, embedded in the app (`kosmik-ui.*` is shared with Kosmik Voice and Kosmik Layouts; keep all three copies identical) |

## Support

Kosmik Stagehand is free, with nothing locked behind a donation. If you enjoy it and want to contribute something, there's a [Ko-fi](https://ko-fi.com/kosmikgg).

## License

[MIT](LICENSE) © 2026 Kosmik
