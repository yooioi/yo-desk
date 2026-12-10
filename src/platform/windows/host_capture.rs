use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc as thread_channel, Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::{
    io::{self as async_io, AsyncRead, AsyncWrite},
    net::windows::named_pipe::{ClientOptions, ServerOptions},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::timeout,
};
use windows::{
    core::{w, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{ERROR_CANCELLED, HANDLE, HWND},
        Security::{EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER},
        Storage::FileSystem::SECURITY_IDENTIFICATION,
        System::{
            Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
            Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                GetCurrentProcess, GetProcessId, OpenProcess, OpenProcessToken,
                QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            Shell::{
                ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
};

use crate::{
    network::{self, Receiver},
    platform::{Capture, InputGuard, LocalInput},
};

const FRAME_LIMIT: usize = 256;
const START_TIMEOUT: Duration = Duration::from_secs(4);
const HOOK_TIMEOUT: Duration = Duration::from_millis(30);
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Serialize, Deserialize)]
enum FromHelper {
    Ready,
    Active(u64),
    Input { session: u64, event: LocalInput },
}

#[derive(Serialize, Deserialize)]
enum ToHelper {
    Active(u64),
    Handled(bool),
}

struct CaptureState {
    callback: Option<Capture>,
    session: u64,
    elevated: bool,
}

static CAPTURE: Mutex<CaptureState> = Mutex::new(CaptureState {
    callback: None,
    session: 0,
    elevated: false,
});
static RUNNING: AtomicBool = AtomicBool::new(false);
static LINK: tokio::sync::Mutex<Option<Link>> = tokio::sync::Mutex::const_new(None);

fn capture_session() -> &'static watch::Sender<u64> {
    static SESSION: OnceLock<watch::Sender<u64>> = OnceLock::new();
    SESSION.get_or_init(|| watch::channel(0).0)
}

struct LocalCapture {
    _hook: Box<dyn InputGuard>,
}

impl InputGuard for LocalCapture {}

impl Drop for LocalCapture {
    fn drop(&mut self) {
        let mut state = CAPTURE.lock().unwrap();
        state.callback = None;
        state.elevated = false;
        capture_session().send_replace(0);
    }
}

pub(super) fn install(callback: Capture) -> Result<Box<dyn InputGuard>> {
    let hook = super::input::install(Arc::new(|event| dispatch(0, event)))?;
    let mut state = CAPTURE.lock().unwrap();
    state.session = state.session.wrapping_add(1).max(1);
    state.callback = Some(callback);
    capture_session().send_replace(state.session);
    Ok(Box::new(LocalCapture { _hook: hook }))
}

fn dispatch(session: u64, event: LocalInput) -> bool {
    let state = CAPTURE.lock().unwrap();
    let selected = if state.elevated { state.session } else { 0 };
    selected == session
        && state
            .callback
            .as_ref()
            .is_some_and(|callback| callback(event))
}

fn choose_capture(session: u64) {
    let mut state = CAPTURE.lock().unwrap();
    let elevated = session != 0 && session == state.session && state.callback.is_some();
    if state.elevated && !elevated {
        if let Some(callback) = &state.callback {
            callback(LocalInput::CaptureLost);
        }
    }
    state.elevated = elevated;
}

struct Link {
    stop: oneshot::Sender<()>,
    worker: JoinHandle<()>,
}

pub(super) fn enabled() -> bool {
    RUNNING.load(Ordering::Acquire)
}

pub(super) async fn configure(owner: usize, enabled: bool) -> Result<()> {
    let mut link = LINK.lock().await;
    if enabled && self::enabled() {
        return Ok(());
    }
    if let Some(previous) = link.take() {
        let _ = previous.stop.send(());
        let _ = previous.worker.await;
    }
    if !enabled {
        return Ok(());
    }

    let ticket = hex::encode(network::nonce()?);
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(pipe_name(&ticket))?;
    let Some(process) = tokio::task::spawn_blocking(move || launch(owner, &ticket)).await?? else {
        return Ok(());
    };
    timeout(START_TIMEOUT, server.connect()).await??;
    let process_handle = HANDLE(process.as_raw_handle());
    let mut client = 0;
    unsafe { GetNamedPipeClientProcessId(HANDLE(server.as_raw_handle()), &mut client)? };
    ensure!(
        client != 0 && client == unsafe { GetProcessId(process_handle) },
        "Unexpected host input helper process"
    );
    let (read, write) = async_io::split(server);
    let mut receiver = Receiver::new(read);
    receiver.set_limit(FRAME_LIMIT);
    ensure!(
        matches!(
            timeout(START_TIMEOUT, receive(&mut receiver)).await??,
            FromHelper::Ready
        ),
        "Host input helper did not initialize"
    );
    let (stop, stopped) = oneshot::channel();
    RUNNING.store(true, Ordering::Release);
    let worker = tokio::spawn(async move {
        let _ = route(receiver, write, stopped).await;
        choose_capture(0);
        RUNNING.store(false, Ordering::Release);
    });
    *link = Some(Link { stop, worker });
    Ok(())
}

async fn route(
    mut read: Receiver<impl AsyncRead + Unpin>,
    mut write: impl AsyncWrite + Unpin,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let mut active = capture_session().subscribe();
    loop {
        let session = *active.borrow_and_update();
        send(&mut write, &ToHelper::Active(session)).await?;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(()),
                result = active.changed() => {
                    result?;
                    break;
                }
                message = receive(&mut read) => {
                    match message? {
                        FromHelper::Active(acknowledged) if acknowledged == session => {
                            choose_capture(session);
                        }
                        FromHelper::Active(_) => {}
                        FromHelper::Input { session, event } if session != 0 => {
                            let handled = dispatch(session, event);
                            send(&mut write, &ToHelper::Handled(handled)).await?;
                        }
                        _ => bail!("Unexpected host input helper message"),
                    }
                }
            }
        }
    }
}

fn pipe_name(ticket: &str) -> String {
    format!(r"\\.\pipe\yo-desk-host-input-{ticket}")
}

fn launch(owner: usize, ticket: &str) -> Result<Option<OwnedHandle>> {
    let executable = HSTRING::from(std::env::current_exe()?.as_os_str());
    let arguments = HSTRING::from(format!(
        "--host-input-helper {} {ticket}",
        std::process::id()
    ));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        hwnd: HWND(owner as *mut _),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(executable.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = ShellExecuteExW(&mut info);
        CoUninitialize();
        match result {
            Ok(()) if !info.hProcess.is_invalid() => {
                Ok(Some(OwnedHandle::from_raw_handle(info.hProcess.0)))
            }
            Ok(()) => bail!("Host input helper did not return a process handle"),
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) fn serve(parent: u32, ticket: &str) -> Result<()> {
    ensure!(
        super::Windows::is_elevated(),
        "Host input helper requires admin approval"
    );
    ensure!(
        ticket.len() == 32 && ticket.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid host input helper ticket"
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_helper(parent, ticket))
}

async fn run_helper(parent: u32, ticket: &str) -> Result<()> {
    // The standard-permission pipe server may identify the client, but may not
    // impersonate the elevated token.
    let pipe = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(pipe_name(ticket))?;
    verify_parent(HANDLE(pipe.as_raw_handle()), parent)?;
    let (read, mut write) = async_io::split(pipe);
    let mut receiver = Receiver::new(read);
    receiver.set_limit(FRAME_LIMIT);
    let (events, mut incoming) = mpsc::channel(1);
    let active = Arc::new(AtomicU64::new(0));
    let capturing = active.clone();
    let _hook = super::input::install(Arc::new(move |event| {
        let session = capturing.load(Ordering::Acquire);
        if session == 0 {
            return false;
        }
        let (reply, handled) = thread_channel::sync_channel(1);
        if events.try_send((session, event, reply)).is_err() {
            return false;
        }
        handled.recv_timeout(HOOK_TIMEOUT).unwrap_or(false)
    }))?;
    send(&mut write, &FromHelper::Ready).await?;
    loop {
        tokio::select! {
            biased;
            message = receive(&mut receiver) => {
                let ToHelper::Active(session) = message? else {
                    bail!("Unexpected host input helper response");
                };
                active.store(session, Ordering::Release);
                send(&mut write, &FromHelper::Active(session)).await?;
            }
            Some((session, event, reply)) = incoming.recv() => {
                send(&mut write, &FromHelper::Input { session, event }).await?;
                let handled = timeout(RESPONSE_TIMEOUT, async {
                    loop {
                        match receive(&mut receiver).await? {
                            ToHelper::Handled(value) => return Ok::<_, anyhow::Error>(value),
                            ToHelper::Active(session) => {
                                active.store(session, Ordering::Release);
                                send(&mut write, &FromHelper::Active(session)).await?;
                            }
                        }
                    }
                }).await??;
                if reply.send(handled).is_err() {
                    bail!("Host input dispatcher missed the hook deadline");
                }
            }
        }
    }
}

async fn send(write: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    timeout(
        RESPONSE_TIMEOUT,
        network::send_bounded(write, &payload, FRAME_LIMIT),
    )
    .await?
}

async fn receive<T: DeserializeOwned>(read: &mut Receiver<impl AsyncRead + Unpin>) -> Result<T> {
    Ok(serde_json::from_slice(&read.frame().await?)?)
}

fn verify_parent(pipe: HANDLE, expected: u32) -> Result<()> {
    unsafe {
        let mut pid = 0;
        GetNamedPipeServerProcessId(pipe, &mut pid)?;
        ensure!(
            pid != 0 && pid == expected,
            "Unexpected host input pipe owner"
        );
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let process = OwnedHandle::from_raw_handle(process.0);
        let parent = HANDLE(process.as_raw_handle());
        let current = GetCurrentProcess();
        ensure!(
            super::integrity_level(parent).is_some_and(|level| (0x2000..0x3000).contains(&level)),
            "Host input helper requires a standard-permission parent"
        );
        let (mut parent_session, mut current_session) = (0, 0);
        ProcessIdToSessionId(pid, &mut parent_session)?;
        ProcessIdToSessionId(std::process::id(), &mut current_session)?;
        ensure!(
            parent_session == current_session,
            "Host input helper requires the same session"
        );
        ensure!(
            process_image(parent)? == process_image(current)?,
            "Unexpected host process image"
        );
        let parent_user = user_token(parent)?;
        let current_user = user_token(current)?;
        let parent_sid = (*parent_user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let current_sid = (*current_user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        EqualSid(parent_sid, current_sid).context("Approve using the current Windows account")?;
    }
    Ok(())
}

fn user_token(process: HANDLE) -> Result<Vec<usize>> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = OwnedHandle::from_raw_handle(token.0);
        let handle = HANDLE(token.as_raw_handle());
        let mut bytes = 0;
        let _ = GetTokenInformation(handle, TokenUser, None, 0, &mut bytes);
        ensure!(
            (bytes as usize) >= size_of::<TOKEN_USER>(),
            "Invalid user token"
        );
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            handle,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
        Ok(storage)
    }
}

fn process_image(process: HANDLE) -> io::Result<Vec<u16>> {
    let mut image = vec![0; 32768];
    let mut length = image.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(image.as_mut_ptr()),
            &mut length,
        )
        .map_err(io::Error::other)?;
    }
    image.truncate(length as usize);
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Input;

    #[tokio::test]
    async fn named_pipe_routes_only_the_current_capture_and_falls_back_on_close() {
        let name = pipe_name(&hex::encode(network::nonce().unwrap()));
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .unwrap();
        let client = ClientOptions::new().open(&name).unwrap();
        timeout(START_TIMEOUT, server.connect())
            .await
            .unwrap()
            .unwrap();
        let session = 7;
        let lost = Arc::new(AtomicBool::new(false));
        {
            let mut state = CAPTURE.lock().unwrap();
            state.session = session;
            let lost = lost.clone();
            state.callback = Some(Arc::new(move |event| {
                if matches!(event, LocalInput::CaptureLost) {
                    lost.store(true, Ordering::Release);
                    return false;
                }
                true
            }));
        }
        capture_session().send_replace(session);
        let (read, write) = async_io::split(server);
        let mut read = Receiver::new(read);
        read.set_limit(FRAME_LIMIT);
        let (_stop, stopped) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let result = route(read, write, stopped).await;
            choose_capture(0);
            result
        });
        let (read, mut write) = async_io::split(client);
        let mut read = Receiver::new(read);
        assert!(matches!(
            timeout(RESPONSE_TIMEOUT, receive(&mut read)).await.unwrap().unwrap(),
            ToHelper::Active(current) if current == session
        ));
        assert!(dispatch(0, LocalInput::MotionGate));
        send(&mut write, &FromHelper::Active(session))
            .await
            .unwrap();
        for (session, expected) in [(session - 1, false), (session, true)] {
            send(
                &mut write,
                &FromHelper::Input {
                    session,
                    event: LocalInput::Input(Input::Key {
                        usage: 4,
                        down: true,
                    }),
                },
            )
            .await
            .unwrap();
            assert!(matches!(
                timeout(RESPONSE_TIMEOUT, receive(&mut read)).await.unwrap().unwrap(),
                ToHelper::Handled(value) if value == expected
            ));
        }
        assert!(!dispatch(0, LocalInput::MotionGate));
        drop((read, write));
        assert!(timeout(RESPONSE_TIMEOUT, worker)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(lost.load(Ordering::Acquire));
        assert!(dispatch(0, LocalInput::MotionGate));
        capture_session().send_replace(0);
        CAPTURE.lock().unwrap().callback = None;
    }
}
