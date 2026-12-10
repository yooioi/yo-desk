use std::{
    ffi::OsString,
    fs::File,
    io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{ERROR_CANCELLED, HANDLE, HWND, WAIT_OBJECT_0},
        System::{
            Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED},
            Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
        },
        UI::{
            Shell::{
                FOLDERID_System, SHGetKnownFolderPath, ShellExecuteExW, KF_FLAG_DEFAULT,
                SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
};
use yo_desk_core::Language;

const SCRIPT: &str = include_str!("../../../scripts/configure-input-helper.ps1");

fn command_args(install: Option<(&Path, &Path, &str)>, english: bool) -> io::Result<String> {
    let quote = |path: &Path| -> io::Result<String> {
        let text = path
            .to_str()
            .ok_or_else(|| io::Error::other("Invalid setup path"))?;
        Ok(format!("'{}'", text.replace('\'', "''")))
    };
    let action = match install {
        Some((source, settings, hash)) => format!(
            " -Source {} -ExpectedHash '{hash}' -ExpectedSettings {}",
            quote(source)?,
            quote(settings)?
        ),
        None => " -Remove".to_owned(),
    };
    let language = if english { " -English" } else { "" };
    let script = format!(
        "& {{\n{}\n}}{language}{action}",
        SCRIPT.trim_start_matches('\u{feff}')
    );
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let args = format!(
        "-NoLogo -NoProfile -NonInteractive -STA -EncodedCommand {}",
        STANDARD.encode(bytes)
    );
    if args.len() > 31_000 {
        return Err(io::Error::other("Input helper setup command is too long"));
    }
    Ok(args)
}

pub fn configure(
    owner: usize,
    remove: bool,
    settings: &Path,
    language: Language,
) -> io::Result<()> {
    let english = language == Language::En;
    let args = if remove {
        command_args(None, english)?
    } else {
        let source = std::env::current_exe()?;
        let mut hash = Sha256::new();
        io::copy(&mut File::open(&source)?, &mut hash)?;
        command_args(Some((&source, settings, &format!("{:x}", hash.finalize()))), english)?
    };
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(io::Error::other)?;
    }
    let launch = launch(owner, &args);
    unsafe { CoUninitialize() };
    let Some(process) = launch? else {
        return Ok(());
    };
    let handle = HANDLE(process.as_raw_handle());
    if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0;
    unsafe { GetExitCodeProcess(handle, &mut code).map_err(io::Error::other)? };
    match code {
        0 | 2 => Ok(()), // Completed, or declined in the authorization dialog.
        _ => Err(io::Error::other(format!(
            "Input helper setup exited with code {code}"
        ))),
    }
}

fn launch(owner: usize, arguments: &str) -> io::Result<Option<OwnedHandle>> {
    unsafe {
        let system = SHGetKnownFolderPath(&FOLDERID_System, KF_FLAG_DEFAULT, None)
            .map_err(io::Error::other)?;
        let directory = PathBuf::from(OsString::from_wide(system.as_wide()));
        CoTaskMemFree(Some(system.0.cast()));
        let executable = HSTRING::from(
            directory
                .join(r"WindowsPowerShell\v1.0\powershell.exe")
                .as_os_str(),
        );
        let working = HSTRING::from(directory.as_os_str());
        let arguments = HSTRING::from(arguments);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            hwnd: HWND(owner as *mut _),
            lpVerb: w!("runas"),
            lpFile: PCWSTR(executable.as_ptr()),
            lpParameters: PCWSTR(arguments.as_ptr()),
            lpDirectory: PCWSTR(working.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(error) = ShellExecuteExW(&mut info) {
            if error.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(io::Error::other(error));
        }
        if info.hProcess.is_invalid() {
            return Err(io::Error::other(
                "Input helper setup did not return a process handle",
            ));
        }
        Ok(Some(OwnedHandle::from_raw_handle(info.hProcess.0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(args: &str) -> String {
        let encoded = args.split_ascii_whitespace().last().unwrap();
        let bytes = STANDARD.decode(encoded).unwrap();
        String::from_utf16(
            &bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn encodes_bilingual_setup_and_quotes_paths() {
        let path = Path::new(r"C:\O'Brien\测试 & files\yo-desk.exe");
        let args = command_args(
            Some((path, Path::new(r"C:\settings.json"), &"a".repeat(64))),
            true,
        )
        .unwrap();
        assert!(script(&args).contains(
            r"-English -Source 'C:\O''Brien\测试 & files\yo-desk.exe'"
        ));
        assert!(script(&args).contains("$action.Arguments = '--input-helper'"));
        let args = command_args(None, false).unwrap();
        assert!(script(&args).ends_with("} -Remove"));
    }
}
