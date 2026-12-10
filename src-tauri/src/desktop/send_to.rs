use std::{
    ffi::OsString,
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{
        mpsc::{sync_channel, SyncSender},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager};
use windows::{
    core::{w, Interface, BOOL, HSTRING},
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            Com::{CoCreateInstance, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER},
            DataExchange::COPYDATASTRUCT,
        },
        UI::{
            Shell::{
                DefSubclassProc, FOLDERID_SendTo, IShellLinkW, SHGetKnownFolderPath,
                SetWindowSubclass, ShellLink, KF_FLAG_DEFAULT,
            },
            WindowsAndMessaging::{
                EnumWindows, GetPropW, SendMessageTimeoutW, SetPropW, SMTO_ABORTIFHUNG, WM_COPYDATA,
            },
        },
    },
};
use yo_desk_core::{App, FILE_LIMIT};

const MARKER: windows::core::PCWSTR = w!("yo-desk.SendTo.v1");
const TAG: usize = 0x59445331;
static INBOX: OnceLock<SyncSender<Vec<PathBuf>>> = OnceLock::new();
pub(super) static LAST_IMPORT: Mutex<(u64, Option<String>)> = Mutex::new((0, None));

// Called on the main STA thread. A shortcut receives Explorer's selection as separate arguments.
pub(super) fn register(executable: &Path) -> windows::core::Result<()> {
    unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_SendTo, KF_FLAG_DEFAULT, None)?;
        let directory = PathBuf::from(OsString::from_wide(folder.as_wide()));
        CoTaskMemFree(Some(folder.0.cast()));
        save_link(executable, &directory.join("yo-desk.lnk"))
    }
}

unsafe fn save_link(executable: &Path, destination: &Path) -> windows::core::Result<()> {
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    link.SetPath(&HSTRING::from(executable.as_os_str()))?;
    link.SetArguments(w!("--send-to"))?;
    link.cast::<IPersistFile>()?
        .Save(&HSTRING::from(destination.as_os_str()), true)
}

fn decode(data: &[u16]) -> Option<Vec<PathBuf>> {
    let data = data.strip_suffix(&[0])?;
    let paths: Vec<_> = data
        .split(|unit| *unit == 0)
        .take(FILE_LIMIT + 1)
        .map(|name| PathBuf::from(OsString::from_wide(name)))
        .collect();
    (paths.len() <= FILE_LIMIT && paths.iter().all(|path| path.is_absolute())).then_some(paths)
}

unsafe extern "system" fn receive(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_COPYDATA && lp.0 != 0 {
        let packet = &*(lp.0 as *const COPYDATASTRUCT);
        if packet.dwData == TAG
            && !packet.lpData.is_null()
            && packet.cbData <= 65536
            && packet.cbData.is_multiple_of(2)
        {
            let data =
                std::slice::from_raw_parts(packet.lpData.cast::<u16>(), packet.cbData as usize / 2);
            let accepted = decode(data)
                .is_some_and(|paths| INBOX.get().is_some_and(|tx| tx.try_send(paths).is_ok()));
            return LRESULT(isize::from(accepted));
        }
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

pub(super) fn listen(app: AppHandle, hwnd: HWND, initial: Vec<PathBuf>) -> io::Result<()> {
    let (tx, rx) = sync_channel(16);
    if !initial.is_empty() {
        tx.try_send(initial).map_err(io::Error::other)?;
    }
    INBOX
        .set(tx)
        .map_err(|_| io::Error::other("Send To already initialized"))?;
    unsafe {
        SetWindowSubclass(hwnd, Some(receive), TAG, 0).ok()?;
        SetPropW(hwnd, MARKER, Some(HANDLE(1usize as _)))?;
    }
    thread::spawn(move || {
        for paths in rx {
            let draft = app.state::<std::sync::Arc<super::draft::SendDraft>>();
            let language = app.state::<std::sync::Arc<App>>().preferences().language;
            let error = draft.stage(paths, language).err();
            {
                let mut status = LAST_IMPORT.lock().unwrap();
                status.0 += 1;
                status.1 = error;
            }
            super::show(&app);
        }
    });
    Ok(())
}

unsafe extern "system" fn find(hwnd: HWND, output: LPARAM) -> BOOL {
    if !GetPropW(hwnd, MARKER).is_invalid() {
        *(output.0 as *mut HWND) = hwnd;
        return false.into();
    }
    true.into()
}

pub(super) fn forward(paths: &[PathBuf]) -> bool {
    let data: Vec<u16> = paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]))
        .collect();
    let packet = COPYDATASTRUCT {
        dwData: TAG,
        cbData: (2 * data.len()) as u32,
        lpData: data.as_ptr() as _,
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut hwnd = HWND::default();
        unsafe {
            let _ = EnumWindows(Some(find), LPARAM((&mut hwnd as *mut HWND) as isize));
            if !hwnd.is_invalid() {
                let mut result = 0;
                SendMessageTimeoutW(
                    hwnd,
                    WM_COPYDATA,
                    WPARAM(0),
                    LPARAM((&packet as *const _) as isize),
                    SMTO_ABORTIFHUNG,
                    2000,
                    Some(&mut result),
                );
                return result == 1;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(75));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explorer_shortcut_stores_executable_and_send_to_mode() {
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, STGM_READ,
        };
        let path = std::env::temp_dir().join(format!("yo-desk-send-to-{}.lnk", std::process::id()));
        let exe = std::env::current_exe().unwrap();
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            save_link(&exe, &path).unwrap();
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.cast::<IPersistFile>()
                .unwrap()
                .Load(&HSTRING::from(path.as_os_str()), STGM_READ)
                .unwrap();
            let mut value = [0u16; 1024];
            link.GetArguments(&mut value).unwrap();
            assert_eq!(
                OsString::from_wide(&value[..value.iter().position(|c| *c == 0).unwrap()]),
                "--send-to"
            );
            link.GetPath(&mut value, std::ptr::null_mut(), 0).unwrap();
            assert_eq!(
                PathBuf::from(OsString::from_wide(
                    &value[..value.iter().position(|c| *c == 0).unwrap()]
                )),
                exe
            );
            drop(link);
            CoUninitialize();
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn selection_preserves_unicode_and_enforces_boundaries() {
        let encode = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            decode(&encode("C:\\two words.txt\0D:\\文档\0")).unwrap(),
            [
                PathBuf::from(r"C:\two words.txt"),
                PathBuf::from(r"D:\文档")
            ]
        );
        assert!(decode(&encode("relative.txt\0")).is_none());
        assert!(decode(&encode("C:\\file")).is_none());
        assert!(decode(&encode(&"C:\\file\0".repeat(FILE_LIMIT + 1))).is_none());
    }
}
