use std::{io, os::windows::ffi::OsStrExt};

use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::ERROR_FILE_NOT_FOUND,
        System::Registry::{
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
            RRF_RT_REG_SZ,
        },
    },
};

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
pub fn registered(name: &str) -> io::Result<bool> {
    let entry = HSTRING::from(name);
    let mut bytes = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            &entry,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    status.ok().map_err(io::Error::other)?;
    Ok(bytes > 2)
}

pub fn register(name: &str, enabled: bool) -> io::Result<()> {
    let entry = HSTRING::from(name);
    if !enabled {
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, &entry) };
        return if status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            status.ok().map_err(io::Error::other)
        };
    }
    let executable = std::env::current_exe()?;
    let quote = u16::from(b'"');
    let command: Vec<u16> = std::iter::once(quote)
        .chain(executable.as_os_str().encode_wide())
        .chain([quote, 0])
        .collect();
    if command.len() > 261 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Startup command exceeds 260 characters",
        ));
    }
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN,
            &entry,
            REG_SZ.0,
            Some(command.as_ptr().cast()),
            (command.len() * size_of::<u16>()) as u32,
        )
    }
    .ok()
    .map_err(io::Error::other)
}

// Preserve startup behavior when upgrading from the previous product name.
pub fn migrate_legacy() -> io::Result<()> {
    let legacy = "双机同连";
    if registered(legacy)? {
        register("yo-desk", true)?;
        register(legacy, false)?;
    }
    Ok(())
}
