use std::{
    cell::RefCell,
    ffi::c_void,
    mem::size_of,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{
            GetLastError, SetLastError, ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
            WPARAM,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Input::{
                GetRawInputData,
                KeyboardAndMouse::{
                    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
                    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
                    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
                    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
                    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
                    MOUSEINPUT, MOUSE_EVENT_FLAGS,
                },
                RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
                RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
            },
            WindowsAndMessaging::*,
        },
    },
};

use super::Dpi;
use crate::{
    platform::{Capture, Input, InputGuard, LocalInput},
    routing::{Desktop, Point},
};

const SYNTHETIC: usize = 0x4D535631;

struct State {
    capture: Capture,
    last_raw: Option<Instant>,
    last_anchor: Option<POINT>,
}

thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }

struct Worker {
    id: u32,
    join: Option<thread::JoinHandle<()>>,
}
impl InputGuard for Worker {}
impl Drop for Worker {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        self.join.take();
    }
}

pub(super) fn install(capture: Capture) -> Result<Box<dyn InputGuard>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let join = thread::Builder::new()
        .name("ms-v-input".into())
        .spawn(move || {
            STATE.with(|state| {
                *state.borrow_mut() = Some(State {
                    capture,
                    last_raw: None,
                    last_anchor: None,
                })
            });
            let _dpi = Dpi::physical();
            let mut ready = Some(sender);
            let result = unsafe { message_loop(&mut ready) };
            if let Some(ready) = ready {
                let _ = ready.send(result.map(|_| 0));
            }
            STATE.with(|state| state.borrow_mut().take());
        })?;
    let id = receiver
        .recv_timeout(Duration::from_millis(700))
        .context("等待键鼠钩子超时")??;
    Ok(Box::new(Worker {
        id,
        join: Some(join),
    }))
}

unsafe fn message_loop(ready: &mut Option<mpsc::SyncSender<Result<u32>>>) -> Result<()> {
    let module = GetModuleHandleW(PCWSTR::null())?;
    let instance = HINSTANCE(module.0);
    let class = WNDCLASSW {
        hInstance: instance,
        lpfnWndProc: Some(window),
        lpszClassName: w!("MSVInput"),
        ..Default::default()
    };
    if RegisterClassW(&class) == 0 {
        bail!("注册键鼠消息窗口失败");
    }
    let result = run_window(instance, ready);
    let _ = UnregisterClassW(class.lpszClassName, Some(instance));
    result
}

unsafe fn run_window(
    instance: HINSTANCE,
    ready: &mut Option<mpsc::SyncSender<Result<u32>>>,
) -> Result<()> {
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("MSVInput"),
        w!("MSVInput"),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        Some(HWND_MESSAGE),
        None,
        Some(instance),
        None,
    )?;
    let result = run_hooks(hwnd, instance, ready);
    let _ = DestroyWindow(hwnd);
    result
}

unsafe fn run_hooks(
    hwnd: HWND,
    instance: HINSTANCE,
    ready: &mut Option<mpsc::SyncSender<Result<u32>>>,
) -> Result<()> {
    let raw = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    let _ = RegisterRawInputDevices(&[raw], size_of::<RAWINPUTDEVICE>() as u32);
    let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), Some(instance), 0)?;
    let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), Some(instance), 0);
    if let Ok(mouse) = mouse {
        let mut msg = MSG::default();
        let id = GetCurrentThreadId();
        let sent = ready.take().unwrap().send(Ok(id)).is_ok();
        if sent {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = UnhookWindowsHookEx(mouse);
        let _ = UnhookWindowsHookEx(keyboard);
        Ok(())
    } else {
        let _ = UnhookWindowsHookEx(keyboard);
        Err(mouse.unwrap_err().into())
    }
}

fn dispatch(event: LocalInput) -> bool {
    STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .is_some_and(|state| (state.capture)(event))
    })
}

unsafe extern "system" fn window(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_INPUT {
        let mut data = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        let count = GetRawInputData(
            HRAWINPUT(lp.0 as *mut c_void),
            RID_INPUT,
            Some((&mut data as *mut RAWINPUT).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        );
        if count != u32::MAX && data.header.dwType == RIM_TYPEMOUSE.0 {
            let mouse = data.data.mouse;
            if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0
                && (mouse.lLastX != 0 || mouse.lLastY != 0)
            {
                let mut current = POINT::default();
                if GetCursorPos(&mut current).is_ok() {
                    STATE.with(|state| {
                        if let Some(state) = state.borrow_mut().as_mut() {
                            state.last_raw = Some(Instant::now());
                            state.last_anchor = None;
                        }
                    });
                    dispatch(LocalInput::Motion {
                        position: point(current),
                        dx: mouse.lLastX,
                        dy: mouse.lLastY,
                        raw: true,
                    });
                }
            }
        }
    }
    DefWindowProcW(hwnd, message, wp, lp)
}

fn point(p: POINT) -> Point {
    Point { x: p.x, y: p.y }
}

unsafe extern "system" fn keyboard(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let data = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if data.flags.0 & LLKHF_INJECTED.0 == 0 {
            let extended = if data.flags.0 & LLKHF_EXTENDED.0 != 0 {
                0x100
            } else {
                0
            };
            let scan = data.scanCode as u16 | extended;
            if let Some(&(usage, _)) = KEYMAP.iter().find(|entry| entry.1 == scan) {
                let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                if dispatch(LocalInput::Input(Input::Key { usage, down })) {
                    return LRESULT(1);
                }
            } else if dispatch(LocalInput::MotionGate) {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

unsafe extern "system" fn mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 {
        return CallNextHookEx(None, code, wp, lp);
    }
    let data = &*(lp.0 as *const MSLLHOOKSTRUCT);
    if data.flags & LLMHF_INJECTED != 0 {
        return CallNextHookEx(None, code, wp, lp);
    }
    let message = wp.0 as u32;
    let upper = (data.mouseData >> 16) as u16;
    let swallow = match message {
        WM_MOUSEMOVE => motion(data.pt),
        WM_MOUSEWHEEL => dispatch(LocalInput::Input(Input::Scroll {
            x: 0,
            y: upper as i16,
        })),
        WM_MOUSEHWHEEL => dispatch(LocalInput::Input(Input::Scroll {
            x: upper as i16,
            y: 0,
        })),
        WM_LBUTTONDOWN | WM_LBUTTONUP => button(1, message == WM_LBUTTONDOWN),
        WM_RBUTTONDOWN | WM_RBUTTONUP => button(2, message == WM_RBUTTONDOWN),
        WM_MBUTTONDOWN | WM_MBUTTONUP => button(3, message == WM_MBUTTONDOWN),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            button(if upper == 1 { 4 } else { 5 }, message == WM_XBUTTONDOWN)
        }
        _ => false,
    };
    if swallow {
        LRESULT(1)
    } else {
        CallNextHookEx(None, code, wp, lp)
    }
}

fn button(button: u8, down: bool) -> bool {
    dispatch(LocalInput::Input(Input::Button { button, down }))
}

fn motion(next: POINT) -> bool {
    let remote = dispatch(LocalInput::MotionGate);
    let raw_recent = STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .and_then(|s| s.last_raw)
            .is_some_and(|last| last.elapsed() < Duration::from_millis(85))
    });
    if raw_recent {
        return remote;
    }
    let mut current = POINT::default();
    if unsafe { GetCursorPos(&mut current) }.is_err() {
        return remote;
    }
    if remote {
        let initial = STATE.with(|state| {
            state
                .borrow()
                .as_ref()
                .is_some_and(|state| state.last_anchor.is_none())
        });
        if initial {
            let hwnd_monitor = unsafe {
                windows::Win32::Graphics::Gdi::MonitorFromPoint(
                    current,
                    windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                )
            };
            let mut info = windows::Win32::Graphics::Gdi::MONITORINFO {
                cbSize: size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { windows::Win32::Graphics::Gdi::GetMonitorInfoW(hwnd_monitor, &mut info) }
                .as_bool()
            {
                let r = info.rcMonitor;
                let anchor = POINT {
                    x: (r.left + r.right) / 2,
                    y: (r.top + r.bottom) / 2,
                };
                STATE.with(|state| {
                    if let Some(state) = state.borrow_mut().as_mut() {
                        state.last_anchor = Some(anchor);
                    }
                });
                unsafe {
                    let _ = SetCursorPos(anchor.x, anchor.y);
                }
                return true;
            }
        }
        if next == current {
            return true;
        }
    } else {
        STATE.with(|state| {
            if let Some(state) = state.borrow_mut().as_mut() {
                state.last_anchor = None;
            }
        });
    }
    dispatch(LocalInput::Motion {
        position: point(if remote { current } else { next }),
        dx: next.x - current.x,
        dy: next.y - current.y,
        raw: false,
    })
}

pub(super) fn inject(event: Input, desktop: &Desktop) -> Result<()> {
    match event {
        Input::Cursor { position } => {
            let point = desktop.decode(position);
            crate::input_diagnostics::note(|trace| trace.coordinate_decode = Some(point.is_some()));
            let point = point.ok_or_else(|| anyhow!("目标显示器已变更"))?;
            place(point)
        }
        Input::Key { usage, down } => {
            let Some(&(_, scan)) = KEYMAP.iter().find(|entry| entry.0 == usage) else {
                return Ok(());
            };
            let flags = KEYEVENTF_SCANCODE.0
                | if scan & 0x100 != 0 {
                    KEYEVENTF_EXTENDEDKEY.0
                } else {
                    0
                }
                | if down { 0 } else { KEYEVENTF_KEYUP.0 };
            send(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: scan & 0xff,
                        dwFlags: KEYBD_EVENT_FLAGS(flags),
                        dwExtraInfo: SYNTHETIC,
                        ..Default::default()
                    },
                },
            })
        }
        Input::Button { button, down } => {
            let (on, off, data) = match button {
                1 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                2 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                3 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                5 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                _ => return Ok(()),
            };
            send(mouse_input(if down { on } else { off }, data))
        }
        Input::Scroll { x, y } => {
            if x != 0 {
                send(mouse_input(MOUSEEVENTF_HWHEEL, i32::from(x) as u32))?;
            }
            if y != 0 {
                send(mouse_input(MOUSEEVENTF_WHEEL, i32::from(y) as u32))?;
            }
            Ok(())
        }
        Input::Release => Ok(()),
    }
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                mouseData: data,
                dwExtraInfo: SYNTHETIC,
                ..Default::default()
            },
        },
    }
}

fn send(input: INPUT) -> Result<()> {
    let mut inserted = 0;
    let (result, code) = input_call_with_code("SendInput", || unsafe {
        inserted = SendInput(&[input], size_of::<INPUT>() as i32);
        inserted == 1
    });
    crate::input_diagnostics::note(|trace| {
        trace.sendinput_requested_count += 1;
        trace.sendinput_inserted_count += inserted;
        trace.sendinput_error = code;
    });
    result
}

#[cfg(test)]
fn input_call(operation: &str, call: impl FnOnce() -> bool) -> Result<()> {
    input_call_with_code(operation, call).0
}

fn input_call_with_code(operation: &str, call: impl FnOnce() -> bool) -> (Result<()>, Option<u32>) {
    // These APIs can fail without setting LastError. Async network workers reuse
    // the same thread, so only report a code written by the input call itself.
    unsafe { SetLastError(ERROR_SUCCESS) };
    if call() {
        return (Ok(()), None);
    }
    let code = unsafe { GetLastError() }.0;
    let error = if code == 0 {
        anyhow!("{operation} failed without a Win32 error code. The desktop may be unavailable or input may be blocked.")
    } else {
        anyhow!(
            "{operation} failed (Win32 0x{code:08X}): {}",
            std::io::Error::from_raw_os_error(code as i32)
        )
    };
    (Err(error), Some(code))
}

fn absolute_coordinate(value: i32, origin: i32, length: i32) -> i32 {
    let offset = (i64::from(value) - i64::from(origin)).clamp(0, i64::from(length) - 1);
    ((offset * 65536 + 32768) / i64::from(length)).min(65535) as i32
}

pub(super) fn place(point: Point) -> Result<()> {
    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "SetCursorPos"]
        fn set_cursor_pos(x: i32, y: i32) -> windows::core::BOOL;
    }
    let _dpi = Dpi::physical();
    let (cursor, code) = input_call_with_code("SetCursorPos", || unsafe {
        set_cursor_pos(point.x, point.y).as_bool()
    });
    crate::input_diagnostics::note(|trace| {
        trace.set_cursor_pos = Some(cursor.is_ok());
        trace.set_cursor_pos_error = code;
    });
    let Err(cursor_error) = cursor else {
        return Ok(());
    };
    // Absolute SendInput uses the full virtual desktop, including negative
    // monitor origins. It avoids repeating a failing SetCursorPos call.
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width <= 0 || height <= 0 {
        crate::input_diagnostics::note(|trace| trace.cursor_fallback = Some("no_virtual_desktop"));
        return Err(cursor_error).context("No virtual desktop is available for cursor recovery");
    }
    let mut input = mouse_input(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        0,
    );
    input.Anonymous.mi.dx = absolute_coordinate(point.x, left, width);
    input.Anonymous.mi.dy = absolute_coordinate(point.y, top, height);
    let result = send(input).with_context(|| format!("Cursor recovery after {cursor_error}"));
    crate::input_diagnostics::note(|trace| {
        trace.cursor_fallback = Some(if result.is_ok() { "ok" } else { "failed" });
    });
    result
}

// USB HID keyboard usages mapped to Windows set-1 scan codes. Bit 8 indicates the E0 prefix.
const KEYMAP: &[(u16, u16)] = &[
    (0x04, 0x1e),
    (0x05, 0x30),
    (0x06, 0x2e),
    (0x07, 0x20),
    (0x08, 0x12),
    (0x09, 0x21),
    (0x0a, 0x22),
    (0x0b, 0x23),
    (0x0c, 0x17),
    (0x0d, 0x24),
    (0x0e, 0x25),
    (0x0f, 0x26),
    (0x10, 0x32),
    (0x11, 0x31),
    (0x12, 0x18),
    (0x13, 0x19),
    (0x14, 0x10),
    (0x15, 0x13),
    (0x16, 0x1f),
    (0x17, 0x14),
    (0x18, 0x16),
    (0x19, 0x2f),
    (0x1a, 0x11),
    (0x1b, 0x2d),
    (0x1c, 0x15),
    (0x1d, 0x2c),
    (0x1e, 0x02),
    (0x1f, 0x03),
    (0x20, 0x04),
    (0x21, 0x05),
    (0x22, 0x06),
    (0x23, 0x07),
    (0x24, 0x08),
    (0x25, 0x09),
    (0x26, 0x0a),
    (0x27, 0x0b),
    (0x28, 0x1c),
    (0x29, 0x01),
    (0x2a, 0x0e),
    (0x2b, 0x0f),
    (0x2c, 0x39),
    (0x2d, 0x0c),
    (0x2e, 0x0d),
    (0x2f, 0x1a),
    (0x30, 0x1b),
    (0x31, 0x2b),
    (0x33, 0x27),
    (0x34, 0x28),
    (0x35, 0x29),
    (0x36, 0x33),
    (0x37, 0x34),
    (0x38, 0x35),
    (0x39, 0x3a),
    (0x3a, 0x3b),
    (0x3b, 0x3c),
    (0x3c, 0x3d),
    (0x3d, 0x3e),
    (0x3e, 0x3f),
    (0x3f, 0x40),
    (0x40, 0x41),
    (0x41, 0x42),
    (0x42, 0x43),
    (0x43, 0x44),
    (0x44, 0x57),
    (0x45, 0x58),
    (0x46, 0x137),
    (0x47, 0x46),
    (0x49, 0x152),
    (0x4a, 0x147),
    (0x4b, 0x149),
    (0x4c, 0x153),
    (0x4d, 0x14f),
    (0x4e, 0x151),
    (0x4f, 0x14d),
    (0x50, 0x14b),
    (0x51, 0x150),
    (0x52, 0x148),
    (0x53, 0x145),
    (0x54, 0x135),
    (0x55, 0x37),
    (0x56, 0x4a),
    (0x57, 0x4e),
    (0x58, 0x11c),
    (0x59, 0x4f),
    (0x5a, 0x50),
    (0x5b, 0x51),
    (0x5c, 0x4b),
    (0x5d, 0x4c),
    (0x5e, 0x4d),
    (0x5f, 0x47),
    (0x60, 0x48),
    (0x61, 0x49),
    (0x62, 0x52),
    (0x63, 0x53),
    (0x64, 0x56),
    (0x65, 0x15d),
    (0xe0, 0x1d),
    (0xe1, 0x2a),
    (0xe2, 0x38),
    (0xe3, 0x15b),
    (0xe4, 0x11d),
    (0xe5, 0x36),
    (0xe6, 0x138),
    (0xe7, 0x15c),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_stale_errors_and_reports_only_the_input_call_failure() {
        for stale in [0, 10035, 183] {
            unsafe { SetLastError(windows::Win32::Foundation::WIN32_ERROR(stale)) };
            let error = input_call("SetCursorPos", || false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("without a Win32 error code"));
            assert!(!error.contains("0x"));
        }
        let error = input_call("SendInput", || {
            unsafe { SetLastError(windows::Win32::Foundation::ERROR_ACCESS_DENIED) };
            false
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("SendInput failed (Win32 0x00000005)"));
        assert!(input_call("SendInput", || true).is_ok());
    }

    #[test]
    fn absolute_cursor_positions_cover_negative_and_mixed_monitor_origins() {
        for (origin, length) in [(-1920, 4480), (0, 2560), (-1440, 3360), (0, 1)] {
            for offset in [0, length / 2, length - 1] {
                let absolute = absolute_coordinate(origin + offset, origin, length);
                assert_eq!(
                    i64::from(absolute) * i64::from(length) / 65536,
                    i64::from(offset)
                );
            }
        }
    }
}
