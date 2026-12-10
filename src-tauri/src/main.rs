#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod desktop;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::{ffi::OsStr, process::ExitCode};

    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    if mode.as_deref() == Some(OsStr::new("--host-input-helper")) {
        let (Some(parent), Some(ticket), None) = (args.next(), args.next(), args.next()) else {
            return ExitCode::FAILURE;
        };
        let (Some(parent), Some(ticket)) = (
            parent.to_str().and_then(|value| value.parse().ok()),
            ticket.to_str(),
        ) else {
            return ExitCode::FAILURE;
        };
        return match yo_desk_core::platform::Windows::serve_host_capture(parent, ticket) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("yo-desk host input helper: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if mode.as_deref() == Some(OsStr::new("--input-helper")) {
        if args.next().is_some() {
            return ExitCode::FAILURE;
        }
        return match yo_desk_core::serve_from_installation() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("yo-desk input helper: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let positional_path = mode
        .as_deref()
        .is_some_and(|arg| std::path::Path::new(arg).is_absolute());
    let sending = positional_path || mode.as_deref() == Some(OsStr::new("--send-to"));
    let selection = if sending {
        mode.iter()
            .filter(|_| positional_path)
            .cloned()
            .chain(args.by_ref())
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if sending
        && (selection.is_empty()
            || selection.len() > yo_desk_core::FILE_LIMIT
            || !selection.iter().all(|path| path.is_absolute()))
    {
        desktop::send_to_error();
        return ExitCode::FAILURE;
    }
    let restarting = mode.as_deref() == Some(OsStr::new(desktop::restart::ARGUMENT));
    if restarting && desktop::restart::join(args).is_err() {
        return ExitCode::FAILURE;
    }
    if let Err(error) = desktop::run(restarting, selection) {
        desktop::startup_error(&error.to_string());
    }
    ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn main() {
    eprintln!("此版本包含 Windows 音频与键鼠后端。");
}
