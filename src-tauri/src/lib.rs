mod macro_engine;
mod personas;

use crate::macro_engine::{emit_log, EngineStatusSnapshot, MacroEngine};
use crate::personas::{seed_and_load_personas, PersonaSummary};
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, State, WindowEvent};

#[tauri::command]
fn start_engine(
    app: AppHandle,
    engine: State<'_, Arc<MacroEngine>>,
) -> Result<EngineStatusSnapshot, String> {
    engine.start(app)
}

#[tauri::command]
fn stop_engine(app: AppHandle, engine: State<'_, Arc<MacroEngine>>) -> EngineStatusSnapshot {
    engine.stop(&app)
}

#[tauri::command]
fn switch_persona(
    app: AppHandle,
    engine: State<'_, Arc<MacroEngine>>,
    persona_id: String,
) -> Result<EngineStatusSnapshot, String> {
    engine.switch_persona(app, persona_id)
}

#[tauri::command]
fn toggle_browser_window(
    app: AppHandle,
    engine: State<'_, Arc<MacroEngine>>,
) -> Result<EngineStatusSnapshot, String> {
    engine.toggle_browser_window(&app)
}

#[tauri::command]
fn get_status(engine: State<'_, Arc<MacroEngine>>) -> EngineStatusSnapshot {
    engine.status_snapshot()
}

#[tauri::command]
fn list_personas(engine: State<'_, Arc<MacroEngine>>) -> Vec<PersonaSummary> {
    engine.list_personas()
}

#[tauri::command]
fn set_auto_rotate(
    app: AppHandle,
    engine: State<'_, Arc<MacroEngine>>,
    enabled: bool,
    every_cycles: u32,
) -> Result<EngineStatusSnapshot, String> {
    engine.set_auto_rotate(&app, enabled, every_cycles)
}

#[tauri::command]
fn set_speed(
    app: AppHandle,
    engine: State<'_, Arc<MacroEngine>>,
    speed: String,
) -> Result<EngineStatusSnapshot, String> {
    engine.set_speed(&app, &speed)
}

const KOFI_URL: &str = "https://ko-fi.com/qp0nd";

fn open_kofi_in_browser() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let status = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", KOFI_URL])
        .spawn();

    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("open").arg(KOFI_URL).spawn();

    #[cfg(target_os = "linux")]
    let status = std::process::Command::new("xdg-open").arg(KOFI_URL).spawn();

    status
        .map(|_| ())
        .map_err(|e| format!("failed to launch default browser: {e}"))
}

#[tauri::command]
fn open_kofi(app: AppHandle, engine: State<'_, Arc<MacroEngine>>) -> Result<(), String> {
    open_kofi_in_browser()?;
    let snap = engine.status_snapshot();
    emit_log(
        &app,
        "info",
        &snap.active_persona_name,
        "Opened Ko-fi support page in your browser. Thank you!",
    );
    Ok(())
}

#[tauri::command]
fn reload_personas(
    app: AppHandle,
    engine: State<'_, Arc<MacroEngine>>,
) -> Result<Vec<PersonaSummary>, String> {
    engine.reload_personas(&app)
}

fn show_main_dashboard(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn setup_system_tray(app: &tauri::App) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show-dashboard", "Show Dashboard", true, None::<&str>)?;
    let browser_item =
        MenuItem::with_id(app, "toggle-browser", "Toggle Live Browser", true, None::<&str>)?;
    let run_item = MenuItem::with_id(app, "toggle-run", "Pause / Resume", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let kofi_item = MenuItem::with_id(app, "open-kofi", "Support on Ko-fi", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit algae", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[&show_item, &browser_item, &run_item, &sep, &kofi_item, &quit_item],
    )?;

    let mut builder = TrayIconBuilder::with_id("algae-tray")
        .tooltip("algae — Persona Browsing Engine")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show-dashboard" => show_main_dashboard(app),
            "toggle-browser" => {
                let engine = app.state::<Arc<MacroEngine>>().inner().clone();
                let _ = engine.toggle_browser_window(app);
            }
            "toggle-run" => {
                let engine = app.state::<Arc<MacroEngine>>().inner().clone();
                if engine.status_snapshot().running {
                    let _ = engine.stop(app);
                } else {
                    let _ = engine.start(app.clone());
                }
            }
            "open-kofi" => {
                let _ = open_kofi_in_browser();
            }
            "quit" => {
                let engine = app.state::<Arc<MacroEngine>>().inner().clone();
                engine.shutdown(app);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_dashboard(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    let _tray = builder.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .setup(|app| {
            let config_dir = app.path().app_config_dir()?;
            let (personas_dir, loaded_personas) = seed_and_load_personas(&config_dir)
                .map_err(std::io::Error::other)?;

            let engine = Arc::new(MacroEngine::new(personas_dir.clone(), loaded_personas));
            let initial_name = engine.status_snapshot().active_persona_name;
            app.manage(engine);

            setup_system_tray(app)?;

            // Hide main dashboard to system tray when closed via window X button;
            // tray "Quit algae" performs full shutdown.
            if let Some(main_win) = app.get_webview_window("main") {
                let win_clone = main_win.clone();
                let handle = app.handle().clone();
                main_win.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = win_clone.hide();
                        let snap = handle
                            .state::<Arc<MacroEngine>>()
                            .inner()
                            .status_snapshot();
                        emit_log(
                            &handle,
                            "info",
                            &snap.active_persona_name,
                            "Dashboard minimized to system tray.",
                        );
                    }
                });
            }

            emit_log(
                app.handle(),
                "info",
                &initial_name,
                format!(
                    "Loaded personas from {}. Ready.",
                    personas_dir.display()
                ),
            );

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_engine,
            stop_engine,
            switch_persona,
            toggle_browser_window,
            get_status,
            list_personas,
            set_auto_rotate,
            set_speed,
            reload_personas,
            open_kofi,
        ])
        .build(tauri::generate_context!())
        .expect("error while building algae application");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            if let Some(engine) = app_handle.try_state::<Arc<MacroEngine>>() {
                engine.shutdown(app_handle);
            }
        }
    });
}
