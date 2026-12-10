use std::{
    ffi::OsString,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    os::windows::ffi::OsStringExt,
    thread,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use windows::{
    core::{Interface, BSTR, HSTRING},
    Win32::{
        System::{
            Com::{
                CoCreateGuid, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                IDispatch, IServiceProvider, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
            },
            Variant::VARIANT,
        },
        UI::{
            Shell::{
                FOLDERID_LocalAppData, IShellBrowser, IShellDispatch2, IShellFolderViewDual,
                IShellWindows, SHGetKnownFolderPath, SID_STopLevelBrowser,
                ShellWindows, KF_FLAG_DEFAULT,
                SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
};
use yo_desk_core::platform::Windows;

pub(crate) const ARGUMENT: &str = "--relaunch-window";
const TIMEOUT: Duration = Duration::from_secs(10);

fn user_key() -> io::Result<String> {
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) }
        .map_err(io::Error::other)?;
    let wide = unsafe { path.as_wide() };
    let units = OsString::from_wide(wide);
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    let path = std::path::PathBuf::from(units);
    let normalized = path.as_os_str().to_string_lossy().to_ascii_lowercase();
    Ok(format!("{:x}", Sha256::digest(normalized.as_bytes())))
}

pub(super) fn launch() -> io::Result<bool> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let ticket = unsafe { CoCreateGuid() }
        .map_err(io::Error::other)?
        .to_u128();
    let args = format!(
        "{ARGUMENT} {} {ticket:032x} 0 {}",
        listener.local_addr()?.port(),
        user_key()?
    );
    let exe = std::env::current_exe()?;
    let executable = HSTRING::from(exe.as_os_str());
    with_explorer(|application| {
        unsafe {
            application.ShellExecute(
                &BSTR::from_wide(&executable),
                &VARIANT::from(args.as_str()),
                &VARIANT::default(),
                &VARIANT::from("open"),
                &VARIANT::from(SW_SHOWNORMAL.0),
            )
        }
        .map_err(io::Error::other)
    })?;

    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut received = [0; 16];
                stream.set_read_timeout(Some(Duration::from_millis(200)))?;
                if stream.read_exact(&mut received).is_ok() && received == ticket.to_be_bytes() {
                    return Ok(true);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(35));
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "Restart was not confirmed for the current Windows account",
    ))
}

pub(crate) fn join(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let parse_error = || io::Error::new(io::ErrorKind::InvalidInput, "Invalid restart arguments");
    let args: Vec<_> = args.take(5).collect();
    let [port, ticket, expected, account] = args.as_slice() else {
        return Err(parse_error());
    };
    let port = port
        .to_str()
        .and_then(|value| value.parse().ok())
        .ok_or_else(parse_error)?;
    let ticket = ticket
        .to_str()
        .and_then(|value| u128::from_str_radix(value, 16).ok())
        .ok_or_else(parse_error)?;
    let expected = match expected.to_str() {
        Some("0") => false,
        Some("1") => true,
        _ => return Err(parse_error()),
    };
    if expected != Windows::is_elevated() || account.to_str() != Some(user_key()?.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Restart account or privilege did not match",
        ));
    }
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into();
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(&ticket.to_be_bytes())
}

fn with_explorer(action: impl FnOnce(IShellDispatch2) -> io::Result<()>) -> io::Result<()> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() }.map_err(io::Error::other)?;
    let result = explorer_dispatch().and_then(action);
    unsafe { CoUninitialize() };
    result
}

fn explorer_dispatch() -> io::Result<IShellDispatch2> {
    // Use the desktop shell in the interactive user's Explorer process.
    unsafe {
        let shell: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let desktop = VARIANT::from(0i32);
        let empty = VARIANT::default();
        let mut window = 0;
        let provider: IServiceProvider = shell
            .FindWindowSW(
                &desktop,
                &empty,
                SWC_DESKTOP,
                &mut window,
                SWFO_NEEDDISPATCH,
            )?
            .cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        let dispatch: IDispatch = browser
            .QueryActiveShellView()?
            .GetItemObject(SVGIO_BACKGROUND)?;
        let view: IShellFolderViewDual = dispatch.cast()?;
        Ok(view.Application()?.cast()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows Explorer desktop"]
    fn resolves_interactive_explorer_dispatch() {
        with_explorer(|_| Ok(())).unwrap();
    }

    #[test]
    fn acknowledges_only_the_requested_privilege_and_account() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let ticket = 0xde0123456789abcdu128;
        let elevated = Windows::is_elevated();
        let key = user_key().unwrap();
        let args = |expected: bool, account: &str| {
            [
                OsString::from(&port),
                OsString::from(format!("{ticket:032x}")),
                OsString::from(u8::from(expected).to_string()),
                OsString::from(account),
            ]
            .into_iter()
        };
        assert!(join(args(!elevated, &key)).is_err());
        assert!(join(args(elevated, "different account")).is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        join(args(elevated, &key)).unwrap();
        let (mut child, _) = listener.accept().unwrap();
        let mut received = [0; 16];
        child.read_exact(&mut received).unwrap();
        assert_eq!(received, ticket.to_be_bytes());
    }
}
