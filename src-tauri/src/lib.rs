mod automations;
mod cast;
mod demo;
mod dto;
mod fans;
mod mcp;

use crate::dto::{
    AppSnapshot, LightDto, SettingsDto, SettingsPatch, all_icons_dto, all_scenes_dto,
};
use limelight_core::{
    AppSettings, Command, DeviceMeta, DeviceTarget, Event, LightEngine, LightIconKind, LightMode,
    Rgb, SavedDeviceRecord, SmartLight, Storage, ThemeMode, UniversalLightService, WizScene,
};
use limelight_platform::{
    AppPaths, NativeNotifier, NativeWindowEffects, Notifier, OsAppPaths, WindowEffects,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::Wry;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewWindow};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

const STATE_EVENT: &str = "limelight://state";
const TRAY_ID: &str = "limelight-tray";
const MAIN_WINDOW: &str = "main";
/// Passed by the sign-in launcher: start in the tray without opening the window.
const HIDDEN_ARG: &str = "--hidden";

struct AppState {
    /// Sample lights are shown and no commands reach the network.
    demo_mode: bool,
    /// Started with `--demo` (no engine); demo cannot be switched off.
    demo_locked: bool,
    lights: Vec<SmartLight>,
    /// Real devices parked while demo mode is switched on at runtime.
    real_lights: Vec<SmartLight>,
    settings: AppSettings,
    selected_ip: Option<String>,
    is_scanning: bool,
    is_refreshing: bool,
    status_message: Option<String>,
    engine: LightEngine,
    window_effects: NativeWindowEffects,
    notifier: NativeNotifier,
    cast: cast::CastState,
    fans: limelight_atomberg::FanController,
    /// Whether the OS launches Zuri at sign-in; the OS owns this, so it is cached here.
    start_with_os: bool,
    /// Wakes the automation scheduler when automations change.
    automations_changed: std::sync::mpsc::Sender<()>,
}

impl AppState {
    fn snapshot(&self) -> AppSnapshot {
        AppSnapshot {
            lights: self.lights.iter().map(LightDto::from).collect(),
            settings: SettingsDto {
                start_with_os: self.start_with_os,
                ..SettingsDto::from(&self.settings)
            },
            selected_ip: self.selected_ip.clone(),
            is_scanning: self.is_scanning,
            is_refreshing: self.is_refreshing,
            status_message: self.status_message.clone(),
            demo_mode: self.demo_mode,
            demo_locked: self.demo_locked,
            scenes: all_scenes_dto(),
            icon_kinds: all_icons_dto(),
            cast: self.cast.dto(&self.settings.device_meta),
            fans: fans::dto(&self.fans, &self.settings.device_meta),
        }
    }

    /// Swaps between sample lights and the user's real devices.
    fn set_demo(&mut self, on: bool) {
        if self.demo_locked || self.demo_mode == on {
            return;
        }
        self.demo_mode = on;
        self.is_scanning = false;
        self.is_refreshing = false;
        if on {
            self.real_lights = std::mem::replace(&mut self.lights, demo::sample_lights());
            self.status_message = Some("Demo mode: showing sample lights".to_owned());
        } else {
            self.lights = std::mem::take(&mut self.real_lights);
            self.status_message = None;
            if !self.lights.is_empty() {
                self.is_refreshing = true;
                let targets = self.lights.iter().map(Self::target_for).collect();
                self.engine.send(Command::RefreshAll(targets));
            }
        }
        self.selected_ip = self.lights.first().map(|l| l.ip_address.clone());
    }

    fn save_devices(&self) {
        if self.demo_mode {
            return;
        }
        let records: Vec<SavedDeviceRecord> =
            self.lights.iter().map(SavedDeviceRecord::from).collect();
        self.engine.send(Command::SaveDevices(records));
    }

    fn save_settings(&self) {
        if !self.demo_mode {
            self.engine
                .send(Command::SaveSettings(self.settings.clone()));
        }
    }

    /// Sets power, and optionally brightness and white temperature, on every light
    /// `matches` picks. Returns how many lights it changed.
    fn apply_lights(
        &mut self,
        matches: impl Fn(&SmartLight) -> bool,
        is_on: bool,
        brightness: Option<u8>,
        kelvin: Option<u16>,
    ) -> usize {
        let demo = self.demo_mode;
        let mut targets = Vec::new();
        for light in self.lights.iter_mut().filter(|l| matches(l)) {
            light.is_on = is_on;
            let target = Self::target_for(light);
            if is_on {
                if let Some(b) = brightness {
                    light.brightness = b.clamp(1, 100);
                    if !demo {
                        self.engine.send(Command::SetBrightness {
                            target: target.clone(),
                            brightness: light.brightness,
                        });
                    }
                }
                if let Some(k) = kelvin {
                    light.color_temperature = k.clamp(2000, 6500);
                    light.current_mode = LightMode::Temperature;
                    if !demo {
                        self.engine.send(Command::SetColorTemperature {
                            target: target.clone(),
                            kelvin: light.color_temperature,
                        });
                    }
                }
            }
            targets.push(target);
        }
        let changed = targets.len();
        if !demo && !targets.is_empty() {
            self.engine.send(Command::SetAllPower { targets, is_on });
        }
        changed
    }

    /// The room a light is shown under; lights without one belong to "Default".
    fn room_of(light: &SmartLight) -> &str {
        let room = light.room.trim();
        if room.is_empty() { "Default" } else { room }
    }

    /// The room a non-light device (fan, cast) is shown under; defaults to "Default".
    fn device_room<'a>(settings: &'a AppSettings, kind: &str, id: &str) -> &'a str {
        let key = format!("{kind}:{id}");
        settings
            .device_meta
            .get(&key)
            .map(|m| m.room.trim())
            .filter(|r| !r.is_empty())
            .unwrap_or("Default")
    }

    fn target_for(light: &SmartLight) -> DeviceTarget {
        DeviceTarget {
            protocol: light.protocol,
            ip_address: light.ip_address.clone(),
            mac_address: light.mac_address.clone(),
        }
    }

    fn apply_acrylic(&self, window: &WebviewWindow) {
        apply_backdrop(&self.window_effects, &self.settings, window);
    }
}

/// Applies the acrylic window backdrop. Reaching the native window handle waits on the
/// main thread, so background threads call this with a settings copy, never while
/// holding the app-state lock.
fn apply_backdrop(effects: &NativeWindowEffects, settings: &AppSettings, window: &WebviewWindow) {
    {
        let dark_mode = settings.theme_mode != ThemeMode::Light;
        let base: (u8, u8, u8) = if dark_mode {
            (12, 13, 18)
        } else {
            (242, 244, 249)
        };
        let tint_rgb = if settings.accent_tint_enabled {
            let k = if dark_mode { 0.12_f32 } else { 0.14_f32 };
            let a = settings.accent_color;
            (
                (f32::from(base.0) + (f32::from(a.r) - f32::from(base.0)) * k).round() as u8,
                (f32::from(base.1) + (f32::from(a.g) - f32::from(base.1)) * k).round() as u8,
                (f32::from(base.2) + (f32::from(a.b) - f32::from(base.2)) * k).round() as u8,
            )
        } else {
            base
        };
        let transparency_enabled = settings.transparency_enabled;
        let opacity = settings.window_opacity as f32;
        let effects = *effects;
        // AppKit views and the Metal layer behind the macOS backdrop are
        // main-thread only, and this is called from the event bridge too.
        let target = window.clone();
        let _ = window.run_on_main_thread(move || {
            effects.apply_acrylic(&target, transparency_enabled, opacity, tint_rgb, dark_mode);
        });
    }
}

impl AppState {
    fn tray_tooltip(&self) -> String {
        let total = self.lights.len();
        let lights = if total == 0 {
            "No lights connected".to_owned()
        } else {
            let active = self.lights.iter().filter(|l| l.is_on).count();
            format!("{active}/{total} lights on")
        };
        match self.cast.active_name() {
            Some(name) => format!("Zuri — {lights} · Casting to {name}"),
            None => format!("Zuri — {lights}"),
        }
    }
}

struct SharedState(Arc<Mutex<AppState>>);

fn emit_snapshot(app: &AppHandle, state: &Arc<Mutex<AppState>>) {
    let (snapshot, tooltip) = {
        let guard = state.lock().expect("app state lock poisoned");
        (guard.snapshot(), guard.tray_tooltip())
    };
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(tooltip));
    }
    let _ = app.emit(STATE_EVENT, snapshot);
}

fn find_light_mut<'a>(
    lights: &'a mut [SmartLight],
    ip: &str,
) -> Result<&'a mut SmartLight, String> {
    lights
        .iter_mut()
        .find(|l| l.ip_address == ip)
        .ok_or_else(|| format!("Light not found for IP {ip}"))
}

#[tauri::command]
fn get_snapshot(state: State<'_, SharedState>) -> AppSnapshot {
    let guard = state.0.lock().expect("app state lock poisoned");
    guard.snapshot()
}

#[tauri::command]
fn select_light(ip: String, state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    guard.selected_ip = Some(ip);
    guard.snapshot()
}

#[tauri::command]
fn toggle_light(
    ip: String,
    select_only: bool,
    app: AppHandle,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let snapshot = {
        let mut guard = state.0.lock().expect("app state lock poisoned");
        let demo = guard.demo_mode;
        let cmd = {
            let light = find_light_mut(&mut guard.lights, &ip)?;
            if !select_only {
                light.is_on = !light.is_on;
                let target = AppState::target_for(light);
                Some(Command::SetPower {
                    target,
                    is_on: light.is_on,
                })
            } else {
                None
            }
        };
        if let Some(c) = cmd
            && !demo
        {
            guard.engine.send(c);
        }
        guard.selected_ip = Some(ip);
        guard.snapshot()
    };
    emit_snapshot(&app, &state.0);
    Ok(snapshot)
}

#[tauri::command]
fn set_light_power(
    ip: String,
    is_on: bool,
    app: AppHandle,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let snapshot = {
        let mut guard = state.0.lock().expect("app state lock poisoned");
        let demo = guard.demo_mode;
        let target = {
            let light = find_light_mut(&mut guard.lights, &ip)?;
            light.is_on = is_on;
            AppState::target_for(light)
        };
        if !demo {
            guard.engine.send(Command::SetPower { target, is_on });
        }
        guard.snapshot()
    };
    emit_snapshot(&app, &state.0);
    Ok(snapshot)
}

#[tauri::command]
fn set_room_power(
    room: String,
    is_on: bool,
    app: AppHandle,
    state: State<'_, SharedState>,
) -> AppSnapshot {
    let snapshot = {
        let mut guard = state.0.lock().expect("app state lock poisoned");
        let target_room = room.trim();
        guard.apply_lights(
            |l| AppState::room_of(l).eq_ignore_ascii_case(target_room),
            is_on,
            None,
            None,
        );
        let fan_ids: Vec<String> = guard
            .fans
            .fans()
            .into_iter()
            .filter(|f| {
                f.online && AppState::device_room(&guard.settings, "fan", &f.id).eq_ignore_ascii_case(target_room)
            })
            .map(|f| f.id)
            .collect();
        for fan_id in fan_ids {
            let _ = guard
                .fans
                .send(&fan_id, limelight_atomberg::FanCommand::Power(is_on));
        }
        guard.snapshot()
    };
    emit_snapshot(&app, &state.0);
    snapshot
}

#[tauri::command]
fn set_light_brightness(
    ip: String,
    brightness: u8,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let demo = guard.demo_mode;
    let clamped = brightness.clamp(1, 100);
    let target = {
        let light = find_light_mut(&mut guard.lights, &ip)?;
        light.brightness = clamped;
        AppState::target_for(light)
    };
    if !demo {
        guard.engine.send(Command::SetBrightness {
            target,
            brightness: clamped,
        });
    }
    Ok(guard.snapshot())
}

#[tauri::command]
fn set_light_temperature(
    ip: String,
    kelvin: u16,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let demo = guard.demo_mode;
    let clamped = kelvin.clamp(2000, 6500);
    let target = {
        let light = find_light_mut(&mut guard.lights, &ip)?;
        light.color_temperature = clamped;
        light.current_mode = LightMode::Temperature;
        light.is_on = true;
        AppState::target_for(light)
    };
    if !demo {
        guard.engine.send(Command::SetColorTemperature {
            target,
            kelvin: clamped,
        });
    }
    Ok(guard.snapshot())
}

#[tauri::command]
fn set_light_rgb(
    ip: String,
    r: u8,
    g: u8,
    b: u8,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let demo = guard.demo_mode;
    let rgb = Rgb::new(r, g, b);
    let target = {
        let light = find_light_mut(&mut guard.lights, &ip)?;
        light.color = rgb;
        light.current_mode = LightMode::Color;
        light.is_on = true;
        AppState::target_for(light)
    };
    if !demo {
        guard.engine.send(Command::SetRgb { target, rgb });
    }
    Ok(guard.snapshot())
}

#[tauri::command]
fn set_light_scene(
    ip: String,
    scene_id: u16,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let demo = guard.demo_mode;
    let scene_color = WizScene::find(scene_id).map(|s| s.color);
    let (target, speed) = {
        let light = find_light_mut(&mut guard.lights, &ip)?;
        light.current_scene_id = scene_id;
        light.current_mode = LightMode::Scene;
        if let Some(col) = scene_color {
            light.color = col;
        }
        light.is_on = true;
        (AppState::target_for(light), light.speed)
    };
    if !demo {
        guard.engine.send(Command::SetScene {
            target,
            scene_id,
            speed: Some(speed),
        });
    }
    Ok(guard.snapshot())
}

#[tauri::command]
fn update_light_settings(
    ip: String,
    custom_name: String,
    room: String,
    icon_type: LightIconKind,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    {
        let light = find_light_mut(&mut guard.lights, &ip)?;
        light.custom_name = custom_name.trim().to_owned();
        let trimmed_room = room.trim();
        light.room = if trimmed_room.is_empty() || trimmed_room.eq_ignore_ascii_case("Default") {
            String::new()
        } else {
            trimmed_room.to_owned()
        };
        light.icon_type = icon_type;
    }
    guard.save_devices();
    Ok(guard.snapshot())
}

#[tauri::command]
fn update_device_settings(
    kind: String,
    id: String,
    custom_name: String,
    room: String,
    icon_type: String,
    app: AppHandle,
    state: State<'_, SharedState>,
) -> Result<AppSnapshot, String> {
    if kind != "fan" && kind != "cast" {
        return Err(format!("Unsupported device kind: {kind}"));
    }
    let snapshot = {
        let mut guard = state.0.lock().expect("app state lock poisoned");
        let key = format!("{kind}:{id}");
        let trimmed_room = room.trim();
        let stored_room = if trimmed_room.is_empty() || trimmed_room.eq_ignore_ascii_case("Default") {
            String::new()
        } else {
            trimmed_room.to_owned()
        };
        guard.settings.device_meta.insert(
            key,
            DeviceMeta {
                custom_name: custom_name.trim().to_owned(),
                room: stored_room,
                icon_type: icon_type.trim().to_owned(),
            },
        );
        guard.save_settings();
        guard.snapshot()
    };
    emit_snapshot(&app, &state.0);
    Ok(snapshot)
}

#[tauri::command]
fn remove_light(ip: String, app: AppHandle, state: State<'_, SharedState>) -> AppSnapshot {
    let snapshot = {
        let mut guard = state.0.lock().expect("app state lock poisoned");
        guard.lights.retain(|l| l.ip_address != ip);
        if guard.selected_ip.as_deref() == Some(&ip) {
            guard.selected_ip = guard.lights.first().map(|l| l.ip_address.clone());
        }
        guard.save_devices();
        guard.snapshot()
    };
    emit_snapshot(&app, &state.0);
    snapshot
}

#[tauri::command]
fn pulse_light(ip: String, state: State<'_, SharedState>) -> Result<(), String> {
    let guard = state.0.lock().expect("app state lock poisoned");
    if guard.demo_mode {
        return Ok(());
    }
    let light = guard
        .lights
        .iter()
        .find(|l| l.ip_address == ip)
        .ok_or_else(|| format!("Light not found for IP {ip}"))?;
    guard
        .engine
        .send(Command::PulseLight(AppState::target_for(light)));
    Ok(())
}

#[tauri::command]
fn reboot_light(ip: String, state: State<'_, SharedState>) -> Result<(), String> {
    let guard = state.0.lock().expect("app state lock poisoned");
    if guard.demo_mode {
        return Ok(());
    }
    let light = guard
        .lights
        .iter()
        .find(|l| l.ip_address == ip)
        .ok_or_else(|| format!("Light not found for IP {ip}"))?;
    guard
        .engine
        .send(Command::RebootLight(AppState::target_for(light)));
    Ok(())
}

#[tauri::command]
fn scan_network(state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    if guard.demo_mode {
        guard.is_scanning = false;
        guard.status_message = Some("Demo mode: showing sample devices".to_owned());
    } else {
        guard.is_scanning = true;
        guard.status_message = Some("Scanning local network...".to_owned());
        guard.engine.send(Command::ScanNetwork);
    }
    guard.snapshot()
}

#[tauri::command]
fn refresh_all(state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    if guard.demo_mode {
        guard.is_refreshing = false;
        guard.status_message = Some("Demo mode: refreshed sample devices".to_owned());
    } else if guard.lights.is_empty() {
        guard.is_refreshing = false;
        guard.status_message = Some("No saved devices to refresh".to_owned());
    } else {
        if !guard.is_refreshing {
            guard.is_refreshing = true;
            let targets = guard.lights.iter().map(AppState::target_for).collect();
            guard.engine.send(Command::RefreshAll(targets));
        }
        guard.status_message = Some("Refreshing devices...".to_owned());
    }
    guard.snapshot()
}

#[tauri::command]
fn add_light_by_ip(ip: String, state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let trimmed = ip.trim().to_owned();
    if !trimmed.is_empty() {
        if !guard.demo_mode {
            guard.engine.send(Command::AddLightByIp(trimmed.clone()));
        }
        guard.status_message = Some(format!("Probing {trimmed}..."));
    }
    guard.snapshot()
}

#[tauri::command]
fn update_settings(
    patch: SettingsPatch,
    window: WebviewWindow,
    app: AppHandle,
    state: State<'_, SharedState>,
) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    if let Some(demo) = patch.demo_mode
        && !guard.demo_locked
    {
        guard.settings.demo_mode = demo;
        guard.set_demo(demo);
        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            let _ = tray.set_tooltip(Some(guard.tray_tooltip()));
        }
    }
    if let Some(theme) = patch.theme_mode {
        guard.settings.theme_mode = theme;
    }
    if let Some(enabled) = patch.transparency_enabled {
        guard.settings.transparency_enabled = enabled;
    }
    if let Some(opacity) = patch.window_opacity {
        guard.settings.window_opacity = opacity.clamp(0.0, 0.90);
    }
    if let Some(accent) = patch.accent_color {
        guard.settings.accent_color = accent.into();
    }
    if let Some(accent_tint) = patch.accent_tint_enabled {
        guard.settings.accent_tint_enabled = accent_tint;
    }
    if let Some(keep) = patch.minimize_to_tray {
        guard.settings.minimize_to_tray = keep;
    }
    if let Some(on) = patch.start_with_os {
        let launcher = app.autolaunch();
        let result = if on {
            launcher.enable()
        } else {
            launcher.disable()
        };
        match result {
            Ok(()) => guard.start_with_os = on,
            Err(e) => {
                guard.status_message = Some(format!("Couldn't change start with Windows: {e}"))
            }
        }
    }
    guard.apply_acrylic(&window);
    guard.save_settings();
    guard.snapshot()
}

#[tauri::command]
fn add_room(name: String, state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let trimmed = name.trim();
    if !trimmed.is_empty()
        && !guard
            .settings
            .rooms
            .iter()
            .any(|r| r.eq_ignore_ascii_case(trimmed))
    {
        guard.settings.rooms.push(trimmed.to_owned());
        guard.save_settings();
    }
    guard.snapshot()
}

#[tauri::command]
fn remove_room(name: String, state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    if guard.settings.rooms.len() > 1 {
        let removed = name.trim();
        guard
            .settings
            .rooms
            .retain(|r| !r.eq_ignore_ascii_case(removed));
        let mut lights_changed = false;
        for light in &mut guard.lights {
            if light.room.trim().eq_ignore_ascii_case(removed) {
                light.room = String::new();
                lights_changed = true;
            }
        }
        for meta in guard.settings.device_meta.values_mut() {
            if meta.room.trim().eq_ignore_ascii_case(removed) {
                meta.room = String::new();
            }
        }
        if lights_changed {
            guard.save_devices();
        }
        guard.save_settings();
    }
    guard.snapshot()
}

#[tauri::command]
fn save_preset_color(r: u8, g: u8, b: u8, state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let target = Rgb::new(r, g, b);
    guard.settings.custom_presets.retain(|c| *c != target);
    guard.settings.custom_presets.insert(0, target);
    guard.settings.custom_presets.truncate(8);
    guard.save_settings();
    guard.snapshot()
}

#[tauri::command]
fn remove_preset_color(r: u8, g: u8, b: u8, state: State<'_, SharedState>) -> AppSnapshot {
    let mut guard = state.0.lock().expect("app state lock poisoned");
    let target = Rgb::new(r, g, b);
    guard.settings.custom_presets.retain(|c| *c != target);
    guard.save_settings();
    guard.snapshot()
}

#[tauri::command]
fn minimize_window(window: WebviewWindow) -> Result<(), String> {
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn toggle_maximize_window(window: WebviewWindow) -> Result<bool, String> {
    let is_max = window.is_maximized().map_err(|e| e.to_string())?;
    if is_max {
        window.unmaximize().map_err(|e| e.to_string())?;
        Ok(false)
    } else {
        window.maximize().map_err(|e| e.to_string())?;
        Ok(true)
    }
}

#[tauri::command]
fn is_window_maximized(window: WebviewWindow) -> Result<bool, String> {
    window.is_maximized().map_err(|e| e.to_string())
}

#[tauri::command]
fn close_window(window: WebviewWindow) -> Result<(), String> {
    // With "keep running in the tray" on, the app outlives the window (see `run`).
    window.close().map_err(|e| e.to_string())
}

/// Shows the main window, creating it if it was closed to the tray. Closing destroys
/// the webview, so Zuri holds only its small Rust core in memory while in the tray.
fn show_main_window(app: &AppHandle, state: &Arc<Mutex<AppState>>) {
    if let Some(win) = app.get_webview_window(MAIN_WINDOW) {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        NativeWindowEffects.window_shown();
        return;
    }
    // Building a window from inside a tray or menu event handler can deadlock on
    // Windows, so build it on its own thread; Tauri hands the work to the event loop.
    let app = app.clone();
    let state = state.clone();
    std::thread::spawn(move || {
        if app.get_webview_window(MAIN_WINDOW).is_some() {
            return; // Another click got there first.
        }
        let Some(config) = app.config().app.windows.first() else {
            return;
        };
        let window =
            match tauri::WebviewWindowBuilder::from_config(&app, config).and_then(|b| b.build()) {
                Ok(window) => window,
                Err(e) => {
                    tracing::warn!("couldn't open the window: {e}");
                    return;
                }
            };
        let settings = state.lock().expect("app state lock poisoned").settings.clone();
        apply_backdrop(&NativeWindowEffects, &settings, &window);
        let _ = window.set_focus();
        // Polling paused while the window was closed; catch up now.
        let mut guard = state.lock().expect("app state lock poisoned");
        if !guard.demo_mode && !guard.lights.is_empty() && !guard.is_refreshing {
            guard.is_refreshing = true;
            let targets = guard.lights.iter().map(AppState::target_for).collect();
            guard.engine.send(Command::RefreshAll(targets));
        }
        guard.cast.search();
    });
}

fn tray_menu(app: &AppHandle, cast_view: &cast::CastMenuView) -> tauri::Result<Menu<Wry>> {
    let show_item = MenuItem::with_id(app, "show", "Open Zuri", true, None::<&str>)?;
    let all_on_item = MenuItem::with_id(app, "all_on", "Turn All Lights On", true, None::<&str>)?;
    let all_off_item =
        MenuItem::with_id(app, "all_off", "Turn All Lights Off", true, None::<&str>)?;
    let scan_item = MenuItem::with_id(app, "scan", "Discover Lights", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Zuri", true, None::<&str>)?;

    let cast_menu = cast_view.submenu(app)?;
    Menu::with_items(
        app,
        &[
            &show_item,
            &PredefinedMenuItem::separator(app)?,
            &cast_menu,
            &PredefinedMenuItem::separator(app)?,
            &all_on_item,
            &all_off_item,
            &scan_item,
            &PredefinedMenuItem::separator(app)?,
            &quit_item,
        ],
    )
}

fn setup_tray(app: &AppHandle, state: Arc<Mutex<AppState>>) -> tauri::Result<()> {
    let cast_view = state
        .lock()
        .expect("app state lock poisoned")
        .cast
        .menu_view();
    let menu = tray_menu(app, &cast_view)?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("Zuri — home control")
        .show_menu_on_left_click(false);

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    let state_menu = state.clone();
    let state_click = state;

    builder
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "show" => show_main_window(app, &state_menu),
            "all_on" | "all_off" => {
                let is_on = event.id().as_ref() == "all_on";
                state_menu
                    .lock()
                    .expect("app state lock poisoned")
                    .apply_lights(|_| true, is_on, None, None);
                emit_snapshot(app, &state_menu);
            }
            "scan" => {
                {
                    let mut guard = state_menu.lock().expect("app state lock poisoned");
                    if !guard.demo_mode {
                        guard.is_scanning = true;
                        guard.status_message = Some("Scanning local network...".to_owned());
                        guard.engine.send(Command::ScanNetwork);
                    }
                }
                emit_snapshot(app, &state_menu);
            }
            "quit" => {
                if let Ok(mut guard) = state_menu.lock() {
                    guard.cast.stop();
                }
                app.exit(0);
            }
            other => {
                cast::handle_menu(app, &state_menu, other);
            }
        })
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                show_main_window(app, &state_click);
                emit_snapshot(app, &state_click);
            }
        })
        .build(app)?;

    Ok(())
}

fn spawn_event_bridge(
    app: AppHandle,
    state: Arc<Mutex<AppState>>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
) {
    std::thread::Builder::new()
        .name("limelight-event-bridge".into())
        .spawn(move || {
            while let Some(ev) = rx.blocking_recv() {
                let mut should_apply_acrylic = false;
                let mut backdrop_settings: Option<AppSettings> = None;
                let mut notification: Option<(String, String)> = None;

                {
                    let mut guard = state.lock().expect("app state lock poisoned");
                    match ev {
                        Event::Initialized {
                            settings,
                            saved_devices,
                        } => {
                            guard.settings = settings;
                            let _ = guard.automations_changed.send(());
                            should_apply_acrylic = true;
                            if !guard.demo_locked {
                                guard.lights =
                                    saved_devices.into_iter().map(SmartLight::from).collect();
                                if guard.selected_ip.is_none() {
                                    guard.selected_ip =
                                        guard.lights.first().map(|l| l.ip_address.clone());
                                }
                                if guard.settings.demo_mode {
                                    guard.set_demo(true);
                                } else if !guard.lights.is_empty() {
                                    guard.is_refreshing = true;
                                    let targets =
                                        guard.lights.iter().map(AppState::target_for).collect();
                                    guard.engine.send(Command::RefreshAll(targets));
                                }
                            }
                        }
                        // Late network results must not touch the sample lights.
                        Event::ScanCompleted(_)
                        | Event::RefreshCompleted(_)
                        | Event::DeviceProbed { .. }
                        | Event::PowerResult { .. }
                            if guard.demo_mode =>
                        {
                            guard.is_scanning = false;
                            guard.is_refreshing = false;
                        }
                        Event::ScanCompleted(found) => {
                            guard.is_scanning = false;
                            let found_count = found.len();
                            for fresh in found {
                                if let Some(existing) = guard.lights.iter_mut().find(|l| {
                                    l.same_mac(&fresh.mac_address)
                                        || l.ip_address == fresh.ip_address
                                }) {
                                    let old_ip = existing.ip_address.clone();
                                    existing.apply_probe_update(&fresh);
                                    let new_ip = existing.ip_address.clone();
                                    if guard.selected_ip.as_deref() == Some(old_ip.as_str()) {
                                        guard.selected_ip = Some(new_ip);
                                    }
                                } else {
                                    guard.lights.push(fresh);
                                }
                            }
                            if guard.selected_ip.is_none() {
                                guard.selected_ip =
                                    guard.lights.first().map(|l| l.ip_address.clone());
                            }
                            guard.save_devices();
                            let total = guard.lights.len();
                            guard.status_message =
                                Some(format!("Scan complete · {total} device(s)"));
                            if guard.settings.notifications_enabled && found_count > 0 {
                                notification = Some((
                                    "Zuri Discovery".to_owned(),
                                    format!("Found {found_count} smart light(s) on your network."),
                                ));
                            }
                        }
                        Event::RefreshCompleted(updates) => {
                            guard.is_refreshing = false;
                            let mut ip_changed = false;
                            for (old_ip, maybe) in updates {
                                let matched_idx = guard.lights.iter().position(|l| {
                                    l.ip_address == old_ip
                                        || maybe
                                            .as_ref()
                                            .is_some_and(|fresh| l.same_mac(&fresh.mac_address))
                                });
                                if let Some(idx) = matched_idx {
                                    if let Some(fresh) = maybe {
                                        if guard.lights[idx].ip_address != fresh.ip_address {
                                            ip_changed = true;
                                            if guard.selected_ip.as_deref() == Some(old_ip.as_str())
                                            {
                                                guard.selected_ip = Some(fresh.ip_address.clone());
                                            }
                                        }
                                        guard.lights[idx].apply_probe_update(&fresh);
                                    } else {
                                        guard.lights[idx].is_online = false;
                                    }
                                }
                            }
                            if ip_changed {
                                guard.save_devices();
                            }
                            if guard.status_message.as_deref() == Some("Refreshing devices...") {
                                let online = guard.lights.iter().filter(|l| l.is_online).count();
                                let total = guard.lights.len();
                                guard.status_message = Some(if total == 0 {
                                    "No saved devices to refresh".to_owned()
                                } else {
                                    format!("Refresh complete · {online}/{total} online")
                                });
                            }
                        }
                        Event::PowerResult { ip, success, .. } => {
                            if success
                                && let Some(existing) =
                                    guard.lights.iter_mut().find(|l| l.ip_address == ip)
                            {
                                existing.is_online = true;
                            }
                        }
                        Event::DeviceProbed { ip, result } => {
                            if let Some(fresh) = result {
                                let name = fresh.display_name();
                                if let Some(existing) = guard
                                    .lights
                                    .iter_mut()
                                    .find(|l| l.ip_address == fresh.ip_address)
                                {
                                    existing.apply_probe_update(&fresh);
                                } else {
                                    guard.lights.push(fresh);
                                }
                                guard.selected_ip = Some(ip.clone());
                                guard.save_devices();
                                guard.status_message = Some(format!("Added device at {ip}"));
                                if guard.settings.notifications_enabled {
                                    notification = Some((
                                        "Light Added".to_owned(),
                                        format!("{name} ({ip}) is ready."),
                                    ));
                                }
                            } else {
                                guard.status_message =
                                    Some(format!("No supported light responded at {ip}"));
                            }
                        }
                        Event::Error(msg) => {
                            guard.is_scanning = false;
                            guard.status_message = Some(msg);
                        }
                        _ => {}
                    }

                    if should_apply_acrylic {
                        backdrop_settings = Some(guard.settings.clone());
                    }
                }

                if let Some(settings) = backdrop_settings
                    && let Some(win) = app.get_webview_window("main")
                {
                    apply_backdrop(&NativeWindowEffects, &settings, &win);
                }

                if let Some((title, body)) = notification {
                    let guard = state.lock().expect("app state lock poisoned");
                    guard.notifier.notify(&title, &body);
                }

                emit_snapshot(&app, &state);
            }
        })
        .expect("failed to spawn limelight-event-bridge");
}

/// Polls the lights for changes made elsewhere, only while the window is open: in the
/// tray nothing shows them, and opening the window refreshes at once.
fn spawn_refresh_loop(app: AppHandle, state: Arc<Mutex<AppState>>) {
    std::thread::Builder::new()
        .name("limelight-refresh-loop".into())
        .spawn(move || {
            loop {
                let interval = state
                    .lock()
                    .expect("app state lock poisoned")
                    .settings
                    .refresh_interval_secs();
                std::thread::sleep(Duration::from_secs(interval));
                if app.get_webview_window(MAIN_WINDOW).is_none() {
                    continue;
                }
                let mut guard = state.lock().expect("app state lock poisoned");
                if guard.demo_mode
                    || guard.lights.is_empty()
                    || guard.is_refreshing
                    || guard.is_scanning
                {
                    continue;
                }
                guard.is_refreshing = true;
                let targets = guard.lights.iter().map(AppState::target_for).collect();
                guard.engine.send(Command::RefreshAll(targets));
            }
        })
        .expect("failed to spawn limelight-refresh-loop");
}

/// Runs the MCP server on stdin/stdout instead of the app (`zuri --mcp`).
pub fn run_mcp() {
    mcp::run();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let demo_mode = std::env::args().any(|arg| arg == "--demo");
    let paths = if demo_mode {
        OsAppPaths::from_root(std::env::temp_dir().join("limelight-demo"))
    } else {
        OsAppPaths::new()
    };

    let storage = Storage::new(
        paths.data_dir().to_path_buf(),
        paths.model_dir().to_path_buf(),
        paths.legacy_devices_paths(),
    );

    let (mut engine, lights) = if demo_mode {
        (LightEngine::detached(), demo::sample_lights())
    } else {
        let eng = LightEngine::spawn(storage, UniversalLightService::new(), Arc::new(|| {}));
        eng.send(Command::Initialize);
        (eng, Vec::new())
    };

    let events_rx = engine.take_events();
    let mut cast_state = cast::CastState::new(limelight_cast::CastController::spawn());
    let cast_rx = cast_state.take_events();
    let mut fan_controller = limelight_atomberg::FanController::spawn();
    let fans_rx = fan_controller.take_events();
    let selected_ip = lights.first().map(|l| l.ip_address.clone());
    let start_hidden = std::env::args().any(|arg| arg == HIDDEN_ARG);
    let (automations_tx, automations_rx) = std::sync::mpsc::channel();

    let shared = Arc::new(Mutex::new(AppState {
        demo_mode,
        demo_locked: demo_mode,
        lights,
        real_lights: Vec::new(),
        settings: AppSettings::default(),
        selected_ip,
        is_scanning: false,
        is_refreshing: false,
        status_message: None,
        engine,
        window_effects: NativeWindowEffects,
        notifier: NativeNotifier,
        cast: cast_state,
        fans: fan_controller,
        start_with_os: false,
        automations_changed: automations_tx,
    }));

    let state_for_setup = shared.clone();

    let state_for_exit = shared.clone();
    let state_for_second = shared.clone();

    tauri::Builder::default()
        // One Zuri at a time: a second launch (Start menu while it sits in the tray)
        // opens the running one's window instead of a second tray icon and scheduler.
        .plugin(tauri_plugin_single_instance::init(move |app, _args, _cwd| {
            show_main_window(app, &state_for_second);
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![HIDDEN_ARG]),
        ))
        .manage(SharedState(shared))
        .setup(move |app| {
            let start_with_os = app.autolaunch().is_enabled().unwrap_or(false);
            state_for_setup
                .lock()
                .expect("app state lock poisoned")
                .start_with_os = start_with_os;
            if !start_hidden {
                show_main_window(app.handle(), &state_for_setup);
            }
            if let Err(err) = setup_tray(app.handle(), state_for_setup.clone()) {
                tracing::debug!("tray setup unavailable: {err}");
            }
            if let Some(rx) = events_rx {
                spawn_event_bridge(app.handle().clone(), state_for_setup.clone(), rx);
            }
            if !demo_mode {
                spawn_refresh_loop(app.handle().clone(), state_for_setup.clone());
            }
            automations::spawn_scheduler(
                app.handle().clone(),
                state_for_setup.clone(),
                automations_rx,
            );
            if let Some(rx) = cast_rx {
                cast::spawn_bridge(app.handle().clone(), state_for_setup.clone(), rx);
            }
            cast::spawn_rediscovery(app.handle().clone(), state_for_setup.clone());
            if let Some(rx) = fans_rx {
                fans::spawn_bridge(app.handle().clone(), state_for_setup.clone(), rx);
            }
            Ok(())
        })
        .on_window_event(move |_window, event| match event {
            // Window events arrive on the main thread, where the macOS
            // backdrop redraws at the new size.
            tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. } => {
                NativeWindowEffects.window_resized();
            }
            tauri::WindowEvent::Destroyed => {
                NativeWindowEffects.window_hidden();
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            select_light,
            toggle_light,
            set_light_power,
            set_room_power,
            set_light_brightness,
            set_light_temperature,
            set_light_rgb,
            set_light_scene,
            update_light_settings,
            update_device_settings,
            remove_light,
            pulse_light,
            reboot_light,
            scan_network,
            refresh_all,
            add_light_by_ip,
            update_settings,
            add_room,
            remove_room,
            save_preset_color,
            remove_preset_color,
            minimize_window,
            toggle_maximize_window,
            is_window_maximized,
            close_window,
            cast::cast_search,
            cast::cast_toggle,
            cast::cast_stop,
            fans::fan_command,
            automations::save_automation,
            automations::delete_automation,
            automations::run_automation,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ZURI")
        .run(move |app, event| {
            // The last window closed (code None, not an explicit quit): stay in the tray.
            if let RunEvent::ExitRequested { code: None, ref api, .. } = event
                && state_for_exit
                    .lock()
                    .map(|g| g.settings.minimize_to_tray)
                    .unwrap_or(false)
            {
                api.prevent_exit();
            }
            // Clicking the Dock icon while the window is in the tray.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } = event
            {
                show_main_window(app, &state_for_exit);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = app;
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_snapshot_contains_6_lights_33_scenes_and_12_icons() {
        let state = AppState {
            demo_mode: true,
            demo_locked: true,
            lights: demo::sample_lights(),
            real_lights: Vec::new(),
            settings: AppSettings::default(),
            selected_ip: Some("192.168.1.42".to_owned()),
            is_scanning: false,
            is_refreshing: false,
            status_message: None,
            engine: LightEngine::detached(),
            window_effects: NativeWindowEffects,
            notifier: NativeNotifier,
            cast: cast::CastState::new(limelight_cast::CastController::spawn()),
            fans: limelight_atomberg::FanController::spawn(),
            start_with_os: false,
            automations_changed: std::sync::mpsc::channel().0,
        };
        let snap = state.snapshot();
        assert!(snap.demo_locked);
        assert_eq!(snap.lights.len(), 6);
        assert_eq!(snap.scenes.len(), 33);
        assert_eq!(snap.icon_kinds.len(), 12);
        assert!(snap.demo_mode);
    }

    #[test]
    fn runtime_demo_switch_parks_and_restores_real_lights() {
        let real = SmartLight {
            ip_address: "10.0.0.9".to_owned(),
            custom_name: "Real lamp".to_owned(),
            ..Default::default()
        };
        let mut state = AppState {
            demo_mode: false,
            demo_locked: false,
            lights: vec![real.clone()],
            real_lights: Vec::new(),
            settings: AppSettings::default(),
            selected_ip: Some(real.ip_address.clone()),
            is_scanning: false,
            is_refreshing: false,
            status_message: None,
            engine: LightEngine::detached(),
            window_effects: NativeWindowEffects,
            notifier: NativeNotifier,
            cast: cast::CastState::new(limelight_cast::CastController::spawn()),
            fans: limelight_atomberg::FanController::spawn(),
            start_with_os: false,
            automations_changed: std::sync::mpsc::channel().0,
        };
        assert!(!AppSettings::default().demo_mode);

        state.set_demo(true);
        assert!(state.demo_mode);
        assert_eq!(state.lights.len(), 6);
        assert_eq!(state.real_lights, vec![real.clone()]);

        state.set_demo(false);
        assert!(!state.demo_mode);
        assert_eq!(state.lights, vec![real.clone()]);
        assert_eq!(state.selected_ip.as_deref(), Some("10.0.0.9"));

        state.demo_locked = true;
        state.demo_mode = true;
        state.set_demo(false);
        assert!(state.demo_mode, "--demo cannot be switched off");
    }
}
