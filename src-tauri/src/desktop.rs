use std::{
    ffi::OsString, io, net::Ipv4Addr, os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf}, sync::Arc,
};

use tauri::{AppHandle, DragDropEvent, Emitter, Manager, RunEvent, State, UserAttentionType, WebviewEvent, WebviewWindow, WindowEvent};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, HANDLE, HWND,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
            },
            Threading::CreateMutexExW,
        },
        UI::Shell::{
            FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
            ShellExecuteW, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
            FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
            SIGDN_FILESYSPATH,
        },
        UI::WindowsAndMessaging::{
            MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONQUESTION, MB_OK,
            MB_SETFOREGROUND, MB_YESNO,
        },
    },
};
use yo_desk_core::{
    platform::{AudioDevice, Windows},
    App, Device, Language, LogSettings, LogView, NetworkSettings, Offset, PreferenceChange,
    Preferences, Role, Shortcuts, Snapshot, Theme, TransferClipboard,
};

mod draft;
mod draft_thumbnail;
mod fonts;
mod input_setup;
pub(crate) mod restart;
mod startup;
mod send_to;
mod tray;

type Model<'a> = State<'a, Arc<App>>;
type CommandResult<T = ()> = Result<T, String>;
type InputSetup = tauri::async_runtime::Mutex<()>;

fn report(model: &App, messages: (&str, &str), error: impl std::fmt::Display) -> String {
    model.command_failure(
        model.preferences().language.text(messages.0, messages.1),
        error,
    )
}

fn apply_appearance(
    app: &AppHandle,
    preferences: &Preferences,
    change: Option<PreferenceChange>,
) -> tauri::Result<()> {
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };
    if change.is_none() || matches!(change, Some(PreferenceChange::Language(_))) {
        window.set_title(tray::name(preferences.language))?;
    }
    if change.is_none() || matches!(change, Some(PreferenceChange::Theme(_))) {
        let theme = match preferences.theme {
            Theme::System => None,
            Theme::Light => Some(tauri::Theme::Light),
            Theme::Dark => Some(tauri::Theme::Dark),
        };
        window.set_theme(theme)?;
    }
    if change.is_none() || matches!(change, Some(PreferenceChange::Zoom(_))) {
        window.set_zoom(f64::from(preferences.zoom) / 100.0)?;
    }
    Ok(())
}

#[tauri::command]
fn set_preference(app: AppHandle, state: Model<'_>, change: PreferenceChange) -> CommandResult {
    if let PreferenceChange::Font(Some(family)) = &change {
        if !installed_fonts(state.clone())?.contains(family) {
            return Err(state.preferences().language.text(
                "所选字体未安装。请选择其他字体。",
                "The selected font is unavailable. Choose another font.",
            ).into());
        }
    }
    save_preference(&app, &state, change)
}

#[tauri::command]
fn installed_fonts(state: Model<'_>) -> CommandResult<Vec<String>> {
    fonts::installed().map_err(|error| report(
        &state,
        ("无法读取 Windows 字体列表。", "Could not read the Windows font list."),
        error,
    ))
}

fn save_preference(app: &AppHandle, model: &App, change: PreferenceChange) -> CommandResult {
    model.set_preference(change.clone()).map_err(|error| {
        report(
            model,
            (
                "无法保存设置，请重试。",
                "Could not save the setting. Try again.",
            ),
            error,
        )
    })?;
    let preferences = model.preferences();
    if let PreferenceChange::Language(language) = change {
        tray::update_tooltip(app, language);
    }
    apply_appearance(app, &preferences, Some(change)).map_err(|error| {
        report(
            model,
            (
                "设置已保存。请重新启动应用以应用窗口设置。",
                "The setting was saved. Restart the app to apply it to the window.",
            ),
            error,
        )
    })
}

#[tauri::command]
fn get_startup_enabled(app: AppHandle, state: Model<'_>) -> CommandResult<bool> {
    let name = app.config().product_name.as_deref().unwrap_or("yo-desk");
    startup::registered(name).map_err(|error| {
        report(
            &state,
            (
                "无法读取开机自启动状态。",
                "Could not read the startup registration.",
            ),
            error,
        )
    })
}

#[tauri::command]
fn set_startup_enabled(app: AppHandle, state: Model<'_>, enabled: bool) -> CommandResult {
    let name = app.config().product_name.as_deref().unwrap_or("yo-desk");
    startup::register(name, enabled).map_err(|error| {
        report(
            &state,
            (
                "无法更新开机自启动。请检查 Windows 权限和程序路径。",
                "Could not update startup. Check your Windows permissions and the app path.",
            ),
            error,
        )
    })
}

#[derive(serde::Serialize)]
struct DesktopSnapshot {
    #[serde(flatten)]
    core: Snapshot,
    send_draft: Vec<draft::FileView>,
    shell_import: (u64, Option<String>),
    host_input_helper: bool,
    peer_input_helper: bool,
    peer_input_grant: bool,
}

#[tauri::command]
fn snapshot(state: Model<'_>, draft: State<'_, Arc<draft::SendDraft>>) -> DesktopSnapshot {
    let core = state.snapshot();
    draft.settle_sent(&core.sharing);
    let peer_input_helper = core.config.role == Role::Peer
        && core.config.peer.as_ref().is_some_and(yo_desk_core::input_helper_authorized);
    DesktopSnapshot {
        core,
        send_draft: draft.view(),
        shell_import: send_to::LAST_IMPORT.lock().unwrap().clone(),
        host_input_helper: Windows::host_capture_enabled(),
        peer_input_helper,
        peer_input_grant: yo_desk_core::input_helper_installed(),
    }
}

#[derive(serde::Serialize)]
struct AppInfo {
    app_version: String,
    runtime_platform: String,
    elevated: bool,
}

#[tauri::command]
fn get_logs(state: Model<'_>) -> LogView {
    state.logs()
}

#[tauri::command]
fn get_app_info(app: AppHandle) -> AppInfo {
    let os = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    };
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "ARM64",
        other => other,
    };
    AppInfo {
        app_version: app.package_info().version.to_string(),
        runtime_platform: format!("{os} · {architecture}"),
        elevated: Windows::is_elevated(),
    }
}

#[tauri::command]
async fn restart_standard(window: WebviewWindow, state: Model<'_>) -> CommandResult {
    if !Windows::is_elevated() {
        return Ok(());
    }
    let model = state.inner().clone();
    let messages = (
        "无法切换运行权限。请确认使用当前 Windows 账号后重试。",
        "Could not switch privileges. Try again using the current Windows account.",
    );
    let joined = tauri::async_runtime::spawn_blocking(restart::launch)
        .await.map_err(|error| report(&model, messages, error))?
        .map_err(|error| report(&model, messages, error))?;
    if joined {
        window.app_handle().exit(0);
    }
    Ok(())
}

#[tauri::command]
async fn configure_input_helper(
    window: WebviewWindow,
    state: Model<'_>,
    setup: State<'_, InputSetup>,
    role: Role,
    enabled: bool,
) -> CommandResult {
    let _setup = setup.lock().await;
    let model = state.inner().clone();
    let snapshot = model.snapshot();
    let language = snapshot.config.preferences.language;
    if enabled && (snapshot.config.role != role || role == Role::Unset) {
        return Err(language.text("请先选择本机角色。", "Choose this PC’s role first.").into());
    }
    if enabled && Windows::is_elevated() {
        return Err(language.text("请先以普通权限打开 yo-desk。", "Open yo-desk with standard permissions first.").into());
    }
    if enabled && role == Role::Peer && snapshot.config.peer.is_none() {
        return Err(language.text("请在副机完成配对后再授权。", "Pair this PC as the secondary PC first.").into());
    }
    let messages = ("无法配置管理员窗口控制。", "Could not configure elevated window control.");
    let owner = window.hwnd().map_err(|error| report(&model, messages, error))?.0 as usize;
    if role == Role::Host {
        return Windows::set_host_capture(owner, enabled).await
            .map_err(|error| report(&model, messages, error));
    }
    if role != Role::Peer {
        return Err(language.text("请先选择本机角色。", "Choose this PC’s role first.").into());
    }
    let settings = window.path().app_local_data_dir()
        .map_err(|error| report(&model, messages, error))?.join("settings.json");
    tauri::async_runtime::spawn_blocking(move || input_setup::configure(owner, !enabled, &settings, language))
        .await.map_err(|error| report(&model, messages, error))?
        .map_err(|error| report(&model, messages, error))
}

#[tauri::command]
fn open_repository(state: Model<'_>) -> CommandResult {
    open_in_shell(w!("https://github.com/yooioi/yo-desk")).map_err(|error| {
        report(
            &state,
            (
                "无法打开浏览器，请手动访问 GitHub 仓库。",
                "Could not open your browser. Visit the GitHub repository manually.",
            ),
            error,
        )
    })
}

#[tauri::command]
fn open_log_directory(state: Model<'_>) -> CommandResult {
    let Some(directory) = state.logs().effective_directory.filter(|path| path.is_dir()) else {
        return Err(state.preferences().language.text(
            "当前没有可打开的日志目录。请检查日志保存设置。",
            "No log folder is available. Check your log settings.",
        ).into());
    };
    let path: Vec<u16> = directory.as_os_str().encode_wide().chain([0]).collect();
    open_in_shell(PCWSTR(path.as_ptr())).map_err(|error| {
        report(
            &state,
            ("无法打开日志目录。", "Could not open the log folder."),
            error,
        )
    })
}

fn open_in_shell(target: PCWSTR) -> Result<(), String> {
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            target,
            None,
            None,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err(format!("ShellExecuteW returned {}", result.0 as isize));
    }
    Ok(())
}

fn with_file_open_dialog<T>(
    run: impl FnOnce(IFileOpenDialog) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).and_then(run);
        CoUninitialize();
        result
    }
}

fn show_file_dialog(dialog: &IFileOpenDialog, owner: HWND) -> windows::core::Result<bool> {
    match unsafe { dialog.Show(Some(owner)) } {
        Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
        result => result.map(|()| true),
    }
}

fn pick_directory(
    owner: HWND,
    initial_directory: &str,
    title: &str,
) -> windows::core::Result<Option<String>> {
    with_file_open_dialog(|dialog| unsafe {
        let title = windows::core::HSTRING::from(title);
        dialog.SetTitle(&title)?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_PICKFOLDERS
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_NOCHANGEDIR,
        )?;
        if Path::new(initial_directory).is_absolute() && !initial_directory.contains('\0') {
            let wide: Vec<u16> = initial_directory.encode_utf16().chain([0]).collect();
            if let Ok(folder) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
            {
                let _ = dialog.SetFolder(&folder);
            }
        }
        if !show_file_dialog(&dialog, owner)? {
            return Ok(None);
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let selected = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(selected?))
    })
}

fn pick_transfer_items(
    owner: HWND,
    language: Language,
    folders: bool,
) -> windows::core::Result<Option<Vec<PathBuf>>> {
    with_file_open_dialog(|dialog| unsafe {
        dialog.SetTitle(match (language == Language::En, folders) {
            (true, true) => w!("Choose Folders to Send"),
            (false, true) => w!("选择要发送的文件夹"),
            (true, false) => w!("Choose Files to Send"),
            (false, false) => w!("选择要发送的文件"),
        })?;
        let kind = if folders {
            FOS_PICKFOLDERS | FOS_NODEREFERENCELINKS
        } else {
            FOS_FILEMUSTEXIST
        };
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_ALLOWMULTISELECT
                | kind
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_NOCHANGEDIR,
        )?;
        if !show_file_dialog(&dialog, owner)? {
            return Ok(None);
        }
        let items = dialog.GetResults()?;
        let mut paths = Vec::new();
        for index in 0..items.GetCount()? {
            let name = items.GetItemAt(index)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            paths.push(PathBuf::from(OsString::from_wide(name.as_wide())));
            CoTaskMemFree(Some(name.0.cast()));
        }
        Ok(Some(paths))
    })
}

#[tauri::command]
async fn choose_log_directory(
    window: WebviewWindow,
    state: Model<'_>,
    initial_directory: String,
) -> CommandResult<Option<String>> {
    let report = |detail: &dyn std::fmt::Display| {
        state.command_failure("暂时无法打开目录选择窗口。请稍后重试。", detail)
    };
    let title = match state.preferences().language {
        Language::En => "Choose Log Folder",
        Language::ZhCn => "选择日志保存目录",
    };
    choose_directory(&window, initial_directory, title)
        .await.map_err(|detail| report(&detail))
}

async fn choose_directory(
    window: &WebviewWindow,
    initial_directory: String,
    title: &'static str,
) -> CommandResult<Option<String>> {
    let (sender, mut receiver) = tauri::async_runtime::channel(1);
    let owner = window.clone();
    window
        .run_on_main_thread(move || {
            let result = owner.hwnd().map_err(|error| error.to_string()).and_then(|hwnd| {
                pick_directory(HWND(hwnd.0), &initial_directory, title)
                    .map_err(|error| error.to_string())
            });
            let _ = sender.try_send(result);
        })
        .map_err(|error| error.to_string())?;
    receiver.recv().await.ok_or_else(|| "Directory picker closed without a response".to_owned())?
}

#[tauri::command]
async fn choose_receive_directory(window: WebviewWindow, state: Model<'_>) -> CommandResult {
    let model = state.inner().clone();
    let initial = model.receive_directory().ok()
        .map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();
    let title = match model.preferences().language {
        Language::En => "Choose Where to Save Received Files",
        Language::ZhCn => "选择接收文件保存目录",
    };
    let selected = choose_directory(&window, initial, title).await.map_err(|error| {
        report(&model, ("无法打开目录选择窗口。", "Could not open the folder picker."), error)
    })?;
    if let Some(directory) = selected {
        save_receive_directory(model, Some(PathBuf::from(directory))).await?;
    }
    Ok(())
}

#[tauri::command]
async fn choose_transfer_directory(
    window: WebviewWindow,
    state: Model<'_>,
    initial_directory: String,
) -> CommandResult<Option<String>> {
    let title = state
        .preferences()
        .language
        .text("选择本次保存目录", "Choose Where to Save This Transfer");
    choose_directory(&window, initial_directory, title)
        .await
        .map_err(|error| {
            report(
                &state,
                (
                    "无法打开目录选择窗口。",
                    "Could not open the folder picker.",
                ),
                error,
            )
        })
}

#[tauri::command]
async fn reset_receive_directory(state: Model<'_>) -> CommandResult {
    save_receive_directory(state.inner().clone(), None).await
}

async fn save_receive_directory(model: Arc<App>, directory: Option<PathBuf>) -> CommandResult {
    let worker_model = model.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        worker_model.set_receive_directory(directory)
    }).await;
    let messages = ("无法保存接收目录。请确认所选目录可访问后重试。", "Could not save the receive folder. Check that the folder is accessible and try again.");
    result.map_err(|error| report(&model, messages, error))?
        .map_err(|error| report(&model, messages, error))
}

#[tauri::command]
async fn set_logging(state: Model<'_>, settings: LogSettings) -> CommandResult {
    let model = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        model.set_logging(settings).map_err(|error| {
            model.command_failure(
                "无法保存日志设置。请选择可写目录，或检查填写的完整路径。",
                error,
            )
        })
    })
    .await
    .map_err(|error| state.command_failure("日志设置暂时无法保存，请重试。", error))?
}

#[tauri::command]
fn set_peer_alias(state: Model<'_>, alias: String) -> CommandResult {
    state.set_peer_alias(alias).map_err(|error| {
        state.command_failure(
            "无法保存备注。请确认设备已配对，备注最多 32 个字符。",
            error,
        )
    })
}

#[tauri::command]
fn set_shortcuts(state: Model<'_>, shortcuts: Shortcuts) -> CommandResult {
    state.set_shortcuts(shortcuts).map_err(|error| {
        state.command_failure("无法保存快捷键。请在主机上选择两个不同的功能键。", error)
    })
}

#[tauri::command]
async fn set_role(state: Model<'_>, setup: State<'_, InputSetup>, role: Role) -> CommandResult {
    let _setup = setup.lock().await;
    state
        .set_role(role)
        .map_err(|error| state.command_failure("无法切换本机角色。请稍后重试。", error))?;
    if role != Role::Host {
        Windows::set_host_capture(0, false).await
            .map_err(|error| state.command_failure("无法停止主机管理员键鼠助手。", error))?;
    }
    Ok(())
}

#[tauri::command]
fn set_network(
    state: Model<'_>,
    address: Option<String>,
    settings: NetworkSettings,
) -> CommandResult {
    let address = address
        .as_deref()
        .map(str::parse::<Ipv4Addr>)
        .transpose()
        .map_err(|_| "请输入本机网卡的 IPv4 地址，例如 192.168.1.10。")?;
    state.set_network(address, settings).map_err(|error| {
        state.command_failure(
            "无法保存网络设置。请检查网卡地址、端口和搜索超时。",
            error,
        )
    })
}

#[tauri::command]
fn set_listener(state: Model<'_>, enabled: bool) -> CommandResult {
    state.set_listener(enabled).map_err(|error| {
        state.command_failure("无法更新监听状态。请确认本机是副机。", error)
    })
}

#[tauri::command]
fn allow_pairing(state: Model<'_>) -> CommandResult {
    state.allow_pairing().map_err(|error| {
        state.command_failure("无法开启配对。请确认本机选的是副机，并解除旧配对。", error)
    })
}

#[tauri::command]
async fn discover(state: Model<'_>) -> CommandResult<Vec<Device>> {
    state.discover().await.map_err(|error| {
        state.command_failure(
            "暂时无法查找设备。请检查本机网络，或手动填写副机上显示的地址。",
            error,
        )
    })
}

#[tauri::command]
fn connect_to(state: Model<'_>, address: String) -> CommandResult {
    let address = address
        .parse()
        .map_err(|_| "请输入副机显示的 IPv4 地址，例如 192.168.1.10。")?;
    state.connect_to(address).map_err(|error| {
        state.command_failure(
            "无法开始连接。请确认本机选的是主机，并检查副机地址。",
            error,
        )
    })
}

#[tauri::command]
fn confirm_pairing(state: Model<'_>, accepted: bool) -> CommandResult {
    state
        .confirm(accepted)
        .map_err(|error| state.command_failure("配对请求已结束。请在副机重新开启配对。", error))
}

#[tauri::command]
async fn forget(state: Model<'_>) -> CommandResult {
    state.forget().await.map_err(|error| {
        state.command_failure("未能确认双方均已解除配对。请检查另一台电脑的状态。", error)
    })
}

#[tauri::command]
async fn disconnect(state: Model<'_>) -> CommandResult {
    state.disconnect().await.map_err(|error| {
        state.command_failure(
            "本机已停止连接，但对方未确认。请检查另一台电脑的状态。",
            error,
        )
    })
}

#[tauri::command]
async fn audio_devices(state: Model<'_>) -> CommandResult<Vec<AudioDevice>> {
    let model = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        model
            .audio_devices()
            .map_err(|error| model.command_failure("暂时无法读取播放设备。", error))
    })
    .await
    .map_err(|error| state.command_failure("暂时无法读取播放设备。", error))?
}

#[tauri::command]
fn set_audio(state: Model<'_>, volume: u32, muted: bool, output: Option<String>) -> CommandResult {
    state
        .set_audio(volume, muted, output)
        .map_err(|error| state.command_failure("无法保存音频设置。请稍后重试。", error))
}

#[tauri::command]
fn set_offset(state: Model<'_>, offset: Option<Offset>) -> CommandResult {
    state
        .set_offset(offset)
        .map_err(|error| state.command_failure("无法保存屏幕布局。请将副机拖近主机后重试。", error))
}

#[tauri::command]
fn pause_input(state: Model<'_>, paused: bool) -> CommandResult {
    state
        .pause_input(paused)
        .map_err(|error| state.command_failure("无法保存键鼠共享设置。请稍后重试。", error))
}

fn file_offer_error(model: &App, folders: bool) -> String {
    let state = model.snapshot();
    let language = state.config.preferences.language;
    let (zh, en) = if !state.connected {
        ("设备未连接，无法发送文件。", "Connect to the paired PC before sending files.")
    } else if !state.sharing_supported {
        ("对方版本不支持文件传输。", "The other PC's version does not support file transfer.")
    } else if !state.sharing.available {
        ("共享通道暂未就绪。", "The sharing channel is not ready.")
    } else if folders && !state.sharing.folders_supported {
        (
            "对方版本不支持文件夹传输，请更新两端后重试。",
            "The other PC does not support folders. Update both PCs and try again.",
        )
    } else if state.sharing.transfer.is_some_and(|transfer| {
        matches!(
            transfer.status,
            yo_desk_core::TransferStatus::Offered
                | yo_desk_core::TransferStatus::Waiting
                | yo_desk_core::TransferStatus::Transferring
        )
    }) {
        (
            "请等待当前文件传输结束。",
            "Wait for the current file transfer to finish.",
        )
    } else {
        ("无法准备传输。请确认所选内容可读取，并尝试拆分较大的文件夹批次。", "Could not prepare the transfer. Check that the selection is readable or split large folder batches.")
    };
    language.text(zh, en).to_owned()
}

#[tauri::command]
async fn choose_files_to_send(
    window: WebviewWindow,
    state: Model<'_>,
    draft: State<'_, Arc<draft::SendDraft>>,
    folders: bool,
) -> CommandResult {
    let model = state.inner().clone();
    let language = model.preferences().language;
    let picker_error = || {
        if folders {
            language
                .text(
                    "无法打开文件夹选择窗口。",
                    "Could not open the folder picker.",
                )
                .to_owned()
        } else {
            language
                .text("无法打开文件选择窗口。", "Could not open the file picker.")
                .to_owned()
        }
    };
    let (send, mut receive) = tauri::async_runtime::channel(1);
    let owner = window.clone();
    window
        .run_on_main_thread(move || {
            let selected = owner.hwnd().map_err(|_| ()).and_then(|hwnd| {
                pick_transfer_items(HWND(hwnd.0), language, folders).map_err(|_| ())
            });
            let _ = send.try_send(selected);
        })
        .map_err(|_| picker_error())?;
    let selected = receive
        .recv()
        .await
        .ok_or_else(picker_error)?
        .map_err(|_| picker_error())?;
    if let Some(paths) = selected {
        let draft = draft.inner().clone();
        tauri::async_runtime::spawn_blocking(move || draft.stage(paths, language))
            .await.map_err(|_| draft::stage_error(language))??;
    }
    Ok(())
}

#[tauri::command]
fn remove_draft_file(draft: State<'_, Arc<draft::SendDraft>>, id: u32) {
    draft.remove(id);
}

#[tauri::command]
async fn draft_image_thumbnail(
    draft: State<'_, Arc<draft::SendDraft>>,
    id: u32,
) -> CommandResult<Option<String>> {
    let draft = draft.inner().clone();
    let _preview = draft.preview.lock().await;
    let Some(file) = draft.preview_file(id) else {
        return Ok(None);
    };
    Ok(tauri::async_runtime::spawn_blocking(move || {
        if let Some(bytes) = file.clipboard_png() {
            draft_thumbnail::clipboard_data_url(&bytes)
        } else {
            file.path().and_then(draft_thumbnail::data_url)
        }
    })
        .await
        .ok()
        .flatten())
}

#[tauri::command]
async fn import_transfer_clipboard(
    state: Model<'_>,
    draft: State<'_, Arc<draft::SendDraft>>,
) -> CommandResult<Option<String>> {
    let language = state.preferences().language;
    let draft = draft.inner().clone();
    let unavailable = move || {
        language
            .text(
                "无法读取剪贴板，请稍后重试。",
                "Could not read the clipboard. Try again.",
            )
            .to_owned()
    };
    let image_too_large = move || language.text(
        "剪贴板图片太大。请使用不超过 64 MiB 和 3,200 万像素的图片。",
        "The clipboard image is too large. Use an image within 64 MiB and 32 million pixels.",
    ).to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        match yo_desk_core::read_transfer_clipboard().map_err(|_| unavailable())? {
            TransferClipboard::Text(text) => Ok(Some(text)),
            TransferClipboard::Paths(paths) => {
                draft.stage(paths, language)?;
                Ok(None)
            }
            TransferClipboard::Image(image) => {
                let png = draft_thumbnail::clipboard_png(image).map_err(|error| match error {
                    draft_thumbnail::ImageError::TooLarge => image_too_large(),
                    draft_thumbnail::ImageError::Invalid => language.text(
                        "无法读取剪贴板图片，请重新复制后再试。",
                        "Could not read the clipboard image. Copy it again and retry.",
                    ).to_owned(),
                })?;
                draft.stage_image(png, language)?;
                Ok(None)
            }
            TransferClipboard::ImageTooLarge => Err(image_too_large()),
            TransferClipboard::Unsupported => Err(language
                .text(
                    "剪贴板中没有可添加的文本、图片、文件或文件夹。",
                    "The clipboard has no text, images, files, or folders to add.",
                )
                .to_owned()),
            TransferClipboard::TextTooLarge => Err(language
                .text(
                    "剪贴板文本超过 256 KiB。",
                    "Clipboard text exceeds 256 KiB.",
                )
                .to_owned()),
            TransferClipboard::TooManyPaths => Err(draft::limit_error(language)),
        }
    })
    .await
    .map_err(|_| unavailable())?
}

#[tauri::command]
async fn send_draft_files(
    state: Model<'_>,
    draft: State<'_, Arc<draft::SendDraft>>,
    files: Vec<draft::FileName>,
    text: Option<draft::TextDraft>,
) -> CommandResult<([u8; 16], bool)> {
    let model = state.inner().clone();
    let draft = draft.inner().clone();
    let language = model.preferences().language;
    tauri::async_runtime::spawn_blocking(move || {
        let selection = draft.selection(&files, text, language)?;
        let folders = selection
            .iter()
            .any(|item| item.folder_file_count().is_some());
        let id = model
            .offer_named_files_with_id(selection)
            .map_err(|_| file_offer_error(&model, folders))?;
        let keep_draft = model.preferences().keep_send_draft;
        if !keep_draft {
            draft.track_sent(id, files);
        }
        Ok((id, keep_draft))
    }).await.map_err(|_| language.text("无法准备文件传输。", "Could not prepare the file transfer.").to_owned())?
}

fn handle_file_drop(app: &AppHandle, event: &DragDropEvent) {
    let Some(window) = app.get_webview_window("main") else { return };
    match event {
        DragDropEvent::Enter { .. } => { let _ = window.emit("sharing-drag", "hover"); }
        DragDropEvent::Leave => { let _ = window.emit("sharing-drag", "idle"); }
        DragDropEvent::Drop { paths, .. } => {
            let _ = window.emit("sharing-drag", "preparing");
            let paths = paths.clone();
            let draft = app.state::<Arc<draft::SendDraft>>().inner().clone();
            let language = app.state::<Arc<App>>().preferences().language;
            tauri::async_runtime::spawn_blocking(move || {
                let result = draft.stage(paths, language);
                let _ = window.emit("sharing-drag", "idle");
                match result {
                    Ok(()) => { let _ = window.emit("sharing-draft-added", ()); }
                    Err(error) => { let _ = window.emit("sharing-drop-error", error); }
                }
            });
        }
        _ => {}
    }
}

#[tauri::command]
async fn decide_file_transfer(
    state: Model<'_>,
    id: [u8; 16],
    accepted: bool,
    directory_override: Option<PathBuf>,
) -> CommandResult {
    let model = state.inner().clone();
    let worker = model.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        worker.decide_file_transfer_to(id, accepted, directory_override)
    })
    .await;
    let messages = if accepted {
        ("无法接收文件。请确认接收目录可访问且请求未过期。", "Could not accept the files. Check the receive folder and whether the request has expired.")
    } else {
        ("文件接收请求已失效。", "The file request is no longer available.")
    };
    result.map_err(|error| report(&model, messages, error))?
        .map_err(|error| report(&model, messages, error))
}

#[tauri::command]
fn retry_file_transfer(state: Model<'_>, id: [u8; 16]) -> CommandResult {
    state.retry_file_transfer(id).map_err(|_| state.preferences().language.text(
        "无法重试这笔传输。请检查连接，或从待发送列表重新发送。",
        "Could not retry this transfer. Check the connection or send again from the list.",
    ).to_owned())
}

#[tauri::command]
fn cancel_file_transfer(state: Model<'_>, id: [u8; 16]) -> CommandResult {
    state.cancel_file_transfer(id)
        .map_err(|_| state.preferences().language.text("文件传输已结束。", "The file transfer has already ended.").to_owned())
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn confirm_exit(app: &AppHandle, state: &Snapshot) -> bool {
    let language = state.config.preferences.language;
    let message = if state.connected {
        if language == Language::En {
            w!("The computers are connected. Quitting will disconnect them and stop audio and input sharing. Quit now?")
        } else {
            w!("两台电脑已连接。退出将断开连接，并停止音频与键鼠共享。确定退出吗？")
        }
    } else if state.pairing_open || state.pairing.is_some() {
        if language == Language::En {
            w!("Quitting will end the current pairing. Quit now?")
        } else {
            w!("退出将结束当前配对。确定退出吗？")
        }
    } else {
        return true;
    };
    let owner = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
        .map(|handle| HWND(handle.0));
    unsafe {
        MessageBoxW(
            owner,
            message,
            if language == Language::En {
                w!("Quit yo-desk")
            } else {
                w!("退出yo-desk")
            },
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_SETFOREGROUND,
        ) == IDYES
    }
}

struct Instance(HANDLE);
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn instance() -> windows::core::Result<Option<Instance>> {
    unsafe {
        // The singleton only needs an open handle, including during a privilege change.
        const SYNCHRONIZE: u32 = 0x0010_0000;
        let guard = Instance(CreateMutexExW(None, w!("Local\\MSVToolDesktop"), 0, SYNCHRONIZE)?);
        Ok((GetLastError() != ERROR_ALREADY_EXISTS).then_some(guard))
    }
}

pub fn startup_error(detail: &str) {
    let message: Vec<_> =
        format!("yo-desk无法启动。\n请确认 Microsoft Edge WebView2 Runtime 已安装。\n\n{detail}")
            .encode_utf16()
            .chain([0])
            .collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            w!("yo-desk"),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub fn send_to_error() {
    unsafe {
        MessageBoxW(None, w!("无法添加到 yo-desk。请选择最多 64 项，并确认 yo-desk 和资源管理器均以普通权限运行。\nCould not add the selection. Select up to 64 items and run Explorer and yo-desk with standard permissions."), w!("yo-desk"), MB_OK | MB_ICONERROR);
    }
}

pub fn run(restarting: bool, selection: Vec<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let _instance = if restarting {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            match instance() {
                Ok(Some(guard)) => break guard,
                _ if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok(None) => return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "The previous yo-desk instance did not exit during restart.",
                ).into()),
                Err(error) => return Err(error.into()),
            }
        }
    } else {
        let Some(guard) = instance()? else {
            if !selection.is_empty() && !send_to::forward(&selection) { send_to_error(); }
            return Ok(());
        };
        guard
    };
    let app = tauri::Builder::default()
        .manage(Arc::new(draft::SendDraft::default()))
        .manage(InputSetup::default())
        .invoke_handler(tauri::generate_handler![
            open_repository,
            snapshot,
            choose_files_to_send,
            import_transfer_clipboard,
            remove_draft_file,
            draft_image_thumbnail,
            send_draft_files,
            decide_file_transfer,
            cancel_file_transfer,
            retry_file_transfer,
            get_logs,
            open_log_directory,
            get_app_info,
            configure_input_helper,
            restart_standard,
            set_preference,
            installed_fonts,
            get_startup_enabled,
            set_startup_enabled,
            choose_log_directory,
            choose_receive_directory,
            choose_transfer_directory,
            reset_receive_directory,
            set_logging,
            set_peer_alias,
            set_shortcuts,
            set_role,
            set_network,
            set_listener,
            allow_pairing,
            discover,
            connect_to,
            confirm_pairing,
            forget,
            disconnect,
            audio_devices,
            set_audio,
            set_offset,
            pause_input,
            tray::tray_ready,
            tray::tray_present,
            tray::tray_action,
        ])
        .setup(move |app| {
            let executable = std::env::current_exe()?;
            let directory = executable
                .parent()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无法定位程序所在目录"))?;
            let model = App::open(
                app.path().app_local_data_dir()?,
                directory.join("logs"),
                Arc::new(Windows),
            )?;
            if let Err(error) = startup::migrate_legacy() {
                model.command_failure("无法迁移开机自启动设置", error);
            }
            let preferences = model.preferences();
            app.manage(model.clone());
            if let Some(window) = app.get_webview_window("main") {
                if !Windows::is_elevated() {
                    if let Err(error) = send_to::register(&executable) { model.command_failure("无法注册资源管理器发送到菜单", error); }
                }
                send_to::listen(app.handle().clone(), HWND(window.hwnd()?.0), selection)?;
                model.on_file_offer(move |automatic| {
                    let pending = window.clone();
                    let _ = window.run_on_main_thread(move || {
                        if !automatic {
                            if !pending.is_visible().unwrap_or(true) {
                                let _ = pending.show();
                            }
                            let _ = pending.request_user_attention(Some(UserAttentionType::Informational));
                        }
                        let _ = pending.emit("sharing-update", ());
                    });
                });
            }
            tray::build(app.handle(), preferences.language)?;
            if let Err(error) = apply_appearance(app.handle(), &preferences, None) {
                model.command_failure("应用启动时的窗口设置失败", error);
            }
            if restarting || !preferences.silent_start {
                show(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::DragDrop(event) if window.label() == "main" => {
                handle_file_drop(window.app_handle(), event);
            }
            WindowEvent::Focused(false) if window.label() == tray::LABEL => {
                if !window.is_focused().unwrap_or(false) {
                    tray::dismiss_visible(window.app_handle());
                }
            }
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                if window.label() == tray::LABEL {
                    tray::close(window.app_handle());
                } else {
                    let _ = window.hide();
                }
            }
            _ => {}
        })
        .on_webview_event(|webview, event| {
            if let WebviewEvent::DragDrop(event) = event {
                if webview.label() == "main" {
                    handle_file_drop(webview.app_handle(), event);
                }
            }
        })
        .build(tauri::generate_context!())?;

    app.run(|app, event| {
        if matches!(event, RunEvent::Exit) {
            if let Some(state) = app.try_state::<Arc<App>>() {
                state.shutdown();
            }
        }
    });
    Ok(())
}
