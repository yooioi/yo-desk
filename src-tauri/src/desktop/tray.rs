use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER},
};
use yo_desk_core::{App, Language, PreferenceChange, Role, Theme};

use super::{confirm_exit, save_preference, show, CommandResult, Model};

pub(super) const LABEL: &str = "tray-menu";
const PREPARE: &str = "tray-menu-prepare";

// Logical dimensions shared with the CSS panels.
const PAD: i32 = 10;
const GAP: i32 = 4;
const SUB_WIDTH: i32 = 150;
const HEIGHT: i32 = 228;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Side {
    Left,
    Right,
    Overlay,
}

#[derive(Clone, Copy)]
struct Bounds {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn place(work: Bounds, cursor: PhysicalPosition<f64>, scale: f64, width: i32) -> (Bounds, Side) {
    let px = |value| (f64::from(value) * scale).round() as i32;
    let pad = px(PAD);
    let main = px(width).min((work.width - pad * 2).max(1));
    let side_width = px(SUB_WIDTH + GAP);
    let height = (px(HEIGHT) + pad * 2).min(work.height);
    let right = work.x + work.width;
    let bottom = work.y + work.height;
    let x = cursor.x.round() as i32;
    let y = cursor.y.round() as i32;
    let main_left = (if x + main + pad < right { x } else { x - main })
        .clamp(work.x + pad, (right - main - pad).max(work.x + pad));
    let (side, left, panel_width) = if main_left + main + side_width + pad <= right {
        (Side::Right, main_left, main + side_width)
    } else if main_left - side_width - pad >= work.x {
        (Side::Left, main_left - side_width, main + side_width)
    } else {
        (Side::Overlay, main_left, main)
    };
    let top = if y + height - pad <= bottom {
        y - pad
    } else {
        y - height + pad
    };
    (
        Bounds {
            x: left - pad,
            y: top.clamp(work.y, bottom - height),
            width: (panel_width + pad * 2).min(work.width),
            height,
        },
        side,
    )
}

#[derive(Clone, Copy, Serialize)]
struct MenuView {
    ticket: u32,
    language: Language,
    theme: Theme,
    host: bool,
    paused: bool,
    muted: bool,
    width: i32,
    side: Side,
}

#[derive(Default)]
pub(super) struct Popup(Mutex<PopupState>);

#[derive(Default)]
struct PopupState {
    ready: bool,
    ticket: u32,
    pending: Option<(MenuView, Bounds)>,
    shown: bool,
}

pub(super) fn name(language: Language) -> &'static str {
    language.text("yo-desk", "yo-desk")
}

pub(super) fn update_tooltip(app: &AppHandle, language: Language) {
    if let Some(icon) = app.tray_by_id("main") {
        let _ = icon.set_tooltip(Some(name(language)));
    }
}

fn prepare(app: &AppHandle, cursor: PhysicalPosition<f64>) -> tauri::Result<()> {
    let Some(window) = app.get_webview_window(LABEL) else {
        return Ok(());
    };
    let Some(monitor) = window
        .monitor_from_point(cursor.x, cursor.y)?
        .or(window.primary_monitor()?)
    else {
        return Ok(());
    };
    let work = monitor.work_area();
    let config = app.state::<Arc<App>>().snapshot().config;
    let preferences = config.preferences;
    let width = if preferences.language == Language::En {
        242
    } else {
        192
    };
    let (bounds, side) = place(
        Bounds {
            x: work.position.x,
            y: work.position.y,
            width: work.size.width as i32,
            height: work.size.height as i32,
        },
        cursor,
        monitor.scale_factor(),
        width,
    );
    let popup = app.state::<Popup>();
    let mut state = popup.0.lock().unwrap();
    state.ticket = state.ticket.wrapping_add(1);
    let view = MenuView {
        ticket: state.ticket,
        language: preferences.language,
        theme: preferences.theme,
        host: config.role == Role::Host,
        paused: config.keyboard_paused,
        muted: config.muted,
        width,
        side,
    };
    state.pending = Some((view, bounds));
    let ready = state.ready;
    drop(state);
    if ready {
        window.emit_to(tauri::EventTarget::webview_window(LABEL), PREPARE, view)?;
    }
    Ok(())
}

fn verify(window: &WebviewWindow) -> CommandResult {
    if window.label() == LABEL {
        Ok(())
    } else {
        Err("Tray commands require the tray window.".into())
    }
}

#[tauri::command]
pub(super) fn tray_ready(window: WebviewWindow, popup: tauri::State<'_, Popup>) -> CommandResult {
    verify(&window)?;
    let mut state = popup.0.lock().unwrap();
    state.ready = true;
    let pending = state.pending.map(|(view, _)| view);
    drop(state);
    if let Some(view) = pending {
        window
            .emit_to(tauri::EventTarget::webview_window(LABEL), PREPARE, view)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub(super) fn tray_present(
    window: WebviewWindow,
    popup: tauri::State<'_, Popup>,
    ticket: u32,
) -> CommandResult {
    verify(&window)?;
    let mut state = popup.0.lock().unwrap();
    let Some((view, bounds)) = state.pending else {
        return Ok(());
    };
    if view.ticket != ticket {
        return Ok(());
    }
    state.shown = true;
    drop(state);
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let hwnd = window.hwnd()?;
        unsafe {
            SetWindowPos(
                HWND(hwnd.0),
                None,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
        }
        window.show()?;
        window.set_focus()?;
        Ok(())
    })();
    if let Err(error) = result {
        close(window.app_handle());
        return Err(error.to_string());
    }
    Ok(())
}

pub(super) fn close(app: &AppHandle) {
    let Some(popup) = app.try_state::<Popup>() else {
        return;
    };
    let mut state = popup.0.lock().unwrap();
    state.pending = None;
    let shown = std::mem::take(&mut state.shown);
    drop(state);
    if shown {
        if let Some(window) = app.get_webview_window(LABEL) {
            let _ = window.hide();
        }
    }
}

pub(super) fn dismiss_visible(app: &AppHandle) {
    if app.state::<Popup>().0.lock().unwrap().shown {
        close(app);
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(super) enum Action {
    Dismiss,
    Open,
    Input,
    Audio,
    Language(Language),
    Theme(Theme),
    Quit,
}

#[tauri::command]
pub(super) fn tray_action(
    window: WebviewWindow,
    popup: tauri::State<'_, Popup>,
    model: Model<'_>,
    ticket: u32,
    action: Action,
) -> CommandResult {
    verify(&window)?;
    let state = popup.0.lock().unwrap();
    if !state.shown || !state.pending.is_some_and(|(view, _)| view.ticket == ticket) {
        return Ok(());
    }
    drop(state);
    let app = window.app_handle();
    let snapshot = model.snapshot();
    let config = &snapshot.config;
    match action {
        Action::Dismiss => close(app),
        Action::Open => {
            close(app);
            show(app);
        }
        Action::Quit => {
            close(app);
            if confirm_exit(app, &snapshot) {
                model.shutdown();
                app.exit(0);
            }
        }
        Action::Language(language) => {
            save_preference(app, &model, PreferenceChange::Language(language))?;
            close(app);
        }
        Action::Theme(theme) => {
            save_preference(app, &model, PreferenceChange::Theme(theme))?;
            close(app);
        }
        Action::Input | Action::Audio if config.role == Role::Host => {
            let result = if matches!(action, Action::Input) {
                model.pause_input(!config.keyboard_paused)
            } else {
                model.set_audio(config.volume, !config.muted, config.output.clone())
            };
            result.map_err(|error| model.command_failure("执行托盘操作失败", error))?;
            close(app);
        }
        _ => close(app),
    }
    Ok(())
}

pub(super) fn build(app: &AppHandle, language: Language) -> tauri::Result<()> {
    app.manage(Popup::default());
    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("tray.html".into()))
        .title("yo-desk Tray")
        .inner_size(212., 248.)
        .visible(false)
        .focused(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .no_redirection_bitmap(true)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .disable_drag_drop_handler()
        .build()?;
    let mut tray = TrayIconBuilder::with_id("main").tooltip(name(language));
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.on_tray_icon_event(|tray, event| {
        let TrayIconEvent::Click {
            button,
            button_state: MouseButtonState::Up,
            position,
            ..
        } = event
        else {
            return;
        };
        let app = tray.app_handle();
        match button {
            MouseButton::Left => {
                close(app);
                show(app);
            }
            MouseButton::Right => {
                if let Err(error) = prepare(app, position) {
                    app.state::<Arc<App>>()
                        .command_failure("无法显示托盘菜单", error);
                }
            }
            _ => {}
        }
    })
    .build(app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_inside_scaled_work_area_on_both_edges() {
        let work = Bounds {
            x: -1920,
            y: -80,
            width: 1920,
            height: 1040,
        };
        let (left, side) = place(work, PhysicalPosition::new(-1919., -79.), 1.5, 242);
        assert!(matches!(side, Side::Right));
        assert_eq!((left.x, left.y), (-1920, -80));

        let (right, side) = place(work, PhysicalPosition::new(-3., 1000.), 1.5, 242);
        assert!(matches!(side, Side::Left));
        assert!(right.x + right.width <= 0);
        assert_eq!(right.y + right.height, 960);
    }
}
