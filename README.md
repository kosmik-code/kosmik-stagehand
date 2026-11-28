# Kosmik Stagehand

**Your stream software, started for you when OBS opens.**

You open OBS, and Stagehand starts the rest: Streamer.bot, Speaker.bot, StreamLinkr, and whatever else you add, one after another, each one only when the previous one is ready. It sits in the tray and waits, so you don't have to remember anything before going live.

![The Stagehand status board](docs/status-board.png)

- **Any program you want.** Add Streamer.bot, Speaker.bot, StreamLinkr, Kosmik Voice, Kosmik Layouts or any other program yourself: its file, its folder, its arguments.
- **Start in order.** Stagehand skips programs that are already running and continues when a program fails to start.
- **A real status board.** See what's running, for how long, and what went wrong, with Start, Restart and Close for each program.
- **A pre-flight check** before you go live: OBS, its WebSocket server, Discord, free disk space, internet, and your programs.
- **What happens when OBS closes is your choice:** leave everything open, close what Stagehand opened, or ask.
- **Profiles** for different setups (streaming, recording only, testing), switchable from the page, the tray or a hotkey, and **Stream Deck hooks** so one button does it.
- **Same looks and languages as the other Kosmik apps**: Spanish or English, and Studio, Daylight or Pixel.

The page is in Spanish or English and comes in three looks, shared with [Kosmik Voice](https://github.com/kosmik-code/kosmik-voice) and [Kosmik Layouts](https://github.com/kosmik-code/kosmik-layouts).

## What you need

- Windows 10 or 11.
- OBS installed if you want Stagehand to open it for you (Stagehand works with any OBS version; it only needs to see the OBS program).

## Install

1. Download **`Kosmik-Stagehand_…_x64-setup.exe`** from the [latest release](https://github.com/kosmik-code/kosmik-stagehand/releases/latest) and run it. No admin rights needed.
2. Windows may say *"Windows protected your PC"*, because the installer isn't signed yet. Press **More info → Run anyway**.
3. The control page opens in your browser. Stagehand now lives in the tray, next to the clock: click its icon to open the page again, right-click it for *Start everything*, *Start with Windows* and *Quit*.

It's tiny, and it starts with Windows so it's already waiting when you open OBS.

Prefer running it from the source code with Rust? See [Run from source](#run-from-source).

## Set it up

1. **Add your programs.** On the **Programs** tab, select **Add program**, then pick a preset or enter your own program's name and executable (**Browse…** opens Windows' file window). Stagehand fills in the executable for installations it recognizes. Select **Add** to save the program to the active profile. The **In <profile>** chip on each program says whether the active profile starts it.
2. **Say when each one is ready.** Under **Advanced options**, choose what to wait for:
   - **The process is up** (the usual choice)
   - **A port answers** (for example Streamer.bot's WebSocket port)
   - **A web address answers** (for the Kosmik pages)
   - **A few seconds** (for programs with no better signal)

   Each has a time limit. The next program starts when this one is ready, or when it gives up. Drag a program by its handle, or use the arrows, to change the order.
3. **Let it open OBS too, if you like.** Under **Settings**, set the OBS program. Then the tray's *Start everything* opens OBS first and starts the rest when OBS is up.
4. **Choose what happens when OBS closes.** Under **Settings**: leave everything running, close the programs Stagehand opened, or ask me. Any program can override this.
5. **Optionally, add profiles.** A profile is a set of programs. Keep *Stream* for everything and add, say, *Recording only* with the programs you need for that.

## Good to know

- **Starting Stagehand while OBS is already open doesn't start anything.** Stagehand acts when OBS opens, or when you press *Start everything* / *Start the programs*. Nothing happens behind your back at launch.
- **Automatic closing.** When OBS closes (or you press *Stop all*), Stagehand closes only what it opened during this OBS session, newest first.
- **Closing a program.** Stagehand sends a close request and waits. Tray apps such as Kosmik Voice and Kosmik Layouts have a **Quit** menu. If a program stays open, the status board offers a one-time **Force close…** with confirmation. **Force it closed if it doesn't close in time** is a separate per-program setting. Force-closing can lose unsaved changes.
- **Launch failures.** A program that can't start is marked as failed and the rest still start. Standard launches can retry once. Elevated launches get one attempt per start request.
- **Crash restart is opt-in and limited.** For a program you trust with it, Stagehand can start it again if it crashes while OBS is open: at most three times per OBS session, then it stops and says so. Note that a program you close yourself looks the same as a crash, so it would be started again.
- **A launcher that hands off counts as running.** Some programs start a second process and quit. Stagehand then treats the program as already running: it is not closed when OBS closes, and not restarted.
- **Administrator launches.** In the program editor, enable **Run as administrator** for an app such as StreamLinkr. Approve Kosmik Stagehand in the Windows prompt. Stagehand can then ask that program to close when OBS exits or when you select **Close** on the status board.
- **Stagehand never edits other programs' settings or files.**
- **The pre-flight check never changes anything.** It looks at OBS, its WebSocket server, Discord, free disk space, the internet and your programs. It reads only whether the OBS WebSocket server is on and on which port; the password is never read.
- **Hotkeys:** **Ctrl+Alt+Shift+S** starts everything. *Stop all* and *Next profile* are off until you set them, on the **Settings** tab, where you can also change or turn off *Start everything*. A Stream Deck's *Hotkey* action can press them.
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
- **Ready checks.** Stagehand can check the process list, connect to a local TCP port, request a web address or wait a fixed amount of time. Each program has a time limit.
- **Already running.** A program whose file is already in the process list is never started again; Stagehand adopts it and shows it as running. If a program's tracked process disappears but another process runs the same file, Stagehand follows the new one and treats the program as already running, not as one it started.
- **Closing.** Stagehand posts `WM_CLOSE` to the program's top-level windows and waits. Before force-closing, it verifies the executable on the process handle. For an automatic force-close, it also checks the OBS session.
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

You need Rust (stable) and Node.js for the installer step.

```
cd app
cargo test        # the whole test suite
cargo run         # the tray app, page opens in your browser
cargo run -- --headless   # no tray, just the server (development and checks)
```

Building the installer, exactly as the release workflow does:

```
cd app
npx --yes @tauri-apps/cli@2 build
```

That needs `TAURI_SIGNING_PRIVATE_KEY` (the contents of the update signing key, shared with Kosmik Voice and Kosmik Layouts) so installed copies accept the update. Pushing a tag `v<version>` that matches `app/Cargo.toml` builds, tests, signs and publishes the release, together with the `latest.json` the updater reads.
