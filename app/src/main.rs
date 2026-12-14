// Kosmik Stagehand tray app. No window of its own: the control page opens in the default browser, so
// nothing heavy stays loaded while it sits in the tray.
//   --autostart  started with Windows: don't open the page
//   --headless   no tray, just the server (development and checks)
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod updates;

use kosmik_stagehand::hotkeys::{self, Hotkeys};
use kosmik_stagehand::{App, Options, StartError, log, start};
use std::sync::{Arc, Mutex};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

#[derive(Clone, Copy)]
struct Text {
    open: &'static str,
    start_all: &'static str,
    skip_next: &'static str,
    profiles: &'static str,
    autostart: &'static str,
    quit: &'static str,
    update: &'static str,
    updating: &'static str,
    busy: &'static str,
    failed: &'static str,
    /// OBS closed with "ask me".
    close_ask: &'static str,
}

fn spanish() -> bool {
    // LANG_SPANISH is primary language 0x0a.
    (unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() } & 0x3ff) == 0x0a
}

fn text() -> Text {
    if spanish() {
        Text {
            open: "Abrir Kosmik Stagehand",
            start_all: "Arrancar todo",
            skip_next: "No arrancar los programas la próxima vez que se abra OBS",
            profiles: "Elegir perfil",
            autostart: "Iniciar con Windows",
            quit: "Salir",
            update: "Instalar la actualización {version}",
            updating: "Actualizando…",
            busy: "Kosmik Stagehand no pudo arrancar: el puerto {port} está en uso.\n\n¿Ya está abierto Kosmik Stagehand? Fijate en la bandeja del sistema.",
            failed: "Kosmik Stagehand no pudo arrancar:\n\n{error}",
            close_ask: "OBS se cerró: ¿cerrar los programas que abrió Stagehand? Abrí la página para elegir.",
        }
    } else {
        Text {
            open: "Open Kosmik Stagehand",
            start_all: "Start everything",
            skip_next: "Don't start the programs next time OBS opens",
            profiles: "Choose profile",
            autostart: "Start with Windows",
            quit: "Quit",
            update: "Install update {version}",
            updating: "Updating…",
            busy: "Kosmik Stagehand couldn't start: port {port} is in use.\n\nIs Kosmik Stagehand already running? Check the system tray.",
            failed: "Kosmik Stagehand couldn't start:\n\n{error}",
            close_ask: "OBS closed: close the programs Stagehand opened? Open the page to choose.",
        }
    }
}

/// Hotkeys registered with Windows right now, and what each one does.
type Bound = Arc<Mutex<Vec<(Shortcut, String)>>>;

/// (Re)registers the chosen hotkeys, telling the page about any Windows refuses (another program has
/// that combination). Runs on the main thread, where the plugin's hotkey window lives.
fn bind_hotkeys(app: &AppHandle, hk: &Hotkeys, bound: &Bound) {
    let gs = app.global_shortcut();
    let mut b = bound.lock().unwrap_or_else(|e| e.into_inner());
    for (s, _) in b.drain(..) {
        let _ = gs.unregister(s);
    }
    if hk.paused() {
        return; // the page is waiting for a new combination
    }
    for (id, key) in hk.keys() {
        if key.is_empty() {
            hk.set_error(&id, None);
            continue;
        }
        let Ok(s) = hotkeys::plugin_form(&key).parse::<Shortcut>() else {
            hk.set_error(&id, Some("unsupported_key"));
            continue;
        };
        match gs.register(s) {
            Ok(()) => {
                hk.set_error(&id, None);
                b.push((s, id));
            }
            Err(e) => {
                log::line(format!("hotkey {key} unavailable (another program uses it?): {e}"));
                hk.set_error(&id, Some("taken"));
            }
        }
    }
}

/// Registers now, and again whenever the page changes a key or pauses them.
fn watch_hotkeys(app: AppHandle, hk: Arc<Hotkeys>, bound: Bound) {
    bind_hotkeys(&app, &hk, &bound);
    let (mut keys, mut paused) = (hk.keys_watch(), hk.paused_watch());
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                r = keys.changed() => if r.is_err() { return },
                r = paused.changed() => if r.is_err() { return },
            }
            keys.borrow_and_update();
            paused.borrow_and_update();
            let (a, h, b) = (app.clone(), hk.clone(), bound.clone());
            let _ = app.run_on_main_thread(move || bind_hotkeys(&a, &h, &b));
        }
    });
}

/// What a hotkey does (the ids are lib.rs HOTKEYS). Nothing opens: the streamer may be in a game.
fn run_hotkey(app: &App, action: &str) {
    match action {
        // Same as the tray item: a refusal is kept in chain.message for the page's Status tab.
        "start_everything" => {
            if let Err(e) = app.engine.start_everything_noted() {
                log::line(format!("Start everything from a hotkey: {e:?}"));
            }
        }
        "stop_all" => {
            if let Err(e) = app.engine.stop_all() {
                log::line(format!("Stop all from a hotkey: {e:?}"));
            }
        }
        "next_profile" => match app.config.next_profile() {
            Ok(id) => log::line(format!("hotkey: profile {id} is active now")),
            Err(e) => log::line(format!("hotkey: the next profile could not be made active: {e:?}")),
        },
        _ => {}
    }
}

/// Fills the tray's "Choose profile" menu with the profiles, ticking the active one, and keeps it in
/// step with the page (both write the same config.json).
fn watch_profiles(engine: Arc<kosmik_stagehand::engine::Engine>, sub: Submenu<tauri::Wry>) {
    show_profiles(&engine, &sub);
    let mut rev = engine.config().subscribe();
    tauri::async_runtime::spawn(async move {
        while rev.changed().await.is_ok() {
            rev.borrow_and_update();
            show_profiles(&engine, &sub);
        }
    });
}

fn show_profiles(engine: &Arc<kosmik_stagehand::engine::Engine>, sub: &Submenu<tauri::Wry>) {
    let app = sub.app_handle();
    let show = || -> tauri::Result<()> {
        for item in sub.items()? {
            sub.remove(&item)?;
        }
        let c = engine.config().get();
        if c.profiles.is_empty() {
            sub.append(&MenuItem::with_id(app, "no-profiles", "-", false, None::<&str>)?)?;
        }
        for p in &c.profiles {
            // Windows menus treat "&" as a shortcut marker; "&&" shows one.
            let label = p.name.replace('&', "&&");
            let item = CheckMenuItem::with_id(app, format!("profile:{}", p.id), label, true, p.id == c.active_profile, None::<&str>)?;
            sub.append(&item)?;
        }
        Ok(())
    };
    if let Err(e) = show() {
        log::line(format!("tray profiles: {e}"));
    }
}

fn message_box(msg: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (body, title) = (wide(msg), wide("Kosmik Stagehand"));
    unsafe { MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING) };
}

fn start_error(e: &StartError, port: u16) -> String {
    let t = text();
    match e {
        StartError::PortBusy(p) => t.busy.replace("{port}", &p.to_string()),
        StartError::Other(m) => t.failed.replace("{error}", m).replace("{port}", &port.to_string()),
    }
}

fn open_page(app: &AppHandle) {
    if let Some(url) = app.try_state::<String>() {
        let _ = app.opener().open_url(format!("{}/", url.inner()), None::<&str>);
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime")
}

fn headless(opts: Options) {
    let rt = runtime();
    rt.block_on(async {
        let port = opts.port;
        match start(opts).await {
            Ok(_app) => {
                let _ = tokio::signal::ctrl_c().await;
            }
            Err(e) => {
                log::line(start_error(&e, port));
                std::process::exit(1);
            }
        }
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == kosmik_stagehand::elevated::HELPER_ARG) {
        if let Err(err) = kosmik_stagehand::elevated::run_helper(&args[2..]) {
            eprintln!("Elevated launch helper: {err}");
            std::process::exit(1);
        }
        return;
    }
    match kosmik_stagehand::procs::restart_unelevated() {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            let msg = if spanish() {
                format!("No se pudo abrir Stagehand con los permisos del escritorio de Windows. Abrilo desde el menú Inicio.\n\n{e}")
            } else {
                format!("Stagehand couldn't start with the Windows desktop's permissions. Open it from the Start menu.\n\n{e}")
            };
            message_box(&msg);
            std::process::exit(1);
        }
    }
    let opts = Options::from_env();
    if args.iter().any(|a| a == "--headless") {
        return headless(opts);
    }
    let autostarted = args.iter().any(|a| a == "--autostart");

    let rt = runtime();
    tauri::async_runtime::set(rt.handle().clone());
    let port = opts.port;
    let update_check = opts.update_check;

    let t = text();
    let app = tauri::Builder::default()
        // A second launch (Start menu, desktop shortcut) just opens the page in the running copy.
        // Plugins are set up before `setup`, so a second copy exits here, before touching the port.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| open_page(app)))
        // The entry is named after productName; the uninstall hook (windows/hooks.nsh) removes it.
        .plugin(tauri_plugin_autostart::Builder::new().arg("--autostart").build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            let started: App = match tauri::async_runtime::block_on(start(opts)) {
                Ok(app) => app,
                Err(e) => {
                    log::line(start_error(&e, port));
                    message_box(&start_error(&e, port));
                    std::process::exit(1);
                }
            };
            app.manage(started.url.clone());
            // OBS closed with "ask me": a tray notification next to the page's question. Best effort;
            // the answer is given on the page (clicking the notification does nothing).
            let handle = app.handle().clone();
            started.engine.set_notifier(Arc::new(move || {
                if let Err(e) = handle.notification().builder().title("Kosmik Stagehand").body(t.close_ask).show() {
                    log::line(format!("the close question notification could not be shown: {e}"));
                }
            }));

            let launcher = app.autolaunch();
            // First run: start with Windows, so Stagehand is waiting whenever OBS opens. Already on:
            // write it again, so it follows the program if it was installed somewhere else. Off stays off.
            let marker = started.data_dir.join("app-first-run.done");
            if !marker.exists() || launcher.is_enabled().unwrap_or(false) {
                let _ = launcher.enable();
            }
            let _ = std::fs::write(&marker, "");
            let open = MenuItem::with_id(app, "open", t.open, true, None::<&str>)?;
            let profiles = Submenu::with_id(app, "profiles", t.profiles, true)?;
            let start_all = MenuItem::with_id(app, "start-all", t.start_all, true, None::<&str>)?;
            let skip_next = CheckMenuItem::with_id(app, "skip-next", t.skip_next, true, false, None::<&str>)?;
            let auto = CheckMenuItem::with_id(app, "autostart", t.autostart, true, launcher.is_enabled().unwrap_or(false), None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", t.quit, true, None::<&str>)?;
            let sep = || PredefinedMenuItem::separator(app);
            let menu = Menu::with_items(app, &[&open, &start_all, &skip_next, &sep()?, &profiles, &sep()?, &auto, &quit])?;
            // An "Install update" line joins the top of this menu when there is one.
            let updates = updates::Updates::new(
                app.handle().clone(),
                started.server.clone(),
                menu.clone(),
                updates::Labels { install: t.update, installing: t.updating },
                started.data_dir.clone(),
            )?;
            if update_check {
                updates.watch();
            }
            // Restarted by an update: the page that started it is still open and reloads by itself.
            let updated = std::fs::remove_file(started.data_dir.join(updates::UPDATED_FLAG)).is_ok();

            let menu_engine = started.engine.clone();
            let bound: Bound = Arc::new(Mutex::new(Vec::new()));
            let b = bound.clone();
            let hotkeys = started.hotkeys.clone();
            let engine = started.engine.clone();
            let started = Arc::new(started);
            let for_keys = started.clone();
            app.handle().plugin(
                tauri_plugin_global_shortcut::Builder::new()
                    .with_handler(move |_app, shortcut, event| {
                        if event.state() != ShortcutState::Pressed {
                            return;
                        }
                        let action = b.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(s, _)| s == shortcut).map(|(_, a)| a.clone());
                        if let Some(a) = action {
                            run_hotkey(&for_keys, &a);
                        }
                    })
                    .build(),
            )?;
            watch_hotkeys(app.handle().clone(), hotkeys, bound);
            watch_profiles(menu_engine.clone(), profiles.clone());
            // The tick follows the engine: the page can change it, and OBS opening clears it.
            let (skip_engine, skip_item) = (started.engine.clone(), skip_next.clone());
            tauri::async_runtime::spawn(async move {
                loop {
                    let _ = skip_item.set_checked(skip_engine.skip_next());
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            });

            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().ok_or("no app icon")?)
                .tooltip("Kosmik Stagehand")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        open_page(tray.app_handle());
                    }
                })
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    id if id.starts_with("profile:") => {
                        let wanted = id["profile:".len()..].to_string();
                        let cfg = menu_engine.config();
                        if let Err(e) = cfg.update(|c| c.set_active(&wanted)) {
                            log::line(format!("profile {wanted}: {e:?}"));
                        }
                    }
                    "open" => open_page(app),
                    // OBS first, then the programs. A refusal (one already running, no OBS program, OBS
                    // couldn't be started) is kept for the page's Status tab, and the page opens to show it.
                    "start-all" => {
                        if let Err(e) = engine.start_everything_noted() {
                            log::line(format!("Start everything from the tray: {e:?}"));
                            open_page(app);
                        }
                    }
                    "skip-next" => engine.set_skip_next(!engine.skip_next()),
                    "update" => updates.install(),
                    "autostart" => {
                        let l = app.autolaunch();
                        let on = l.is_enabled().unwrap_or(false);
                        let _ = if on { l.disable() } else { l.enable() };
                        let _ = auto.set_checked(l.is_enabled().unwrap_or(!on));
                    }
                    "quit" => {
                        engine.release_windows();
                        app.exit(0)
                    }
                    _ => {}
                })
                .build(app)?;

            if !autostarted && !updated {
                open_page(app.handle());
            }
            Ok(())
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(app) => app,
        Err(e) => {
            log::line(format!("tray app failed: {e}"));
            message_box(&start_error(&StartError::Other(e.to_string()), port));
            std::process::exit(1);
        }
    };
    app.run(|_app, event| {
        // There are no windows, so only an explicit Quit (exit with a code) ends the app.
        if let RunEvent::ExitRequested { api, code: None, .. } = event {
            api.prevent_exit();
        }
    });
}
