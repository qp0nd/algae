use crate::personas::{
    load_personas_from_dir, validate_http_url, Persona, PersonaSummary,
};
use chrono::Local;
use rand::seq::SliceRandom;
use rand::Rng;
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::webview::{PageLoadEvent, PermissionResponse, WebviewWindowBuilder};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WindowEvent};
use tokio::sync::{oneshot, watch};
use url::Url;

const LINKS_BRIDGE_PREFIX: &str = "__ALGAE_LINKS__:";
const PROBE_BRIDGE_PREFIX: &str = "__ALGAE_PROBE__:";

/// Search engine hostnames excluded when selecting organic outbound result links.
const SEARCH_ENGINE_HOSTS: &[&str] = &[
    "duckduckgo.com",
    "bing.com",
    "microsoft.com",
    "msn.com",
    "google.com",
    "startpage.com",
    "ecosia.org",
];

/// Pacing profile controlling typing, scrolling, and reading dwell durations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedProfile {
    Brisk,
    Normal,
    Chill,
}

impl SpeedProfile {
    pub fn from_str_id(raw: &str) -> Self {
        match raw.to_ascii_lowercase().as_str() {
            "brisk" | "fast" => SpeedProfile::Brisk,
            "chill" | "slow" => SpeedProfile::Chill,
            _ => SpeedProfile::Normal,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SpeedProfile::Brisk => "brisk",
            SpeedProfile::Normal => "normal",
            SpeedProfile::Chill => "chill",
        }
    }

    /// Multiplier applied to reading/scroll/settle waits.
    pub fn scale(self) -> f64 {
        match self {
            SpeedProfile::Brisk => 0.55,
            SpeedProfile::Normal => 1.0,
            SpeedProfile::Chill => 1.65,
        }
    }
}

/// High-level state of the browsing state machine shown in the dashboard status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroState {
    Idle,
    Navigating,
    TypingQuery,
    WaitingPageLoad,
    Scrolling,
    ExtractingLinks,
    ReadingArticle,
    SwitchingPersona,
}

impl MacroState {
    pub fn label(self) -> &'static str {
        match self {
            MacroState::Idle => "Idle",
            MacroState::Navigating => "Navigating",
            MacroState::TypingQuery => "Typing query",
            MacroState::WaitingPageLoad => "Loading results",
            MacroState::Scrolling => "Scrolling",
            MacroState::ExtractingLinks => "Selecting link",
            MacroState::ReadingArticle => "Reading article",
            MacroState::SwitchingPersona => "Switching persona",
        }
    }
}

/// Real-time log payload emitted via `app.emit("macro-log", ...)`.
#[derive(Debug, Clone, Serialize)]
pub struct MacroLogEvent {
    pub timestamp: String,
    pub level: String,
    pub persona: String,
    pub message: String,
}

/// Full status snapshot emitted via `app.emit("macro-status", ...)` and returned by commands.
#[derive(Debug, Clone, Serialize)]
pub struct EngineStatusSnapshot {
    pub running: bool,
    pub browser_visible: bool,
    pub active_persona_id: String,
    pub active_persona_name: String,
    pub state: String,
    pub current_url: String,
    pub last_query: String,
    pub auto_rotate: bool,
    pub rotate_every_cycles: u32,
    pub cycles_completed: u32,
    pub speed: String,
    pub personas_dir: String,
}

struct PendingBridgeRequest {
    nonce: String,
    tx: oneshot::Sender<String>,
}

struct ActiveBrowserWindow {
    label: String,
    persona_id: String,
    allow_close: Arc<AtomicBool>,
}

struct EngineRuntime {
    personas_dir: PathBuf,
    personas: Vec<Persona>,
    active_persona_id: String,
    running: bool,
    browser_visible: bool,
    auto_rotate: bool,
    rotate_every_cycles: u32,
    cycles_completed: u32,
    speed: SpeedProfile,
    state: MacroState,
    current_url: String,
    last_query: String,
    run_generation: u64,
    window_counter: u64,
    cancel_tx: Option<watch::Sender<bool>>,
    active_window: Option<ActiveBrowserWindow>,
    pending_links: Option<PendingBridgeRequest>,
    pending_probe: Option<PendingBridgeRequest>,
    page_load_tx: watch::Sender<u64>,
    page_load_rx: watch::Receiver<u64>,
}

/// Thread-safe macro engine controller managed as Tauri app state.
pub struct MacroEngine {
    inner: Mutex<EngineRuntime>,
}

impl MacroEngine {
    pub fn new(personas_dir: PathBuf, personas: Vec<Persona>) -> Self {
        let initial_id = personas
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "car-enthusiast".to_string());
        let (page_load_tx, page_load_rx) = watch::channel(0u64);

        Self {
            inner: Mutex::new(EngineRuntime {
                personas_dir,
                personas,
                active_persona_id: initial_id,
                running: false,
                browser_visible: false,
                auto_rotate: false,
                rotate_every_cycles: 3,
                cycles_completed: 0,
                speed: SpeedProfile::Normal,
                state: MacroState::Idle,
                current_url: String::new(),
                last_query: String::new(),
                run_generation: 0,
                window_counter: 0,
                cancel_tx: None,
                active_window: None,
                pending_links: None,
                pending_probe: None,
                page_load_tx,
                page_load_rx,
            }),
        }
    }

    pub fn list_personas(&self) -> Vec<PersonaSummary> {
        let guard = self.inner.lock().expect("engine mutex poisoned");
        guard.personas.iter().map(Persona::summary).collect()
    }

    pub fn status_snapshot(&self) -> EngineStatusSnapshot {
        let guard = self.inner.lock().expect("engine mutex poisoned");
        snapshot_from_runtime(&guard)
    }

    /// Reloads editable persona JSON files from disk without interrupting a running engine
    /// unless the active persona was removed.
    pub fn reload_personas(&self, app: &AppHandle) -> Result<Vec<PersonaSummary>, String> {
        let dir = {
            let guard = self.inner.lock().expect("engine mutex poisoned");
            guard.personas_dir.clone()
        };
        let loaded = load_personas_from_dir(&dir)?;
        let summaries: Vec<PersonaSummary> = loaded.iter().map(Persona::summary).collect();

        let snapshot = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.personas = loaded;
            if !guard.personas.iter().any(|p| p.id == guard.active_persona_id) {
                if let Some(first) = guard.personas.first() {
                    guard.active_persona_id = first.id.clone();
                }
            }
            snapshot_from_runtime(&guard)
        };

        emit_log(
            app,
            "info",
            &snapshot.active_persona_name,
            format!("Reloaded {} persona profile(s) from disk.", summaries.len()),
        );
        emit_status(app, &snapshot);
        Ok(summaries)
    }

    pub fn set_auto_rotate(
        &self,
        app: &AppHandle,
        enabled: bool,
        every_cycles: u32,
    ) -> Result<EngineStatusSnapshot, String> {
        let clamped_cycles = every_cycles.clamp(1, 50);
        let snapshot = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.auto_rotate = enabled;
            guard.rotate_every_cycles = clamped_cycles;
            snapshot_from_runtime(&guard)
        };

        emit_log(
            app,
            "info",
            &snapshot.active_persona_name,
            if enabled {
                format!("Auto-rotate enabled (every {clamped_cycles} cycle(s)).")
            } else {
                "Auto-rotate disabled.".to_string()
            },
        );
        emit_status(app, &snapshot);
        Ok(snapshot)
    }

    pub fn set_speed(
        &self,
        app: &AppHandle,
        speed: &str,
    ) -> Result<EngineStatusSnapshot, String> {
        let profile = SpeedProfile::from_str_id(speed);
        let snapshot = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.speed = profile;
            snapshot_from_runtime(&guard)
        };

        emit_log(
            app,
            "info",
            &snapshot.active_persona_name,
            format!("Pacing set to {}.", profile.as_str()),
        );
        emit_status(app, &snapshot);
        Ok(snapshot)
    }

    /// Starts the async Markov macro loop for the active persona.
    pub fn start(self: &Arc<Self>, app: AppHandle) -> Result<EngineStatusSnapshot, String> {
        let (generation, cancel_rx, persona_name) = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            if guard.running {
                return Ok(snapshot_from_runtime(&guard));
            }
            guard.run_generation = guard.run_generation.wrapping_add(1);
            let gen = guard.run_generation;
            let (tx, rx) = watch::channel(false);
            guard.cancel_tx = Some(tx);
            guard.running = true;
            guard.state = MacroState::Navigating;
            let name = active_persona_name(&guard);
            (gen, rx, name)
        };

        let snapshot = self.status_snapshot();
        emit_status(&app, &snapshot);
        emit_log(
            &app,
            "info",
            &persona_name,
            "Macro engine started. Initializing isolated persona browser...",
        );

        let engine = Arc::clone(self);
        let app_for_task = app.clone();
        tauri::async_runtime::spawn(async move {
            engine.run_loop(app_for_task, generation, cancel_rx).await;
        });

        Ok(snapshot)
    }

    /// Immediately cancels any running macro sleep/action and transitions to Idle.
    pub fn stop(&self, app: &AppHandle) -> EngineStatusSnapshot {
        let (persona_name, was_running) = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            let was = guard.running;
            guard.running = false;
            guard.run_generation = guard.run_generation.wrapping_add(1);
            if let Some(tx) = guard.cancel_tx.take() {
                let _ = tx.send(true);
            }
            guard.pending_links = None;
            guard.pending_probe = None;
            guard.state = MacroState::Idle;
            (active_persona_name(&guard), was)
        };

        let snapshot = self.status_snapshot();
        emit_status(app, &snapshot);
        if was_running {
            emit_log(app, "warn", &persona_name, "Macro engine stopped.");
        }
        snapshot
    }

    /// Switches to another persona with strict cookie/storage isolation by recreating
    /// the live browser window with the target persona's dedicated `data_directory`.
    pub fn switch_persona(
        self: &Arc<Self>,
        app: AppHandle,
        persona_id: String,
    ) -> Result<EngineStatusSnapshot, String> {
        let (target_persona, was_running, should_be_visible, old_window) = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            let target = guard
                .personas
                .iter()
                .find(|p| p.id == persona_id)
                .cloned()
                .ok_or_else(|| format!("unknown persona '{persona_id}'"))?;

            if guard.active_persona_id == target.id {
                return Ok(snapshot_from_runtime(&guard));
            }

            let was_running = guard.running;
            guard.run_generation = guard.run_generation.wrapping_add(1);
            if let Some(tx) = guard.cancel_tx.take() {
                let _ = tx.send(true);
            }
            guard.pending_links = None;
            guard.pending_probe = None;

            guard.active_persona_id = target.id.clone();
            guard.cycles_completed = 0;
            guard.current_url.clear();
            guard.last_query.clear();
            guard.state = if was_running {
                MacroState::SwitchingPersona
            } else {
                MacroState::Idle
            };

            let old = guard.active_window.take();
            (target, was_running, guard.browser_visible, old)
        };

        destroy_browser_window(&app, old_window);

        emit_log(
            &app,
            "info",
            &target_persona.config.name,
            format!(
                "Switched to '{}' with isolated cookie/storage profile.",
                target_persona.config.name
            ),
        );

        if should_be_visible && !was_running {
            let initial_url = {
                let mut rng = rand::thread_rng();
                target_persona.pick_seed_url(&mut rng)
            };
            let _ = self.ensure_persona_webview(&app, &target_persona, &initial_url, true);
        }

        if was_running {
            let (generation, cancel_rx) = {
                let mut guard = self.inner.lock().expect("engine mutex poisoned");
                guard.run_generation = guard.run_generation.wrapping_add(1);
                let (tx, rx) = watch::channel(false);
                guard.cancel_tx = Some(tx);
                guard.running = true;
                guard.state = MacroState::Navigating;
                (guard.run_generation, rx)
            };
            let engine = Arc::clone(self);
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                engine.run_loop(app_clone, generation, cancel_rx).await;
            });
        }

        let snapshot = self.status_snapshot();
        emit_status(&app, &snapshot);
        Ok(snapshot)
    }

    /// Toggles visibility (`show()` / `hide()`) of the live native browser window without
    /// interrupting the background macro loop.
    pub fn toggle_browser_window(
        self: &Arc<Self>,
        app: &AppHandle,
    ) -> Result<EngineStatusSnapshot, String> {
        let (target_visible, existing_label, active_persona) = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.browser_visible = !guard.browser_visible;
            let label = guard.active_window.as_ref().map(|w| w.label.clone());
            let persona = active_persona_clone(&guard);
            (guard.browser_visible, label, persona)
        };

        if let Some(label) = existing_label {
            if let Some(win) = app.get_webview_window(&label) {
                if target_visible {
                    win.show().map_err(|e| format!("failed to show live browser: {e}"))?;
                    let _ = win.set_focus();
                } else {
                    win.hide().map_err(|e| format!("failed to hide live browser: {e}"))?;
                }
            } else if target_visible {
                if let Some(persona) = active_persona {
                    let seed = {
                        let mut rng = rand::thread_rng();
                        persona.pick_seed_url(&mut rng)
                    };
                    self.ensure_persona_webview(app, &persona, &seed, true)?;
                }
            }
        } else if target_visible {
            if let Some(persona) = active_persona {
                let seed = {
                    let mut rng = rand::thread_rng();
                    persona.pick_seed_url(&mut rng)
                };
                self.ensure_persona_webview(app, &persona, &seed, true)?;
            }
        }

        let snapshot = self.status_snapshot();
        emit_status(app, &snapshot);
        emit_log(
            app,
            "info",
            &snapshot.active_persona_name,
            if target_visible {
                "Live browser window shown."
            } else {
                "Live browser window hidden (macro continues in background)."
            },
        );
        Ok(snapshot)
    }

    /// Cleanly cancels the macro loop and destroys any open live browser window on app exit.
    pub fn shutdown(&self, app: &AppHandle) {
        let old_window = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.running = false;
            guard.run_generation = guard.run_generation.wrapping_add(1);
            if let Some(tx) = guard.cancel_tx.take() {
                let _ = tx.send(true);
            }
            guard.pending_links = None;
            guard.pending_probe = None;
            guard.active_window.take()
        };
        destroy_browser_window(app, old_window);
    }

    fn current_speed_scale(&self) -> f64 {
        let guard = self.inner.lock().expect("engine mutex poisoned");
        guard.speed.scale()
    }

    fn page_load_seq(&self) -> u64 {
        let guard = self.inner.lock().expect("engine mutex poisoned");
        let seq = *guard.page_load_rx.borrow();
        seq
    }

    /// Ensures a live `WebviewWindow` exists for `persona` with strictly isolated storage.
    /// Returns `(window, created_fresh)` so callers don't double-navigate on first creation.
    fn ensure_persona_webview(
        self: &Arc<Self>,
        app: &AppHandle,
        persona: &Persona,
        initial_url: &str,
        visible: bool,
    ) -> Result<(WebviewWindow, bool), String> {
        let existing_match = {
            let guard = self.inner.lock().expect("engine mutex poisoned");
            guard
                .active_window
                .as_ref()
                .filter(|w| w.persona_id == persona.id)
                .map(|w| w.label.clone())
        };

        if let Some(label) = existing_match {
            if let Some(win) = app.get_webview_window(&label) {
                return Ok((win, false));
            }
        }

        let (old_window, new_label) = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.window_counter = guard.window_counter.wrapping_add(1);
            let label = format!("live-browser-{}", guard.window_counter);
            let old = guard.active_window.take();
            (old, label)
        };
        destroy_browser_window(app, old_window);

        let local_data_dir = app
            .path()
            .app_local_data_dir()
            .map_err(|e| format!("failed to resolve app_local_data_dir: {e}"))?;
        let profile_dir = persona.profile_data_dir(&local_data_dir)?;
        let profile_uuid = persona.profile_uuid_bytes();

        let parsed_url = validate_http_url(initial_url)
            .unwrap_or_else(|_| Url::parse("https://duckduckgo.com/").expect("valid fallback url"));

        let allow_close = Arc::new(AtomicBool::new(false));
        let engine_for_load = Arc::clone(self);
        let app_for_load = app.clone();
        let label_for_load = new_label.clone();

        let engine_for_title = Arc::clone(self);

        let window = WebviewWindowBuilder::new(app, &new_label, WebviewUrl::External(parsed_url))
            .title(format!("algae Live Browser — {}", persona.config.name))
            .inner_size(1140.0, 760.0)
            .min_inner_size(640.0, 480.0)
            .visible(visible)
            .focused(visible)
            .data_directory(profile_dir.clone())
            .profile_identifier(profile_uuid)
            .on_download(|_, _| false)
            .on_permission_request(|_, _| PermissionResponse::Deny)
            .on_navigation(|url| matches!(url.scheme(), "http" | "https" | "about"))
            .on_page_load(move |_win, payload| {
                let url_str = payload.url().as_str().to_string();
                let is_finished = matches!(payload.event(), PageLoadEvent::Finished);
                let mut guard = engine_for_load.inner.lock().expect("engine mutex poisoned");
                let is_active = guard
                    .active_window
                    .as_ref()
                    .map(|w| w.label == label_for_load)
                    .unwrap_or(false);
                if !is_active {
                    return;
                }
                guard.current_url = url_str;
                let snap = snapshot_from_runtime(&guard);
                if is_finished {
                    let next_seq = guard.page_load_tx.borrow().wrapping_add(1);
                    let _ = guard.page_load_tx.send(next_seq);
                }
                drop(guard);
                emit_status(&app_for_load, &snap);
            })
            .on_document_title_changed(move |_win, title| {
                engine_for_title.handle_bridge_title(&title);
            })
            .build()
            .map_err(|e| format!("failed to create live browser window: {e}"))?;

        let allow_close_handler = Arc::clone(&allow_close);
        let engine_for_close = Arc::clone(self);
        let app_for_close = app.clone();
        let win_for_close = window.clone();
        window.on_window_event(move |event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if !allow_close_handler.load(Ordering::SeqCst) {
                    api.prevent_close();
                    let _ = win_for_close.hide();
                    let snapshot = {
                        let mut guard =
                            engine_for_close.inner.lock().expect("engine mutex poisoned");
                        guard.browser_visible = false;
                        snapshot_from_runtime(&guard)
                    };
                    emit_status(&app_for_close, &snapshot);
                    emit_log(
                        &app_for_close,
                        "info",
                        &snapshot.active_persona_name,
                        "Live browser hidden (macro continues in background).",
                    );
                }
            }
        });

        {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.active_window = Some(ActiveBrowserWindow {
                label: new_label,
                persona_id: persona.id.clone(),
                allow_close,
            });
        }

        emit_log(
            app,
            "info",
            &persona.config.name,
            format!("Isolated profile ready: {}", profile_dir.display()),
        );

        Ok((window, true))
    }

    fn handle_bridge_title(&self, title: &str) {
        if let Some((nonce, payload)) = parse_bridge_message(title, LINKS_BRIDGE_PREFIX) {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            if guard
                .pending_links
                .as_ref()
                .map(|p| p.nonce == nonce)
                .unwrap_or(false)
            {
                if let Some(req) = guard.pending_links.take() {
                    let _ = req.tx.send(payload.to_string());
                }
            }
        } else if let Some((nonce, payload)) = parse_bridge_message(title, PROBE_BRIDGE_PREFIX) {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            if guard
                .pending_probe
                .as_ref()
                .map(|p| p.nonce == nonce)
                .unwrap_or(false)
            {
                if let Some(req) = guard.pending_probe.take() {
                    let _ = req.tx.send(payload.to_string());
                }
            }
        }
    }

    fn set_state(&self, app: &AppHandle, generation: u64, state: MacroState) {
        let snapshot_opt = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            if guard.run_generation != generation {
                return;
            }
            guard.state = state;
            Some(snapshot_from_runtime(&guard))
        };
        if let Some(snap) = snapshot_opt {
            emit_status(app, &snap);
        }
    }

    /// Main async Markov browsing loop. Terminates cleanly whenever `cancel_rx` signals `true`
    /// or `run_generation` advances.
    async fn run_loop(
        self: Arc<Self>,
        app: AppHandle,
        generation: u64,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        loop {
            if is_cancelled(&cancel_rx) {
                break;
            }

            let (persona, visible) = {
                let guard = self.inner.lock().expect("engine mutex poisoned");
                if guard.run_generation != generation || !guard.running {
                    break;
                }
                let Some(p) = active_persona_clone(&guard) else {
                    break;
                };
                (p, guard.browser_visible)
            };

            let (seed_url, query) = {
                let mut rng = rand::thread_rng();
                (persona.pick_seed_url(&mut rng), persona.generate_query(&mut rng))
            };

            // Snapshot page-load sequence BEFORE creating/navigating so we never miss a fast load.
            let seq_before_seed = self.page_load_seq();

            let (webview, created_fresh) =
                match self.ensure_persona_webview(&app, &persona, &seed_url, visible) {
                    Ok(res) => res,
                    Err(err) => {
                        emit_log(
                            &app,
                            "error",
                            &persona.config.name,
                            format!("Browser creation error: {err}"),
                        );
                        if !cancellable_sleep(Duration::from_secs(3), &mut cancel_rx).await {
                            break;
                        }
                        continue;
                    }
                };

            // Step 1: Navigate to seed URL (skip redundant navigate when window was just created with it).
            self.set_state(&app, generation, MacroState::Navigating);
            {
                let mut guard = self.inner.lock().expect("engine mutex poisoned");
                if guard.run_generation != generation {
                    break;
                }
                guard.last_query = query.clone();
                guard.current_url = seed_url.clone();
                let snap = snapshot_from_runtime(&guard);
                emit_status(&app, &snap);
            }
            emit_log(
                &app,
                "info",
                &persona.config.name,
                format!("Opening seed: {seed_url}"),
            );

            if !created_fresh {
                if let Ok(parsed_seed) = validate_http_url(&seed_url) {
                    let _ = webview.navigate(parsed_seed);
                }
            }
            if !self
                .wait_for_page_load_since(seq_before_seed, Duration::from_secs(8), &mut cancel_rx)
                .await
            {
                break;
            }

            let scale = self.current_speed_scale();
            let settle = scaled_gaussian_ms(750.0, 220.0, 400, 1300, scale);
            if !cancellable_sleep(settle, &mut cancel_rx).await {
                break;
            }

            // Step 2: Detect search input and simulate smooth character-by-character typing.
            let has_search_input = self
                .probe_search_input(&webview, &mut cancel_rx)
                .await
                .unwrap_or(false);
            if is_cancelled(&cancel_rx) {
                break;
            }

            if has_search_input {
                self.set_state(&app, generation, MacroState::TypingQuery);
                emit_log(
                    &app,
                    "info",
                    &persona.config.name,
                    format!("Searching: \"{query}\""),
                );
                let seq_before_submit = self.page_load_seq();
                if !self
                    .type_query_human_like(&webview, &query, scale, &mut cancel_rx)
                    .await
                {
                    break;
                }

                // Wait for real navigation from the form submit. If a JS-driven homepage
                // (e.g., DuckDuckGo/Bing SPA form) intercepts submit without navigating within 2.4s,
                // immediately navigate to the direct search URL so we NEVER stall on the homepage!
                self.set_state(&app, generation, MacroState::WaitingPageLoad);
                let navigated = self
                    .wait_for_navigation_or_query(
                        &webview,
                        seq_before_submit,
                        &seed_url,
                        Duration::from_millis(2400),
                        &mut cancel_rx,
                    )
                    .await;
                if is_cancelled(&cancel_rx) {
                    break;
                }

                if !navigated {
                    if let Some(direct_url) = build_direct_search_url(&seed_url, &query) {
                        let seq_before_direct = self.page_load_seq();
                        emit_log(
                            &app,
                            "info",
                            &persona.config.name,
                            "Submitting query directly to search results...",
                        );
                        if let Ok(parsed) = validate_http_url(&direct_url) {
                            let _ = webview.navigate(parsed);
                        }
                        if !self
                            .wait_for_page_load_since(
                                seq_before_direct,
                                Duration::from_secs(7),
                                &mut cancel_rx,
                            )
                            .await
                        {
                            break;
                        }
                    }
                }

                // Brief natural settle pause for dynamic search results hydration.
                let results_wait = scaled_gaussian_ms(2100.0, 500.0, 1200, 3400, scale);
                if !cancellable_sleep(results_wait, &mut cancel_rx).await {
                    break;
                }
            } else if let Some(fallback_url) = build_direct_search_url(&seed_url, &query) {
                self.set_state(&app, generation, MacroState::Navigating);
                emit_log(
                    &app,
                    "info",
                    &persona.config.name,
                    format!("Searching directly: \"{query}\""),
                );
                let seq_before_direct = self.page_load_seq();
                if let Ok(parsed) = validate_http_url(&fallback_url) {
                    let _ = webview.navigate(parsed);
                }
                self.set_state(&app, generation, MacroState::WaitingPageLoad);
                if !self
                    .wait_for_page_load_since(
                        seq_before_direct,
                        Duration::from_secs(7),
                        &mut cancel_rx,
                    )
                    .await
                {
                    break;
                }
                let results_wait = scaled_gaussian_ms(2000.0, 450.0, 1200, 3200, scale);
                if !cancellable_sleep(results_wait, &mut cancel_rx).await {
                    break;
                }
            }

            // Step 3: Smoothly scroll the results/discovery page in fluid rAF increments.
            self.set_state(&app, generation, MacroState::Scrolling);
            let scroll_bursts = rand::thread_rng().gen_range(2..=3);
            if !self
                .smooth_scroll_sequence(&webview, scroll_bursts, scale, &mut cancel_rx)
                .await
            {
                break;
            }

            // Step 4: Extract visible organic links (with one quick retry for async JS SERPs).
            self.set_state(&app, generation, MacroState::ExtractingLinks);
            let current_page_url = webview
                .url()
                .map(|u| u.as_str().to_string())
                .unwrap_or_else(|_| seed_url.clone());

            let is_search_page = is_search_engine_url(&current_page_url);
            let exclude_hosts: &[&str] = if is_search_page {
                SEARCH_ENGINE_HOSTS
            } else {
                &[]
            };

            let mut raw_links = self
                .extract_visible_links(&webview, &mut cancel_rx)
                .await
                .unwrap_or_default();
            if is_cancelled(&cancel_rx) {
                break;
            }

            let mut organic =
                persona.filter_organic_links(&raw_links, &current_page_url, exclude_hosts);

            if organic.is_empty() && is_search_page {
                // Allow SPA search results another moment to render organic hits, then retry once.
                if !cancellable_sleep(Duration::from_millis(1000), &mut cancel_rx).await {
                    break;
                }
                raw_links = self
                    .extract_visible_links(&webview, &mut cancel_rx)
                    .await
                    .unwrap_or_default();
                if is_cancelled(&cancel_rx) {
                    break;
                }
                organic =
                    persona.filter_organic_links(&raw_links, &current_page_url, exclude_hosts);
            }

            emit_log(
                &app,
                "info",
                &persona.config.name,
                format!(
                    "Found {} organic link(s) from {} visible candidates.",
                    organic.len(),
                    raw_links.len()
                ),
            );

            let chosen_destination = {
                let mut rng = rand::thread_rng();
                let pool_len = organic.len().min(12);
                if pool_len > 0 {
                    organic[..pool_len].choose(&mut rng).cloned()
                } else {
                    None
                }
            };

            // Step 5: Visit destination and explore 1-3 internal links with smooth reading/scrolling.
            if let Some(dest_url) = chosen_destination {
                let internal_hops = rand::thread_rng().gen_range(1..=3usize);
                let mut visited = HashSet::new();
                visited.insert(current_page_url.clone());

                let mut next_url = Some(dest_url);
                for hop in 0..=internal_hops {
                    if is_cancelled(&cancel_rx) {
                        break;
                    }
                    let Some(target) = next_url.take() else {
                        break;
                    };
                    visited.insert(target.clone());

                    let seq_before_nav = self.page_load_seq();
                    self.set_state(&app, generation, MacroState::Navigating);
                    emit_log(
                        &app,
                        "info",
                        &persona.config.name,
                        if hop == 0 {
                            format!("Opening result: {target}")
                        } else {
                            format!("Browsing internal page ({hop}/{internal_hops}): {target}")
                        },
                    );

                    if let Ok(parsed) = validate_http_url(&target) {
                        let _ = webview.navigate(parsed);
                    } else {
                        break;
                    }

                    if !self
                        .wait_for_page_load_since(
                            seq_before_nav,
                            Duration::from_secs(8),
                            &mut cancel_rx,
                        )
                        .await
                    {
                        break;
                    }

                    // Dynamic speed-scaled reading & smooth-scroll dwell.
                    let hop_scale = self.current_speed_scale();
                    self.set_state(&app, generation, MacroState::ReadingArticle);
                    let total_read_ms =
                        scaled_gaussian_ms(7_500.0, 2_200.0, 4_500, 13_000, hop_scale).as_millis()
                            as u64;
                    emit_log(
                        &app,
                        "info",
                        &persona.config.name,
                        format!("Reading & scrolling (~{:.1}s)...", total_read_ms as f64 / 1000.0),
                    );

                    if !self
                        .read_and_scroll(&webview, total_read_ms, hop_scale, &mut cancel_rx)
                        .await
                    {
                        break;
                    }

                    if hop < internal_hops {
                        self.set_state(&app, generation, MacroState::ExtractingLinks);
                        let site_url = webview
                            .url()
                            .map(|u| u.as_str().to_string())
                            .unwrap_or_else(|_| target.clone());
                        let page_links = self
                            .extract_visible_links(&webview, &mut cancel_rx)
                            .await
                            .unwrap_or_default();
                        if is_cancelled(&cancel_rx) {
                            break;
                        }

                        let internal: Vec<String> = persona
                            .filter_internal_links(&page_links, &site_url)
                            .into_iter()
                            .filter(|u| !visited.contains(u))
                            .collect();

                        next_url = {
                            let mut rng = rand::thread_rng();
                            let pool = internal.len().min(18);
                            if pool > 0 {
                                internal[..pool].choose(&mut rng).cloned()
                            } else {
                                None
                            }
                        };
                        if next_url.is_none() {
                            break;
                        }
                    }
                }
            } else {
                emit_log(
                    &app,
                    "warn",
                    &persona.config.name,
                    "No organic links matched on this page; starting next cycle.",
                );
            }

            if is_cancelled(&cancel_rx) {
                break;
            }

            // Complete cycle and check auto-rotation.
            let rotate_to = {
                let mut guard = self.inner.lock().expect("engine mutex poisoned");
                if guard.run_generation != generation || !guard.running {
                    break;
                }
                guard.cycles_completed = guard.cycles_completed.saturating_add(1);
                let should_rotate = guard.auto_rotate
                    && guard.personas.len() > 1
                    && guard.cycles_completed >= guard.rotate_every_cycles;

                let next_persona = if should_rotate {
                    let idx = guard
                        .personas
                        .iter()
                        .position(|p| p.id == guard.active_persona_id)
                        .unwrap_or(0);
                    let next_idx = (idx + 1) % guard.personas.len();
                    let next = guard.personas[next_idx].clone();
                    guard.active_persona_id = next.id.clone();
                    guard.cycles_completed = 0;
                    guard.state = MacroState::SwitchingPersona;
                    Some(next)
                } else {
                    None
                };

                let snap = snapshot_from_runtime(&guard);
                emit_status(&app, &snap);
                next_persona
            };

            if let Some(next_p) = rotate_to {
                let old_win = {
                    let mut guard = self.inner.lock().expect("engine mutex poisoned");
                    guard.active_window.take()
                };
                destroy_browser_window(&app, old_win);
                emit_log(
                    &app,
                    "info",
                    &next_p.config.name,
                    format!(
                        "Auto-rotated to '{}' with fresh isolated profile.",
                        next_p.config.name
                    ),
                );
            }

            let cooldown = scaled_gaussian_ms(1600.0, 450.0, 900, 2800, self.current_speed_scale());
            if !cancellable_sleep(cooldown, &mut cancel_rx).await {
                break;
            }
        }

        let maybe_snap = {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            if guard.run_generation == generation {
                guard.running = false;
                guard.state = MacroState::Idle;
                guard.cancel_tx = None;
                Some(snapshot_from_runtime(&guard))
            } else {
                None
            }
        };
        if let Some(snap) = maybe_snap {
            emit_status(&app, &snap);
        }
    }

    /// Waits until `page_load_seq` advances past `before_seq`, eliminating missed-wakeup races.
    /// Returns `false` only if cancelled.
    async fn wait_for_page_load_since(
        &self,
        before_seq: u64,
        timeout: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        let mut seq_rx = {
            let guard = self.inner.lock().expect("engine mutex poisoned");
            guard.page_load_rx.clone()
        };

        if *seq_rx.borrow() > before_seq {
            return !is_cancelled(cancel_rx);
        }

        let wait_seq = async {
            while *seq_rx.borrow() <= before_seq {
                if seq_rx.changed().await.is_err() {
                    break;
                }
            }
        };

        tokio::select! {
            _ = wait_seq => true,
            _ = tokio::time::sleep(timeout) => true,
            _ = wait_cancelled(cancel_rx) => false,
        }
    }

    /// Waits briefly after a search submit to confirm the page actually navigated to results
    /// (either via a new `PageLoadEvent::Finished` or a SPA URL change like `?q=`).
    async fn wait_for_navigation_or_query(
        &self,
        webview: &WebviewWindow,
        before_seq: u64,
        seed_url: &str,
        timeout: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        let mut seq_rx = {
            let guard = self.inner.lock().expect("engine mutex poisoned");
            guard.page_load_rx.clone()
        };

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if is_cancelled(cancel_rx) {
                return false;
            }
            if *seq_rx.borrow() > before_seq {
                if let Ok(now_url) = webview.url() {
                    let s = now_url.as_str();
                    if s != seed_url || s.contains("q=") {
                        return true;
                    }
                }
            }
            if let Ok(now_url) = webview.url() {
                let s = now_url.as_str();
                if s != seed_url && (s.contains("q=") || s.contains("/search") || s.contains("/wiki/")) {
                    return true;
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let step = (deadline - now).min(Duration::from_millis(180));
            tokio::select! {
                _ = seq_rx.changed() => {}
                _ = tokio::time::sleep(step) => {}
                _ = wait_cancelled(cancel_rx) => return false,
            }
        }
    }

    async fn probe_search_input(
        &self,
        webview: &WebviewWindow,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Option<bool> {
        let nonce = random_nonce();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.pending_probe = Some(PendingBridgeRequest {
                nonce: nonce.clone(),
                tx,
            });
        }

        let prefix = format!("{PROBE_BRIDGE_PREFIX}{nonce}:");
        let prefix_json = serde_json::to_string(&prefix).ok()?;
        let js = format!(
            r#"(function() {{
  try {{
    var selectors = [
      'input[name="q"]',
      'textarea[name="q"]',
      'input#searchbox_input',
      'input#sb_form_q',
      'input[type="search"]',
      'input[name="search"]',
      'input[role="searchbox"]',
      'input[aria-label*="Search" i]'
    ];
    var found = null;
    for (var i = 0; i < selectors.length; i++) {{
      var el = document.querySelector(selectors[i]);
      if (el) {{
        var r = el.getBoundingClientRect();
        if (r.width > 40 && r.height > 12) {{
          found = el;
          break;
        }}
      }}
    }}
    var prev = document.title || '';
    var prefix = {prefix_json};
    document.title = prefix + (found ? '1' : '0');
    setTimeout(function() {{
      if (document.title.indexOf(prefix) === 0) {{
        document.title = prev;
      }}
    }}, 120);
  }} catch (_e) {{}}
}})();"#
        );

        if webview.eval(&js).is_err() {
            return Some(false);
        }

        tokio::select! {
            res = rx => res.ok().map(|v| v.trim() == "1"),
            _ = tokio::time::sleep(Duration::from_millis(1400)) => Some(false),
            _ = wait_cancelled(cancel_rx) => None,
        }
    }

    async fn type_query_human_like(
        &self,
        webview: &WebviewWindow,
        query: &str,
        scale: f64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        // Focus & clear search input using React/Preact-compatible native value setter.
        let focus_js = r#"(function() {
  try {
    var selectors = [
      'input#searchbox_input',
      'input#sb_form_q',
      'input[name="q"]',
      'textarea[name="q"]',
      'input[type="search"]',
      'input[name="search"]',
      'input[role="searchbox"]',
      'input[aria-label*="Search" i]'
    ];
    for (var i = 0; i < selectors.length; i++) {
      var el = document.querySelector(selectors[i]);
      if (el) {
        var r = el.getBoundingClientRect();
        if (r.width > 40 && r.height > 12) {
          el.focus();
          el.click();
          var proto = el.tagName === 'TEXTAREA'
            ? window.HTMLTextAreaElement.prototype
            : window.HTMLInputElement.prototype;
          var setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
          if (setter) setter.call(el, '');
          else el.value = '';
          el.dispatchEvent(new Event('input', { bubbles: true }));
          window.__algaeSearchEl = el;
          return;
        }
      }
    }
  } catch (_e) {}
})();"#;
        let _ = webview.eval(focus_js);

        if !cancellable_sleep(scaled_gaussian_ms(160.0, 50.0, 90, 280, scale), cancel_rx).await {
            return false;
        }

        // Type character-by-character with crisp, fluid cadence and React/Preact state sync.
        for ch in query.chars() {
            if is_cancelled(cancel_rx) {
                return false;
            }
            let ch_json = match serde_json::to_string(&ch.to_string()) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let step_js = format!(
                r#"(function() {{
  try {{
    var el = window.__algaeSearchEl || document.activeElement;
    if (!el || (el.tagName !== 'INPUT' && el.tagName !== 'TEXTAREA')) return;
    var ch = {ch_json};
    var nextVal = (el.value || '') + ch;
    var proto = el.tagName === 'TEXTAREA'
      ? window.HTMLTextAreaElement.prototype
      : window.HTMLInputElement.prototype;
    var setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
    if (setter) setter.call(el, nextVal);
    else el.value = nextVal;
    el.dispatchEvent(new KeyboardEvent('keydown', {{ key: ch, bubbles: true }}));
    try {{
      el.dispatchEvent(new InputEvent('input', {{ bubbles: true, data: ch, inputType: 'insertText' }}));
    }} catch (_ie) {{
      el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    }}
    el.dispatchEvent(new KeyboardEvent('keyup', {{ key: ch, bubbles: true }}));
  }} catch (_e) {{}}
}})();"#
            );
            let _ = webview.eval(&step_js);

            let delay = if ch == ' ' {
                scaled_gaussian_ms(95.0, 30.0, 45, 165, scale)
            } else {
                scaled_gaussian_ms(48.0, 18.0, 22, 95, scale)
            };
            if !cancellable_sleep(delay, cancel_rx).await {
                return false;
            }
        }

        if !cancellable_sleep(scaled_gaussian_ms(220.0, 70.0, 120, 380, scale), cancel_rx).await {
            return false;
        }

        // Submit cleanly: prefer clicking the actual search button inside the form (works on
        // DuckDuckGo React, Bing, Wikipedia), falling back to requestSubmit() / submit() / Enter.
        let submit_js = r#"(function() {
  try {
    var el = window.__algaeSearchEl || document.activeElement;
    if (!el) return;
    el.dispatchEvent(new Event('change', { bubbles: true }));
    var form = el.form || (el.closest ? el.closest('form') : null);
    if (form) {
      var btn = form.querySelector(
        'button[type="submit"], input[type="submit"], button[aria-label*="Search" i]'
      );
      if (btn && !btn.disabled) {
        btn.click();
        return;
      }
      if (typeof form.requestSubmit === 'function') {
        form.requestSubmit();
        return;
      }
      form.submit();
      return;
    }
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }));
    el.dispatchEvent(new KeyboardEvent('keypress', { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }));
    el.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }));
  } catch (_e) {}
})();"#;
        let _ = webview.eval(submit_js);
        true
    }

    async fn smooth_scroll_sequence(
        &self,
        webview: &WebviewWindow,
        bursts: usize,
        scale: f64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        for _ in 0..bursts {
            if is_cancelled(cancel_rx) {
                return false;
            }
            let (delta, anim_ms) = {
                let mut rng = rand::thread_rng();
                let d = if rng.gen_bool(0.14) {
                    -rng.gen_range(90..=180)
                } else {
                    rng.gen_range(280..=560)
                };
                (d, rng.gen_range(420..=680))
            };
            run_raf_smooth_scroll(webview, delta, anim_ms);

            let pause = scaled_gaussian_ms(950.0, 260.0, 550, 1600, scale);
            if !cancellable_sleep(pause, cancel_rx).await {
                return false;
            }
        }
        true
    }

    async fn read_and_scroll(
        &self,
        webview: &WebviewWindow,
        total_read_ms: u64,
        scale: f64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        let mut remaining = total_read_ms;
        while remaining > 0 {
            if is_cancelled(cancel_rx) {
                return false;
            }
            let chunk = scaled_gaussian_ms(2200.0, 650.0, 1200, 3600, scale)
                .as_millis()
                .min(u128::from(remaining)) as u64;

            if !cancellable_sleep(Duration::from_millis(chunk), cancel_rx).await {
                return false;
            }
            remaining = remaining.saturating_sub(chunk);

            if remaining > 650 {
                let (delta, anim_ms) = {
                    let mut rng = rand::thread_rng();
                    let d = if rng.gen_bool(0.16) {
                        -rng.gen_range(90..=190)
                    } else {
                        rng.gen_range(260..=580)
                    };
                    (d, rng.gen_range(450..=720))
                };
                run_raf_smooth_scroll(webview, delta, anim_ms);
            }
        }
        true
    }

    async fn extract_visible_links(
        &self,
        webview: &WebviewWindow,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Option<Vec<String>> {
        let nonce = random_nonce();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.inner.lock().expect("engine mutex poisoned");
            guard.pending_links = Some(PendingBridgeRequest {
                nonce: nonce.clone(),
                tx,
            });
        }

        let prefix = format!("{LINKS_BRIDGE_PREFIX}{nonce}:");
        let prefix_json = serde_json::to_string(&prefix).ok()?;

        // Prioritize real organic SERP / article anchors first so DuckDuckGo, Bing, and Wikipedia
        // return crisp organic results instead of header/footer nav links.
        let js = format!(
            r#"(function() {{
  try {{
    var prioritySelectors = [
      'a[data-testid="result-title-a"]',
      'article h2 a[href]',
      'a.result__a',
      'li.b_algo h2 a[href]',
      '#mw-content-text p a[href]',
      'main a[href]',
      'article a[href]',
      'a[href]'
    ];
    var out = [];
    var seen = Object.create(null);
    var totalChars = 2;
    for (var s = 0; s < prioritySelectors.length && out.length < 40; s++) {{
      var anchors = document.querySelectorAll(prioritySelectors[s]);
      for (var i = 0; i < anchors.length && out.length < 40; i++) {{
        var a = anchors[i];
        var href = a.href;
        if (!href || href.length > 360) continue;
        if (href.indexOf('http://') !== 0 && href.indexOf('https://') !== 0) continue;
        if (seen[href]) continue;
        var text = (a.innerText || a.textContent || '').trim();
        if (text.length < 4) continue;
        var rect = a.getBoundingClientRect();
        if (rect.width < 10 || rect.height < 8) continue;
        if (totalChars + href.length + 4 > 5800) break;
        seen[href] = true;
        out.push(href);
        totalChars += href.length + 4;
      }}
    }}
    var prev = document.title || '';
    var prefix = {prefix_json};
    document.title = prefix + JSON.stringify(out);
    setTimeout(function() {{
      if (document.title.indexOf(prefix) === 0) {{
        document.title = prev;
      }}
    }}, 120);
  }} catch (_e) {{}}
}})();"#
        );

        if webview.eval(&js).is_err() {
            return Some(Vec::new());
        }

        tokio::select! {
            res = rx => {
                let raw = res.ok()?;
                serde_json::from_str::<Vec<String>>(&raw).ok()
            }
            _ = tokio::time::sleep(Duration::from_millis(2200)) => Some(Vec::new()),
            _ = wait_cancelled(cancel_rx) => None,
        }
    }
}

/// Injects a smooth cubic ease-in-out `requestAnimationFrame` scroll that works consistently
/// across WebKitGTK (Linux), WebView2 (Windows), and WKWebView (macOS).
fn run_raf_smooth_scroll(webview: &WebviewWindow, delta_px: i32, duration_ms: u32) {
    let js = format!(
        r#"(function() {{
  try {{
    var startY = window.scrollY || document.documentElement.scrollTop || 0;
    var delta = {delta_px};
    var dur = {duration_ms};
    var startT = null;
    function step(ts) {{
      if (startT === null) startT = ts;
      var t = Math.min(1, (ts - startT) / dur);
      var eased = t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
      window.scrollTo(0, Math.round(startY + delta * eased));
      if (t < 1) requestAnimationFrame(step);
    }}
    requestAnimationFrame(step);
  }} catch (_e) {{}}
}})();"#
    );
    let _ = webview.eval(&js);
}

fn destroy_browser_window(app: &AppHandle, old: Option<ActiveBrowserWindow>) {
    if let Some(old_win) = old {
        old_win.allow_close.store(true, Ordering::SeqCst);
        if let Some(win) = app.get_webview_window(&old_win.label) {
            let _ = win.destroy();
        }
    }
}

fn active_persona_clone(guard: &EngineRuntime) -> Option<Persona> {
    guard
        .personas
        .iter()
        .find(|p| p.id == guard.active_persona_id)
        .or_else(|| guard.personas.first())
        .cloned()
}

fn active_persona_name(guard: &EngineRuntime) -> String {
    guard
        .personas
        .iter()
        .find(|p| p.id == guard.active_persona_id)
        .map(|p| p.config.name.clone())
        .unwrap_or_else(|| guard.active_persona_id.clone())
}

fn snapshot_from_runtime(guard: &EngineRuntime) -> EngineStatusSnapshot {
    EngineStatusSnapshot {
        running: guard.running,
        browser_visible: guard.browser_visible,
        active_persona_id: guard.active_persona_id.clone(),
        active_persona_name: active_persona_name(guard),
        state: guard.state.label().to_string(),
        current_url: guard.current_url.clone(),
        last_query: guard.last_query.clone(),
        auto_rotate: guard.auto_rotate,
        rotate_every_cycles: guard.rotate_every_cycles,
        cycles_completed: guard.cycles_completed,
        speed: guard.speed.as_str().to_string(),
        personas_dir: guard.personas_dir.display().to_string(),
    }
}

pub fn emit_log(app: &AppHandle, level: &str, persona: &str, message: impl Into<String>) {
    let payload = MacroLogEvent {
        timestamp: Local::now().format("%H:%M:%S").to_string(),
        level: level.to_string(),
        persona: persona.to_string(),
        message: message.into(),
    };
    let _ = app.emit("macro-log", payload);
}

pub fn emit_status(app: &AppHandle, snapshot: &EngineStatusSnapshot) {
    let _ = app.emit("macro-status", snapshot);
}

fn is_cancelled(cancel_rx: &watch::Receiver<bool>) -> bool {
    *cancel_rx.borrow()
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
}

async fn cancellable_sleep(duration: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if is_cancelled(cancel_rx) {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = wait_cancelled(cancel_rx) => false,
    }
}

/// Generates a Gaussian-distributed duration via Box-Muller transform, clamped to `[min_ms, max_ms]`.
pub fn gaussian_duration_ms(mean_ms: f64, std_ms: f64, min_ms: u64, max_ms: u64) -> Duration {
    let mut rng = rand::thread_rng();
    let u1: f64 = rng.gen::<f64>().max(1e-9);
    let u2: f64 = rng.gen::<f64>();
    let z0 = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
    let sample = (mean_ms + z0 * std_ms).round();
    let clamped = sample.clamp(min_ms as f64, max_ms as f64) as u64;
    Duration::from_millis(clamped)
}

fn scaled_gaussian_ms(mean_ms: f64, std_ms: f64, min_ms: u64, max_ms: u64, scale: f64) -> Duration {
    let s = scale.clamp(0.35, 2.5);
    gaussian_duration_ms(
        mean_ms * s,
        std_ms * s,
        ((min_ms as f64) * s).round().max(15.0) as u64,
        ((max_ms as f64) * s).round().max(30.0) as u64,
    )
}

fn random_nonce() -> String {
    let val: u64 = rand::thread_rng().gen();
    format!("{val:016x}")
}

fn parse_bridge_message<'a>(title: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let rest = title.strip_prefix(prefix)?;
    let (nonce, payload) = rest.split_once(':')?;
    if nonce.len() != 16 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((nonce, payload))
}

fn is_search_engine_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    SEARCH_ENGINE_HOSTS
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

fn build_direct_search_url(seed_url: &str, query: &str) -> Option<String> {
    let parsed = Url::parse(seed_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.contains("duckduckgo.com") {
        let mut target = Url::parse("https://duckduckgo.com/").ok()?;
        target.query_pairs_mut().append_pair("q", query);
        Some(target.to_string())
    } else if host.contains("bing.com") {
        let mut target = Url::parse("https://www.bing.com/search").ok()?;
        target.query_pairs_mut().append_pair("q", query);
        Some(target.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaussian_duration_stays_within_bounds() {
        for _ in 0..200 {
            let d = gaussian_duration_ms(4500.0, 1200.0, 3000, 7000);
            assert!(d >= Duration::from_millis(3000));
            assert!(d <= Duration::from_millis(7000));
        }
    }

    #[test]
    fn speed_profile_scales_cleanly() {
        assert_eq!(SpeedProfile::from_str_id("brisk"), SpeedProfile::Brisk);
        assert_eq!(SpeedProfile::from_str_id("chill"), SpeedProfile::Chill);
        assert_eq!(SpeedProfile::from_str_id("unknown"), SpeedProfile::Normal);
        assert!(SpeedProfile::Brisk.scale() < SpeedProfile::Normal.scale());
        assert!(SpeedProfile::Normal.scale() < SpeedProfile::Chill.scale());
    }

    #[test]
    fn bridge_message_parser_validates_nonce_format() {
        let ok = parse_bridge_message(
            "__ALGAE_LINKS__:0123456789abcdef:[\"https://example.com/a\"]",
            LINKS_BRIDGE_PREFIX,
        );
        assert_eq!(ok, Some(("0123456789abcdef", "[\"https://example.com/a\"]")));

        assert_eq!(
            parse_bridge_message("__ALGAE_LINKS__:short:[]", LINKS_BRIDGE_PREFIX),
            None
        );
        assert_eq!(
            parse_bridge_message("Regular Page Title", LINKS_BRIDGE_PREFIX),
            None
        );
    }

    #[test]
    fn direct_search_url_encodes_query_safely() {
        let url = build_direct_search_url("https://duckduckgo.com/", "best espresso under $500")
            .expect("duckduckgo search url");
        assert!(url.starts_with("https://duckduckgo.com/?q="));
        assert!(url.contains("espresso"));
        assert!(build_direct_search_url("https://en.wikipedia.org/wiki/Sports_car", "test").is_none());
    }
}
