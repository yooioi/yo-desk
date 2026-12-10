use crate::input_diagnostics::{ipc_error, observe, HelperState, PeerRoute, Trace};

use std::{
    fs,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Result};
use serde::{Deserialize, Serialize};
use tokio::{
    io::split,
    net::{TcpListener, UdpSocket},
    runtime::{Builder, Runtime},
    sync::{mpsc, oneshot, watch},
    time::{interval, sleep, timeout, Instant, MissedTickBehavior},
};

use crate::{
    audio::{Playback, FRAME},
    control::{Injection, Outbound, Router, Shortcuts},
    diagnostics::{LogLevel, LogSettings, LogStore, LogView},
    elevated::{Client as InputHelper, Challenge, ProbeEvent, SignedInput},
    identity::{display, Fingerprint, Identity},
    network::{self, Packet, Receiver, SecureStream, DEADLINE, HEARTBEAT},
    platform::{AudioDevice, Input, Platform},
    preferences::{PreferenceChange, Preferences, FILE_OFFER_TIMEOUTS, ZOOM_LEVELS},
    routing::{default_offset, Desktop, Offset},
    sharing::{AutoReceive, Id as TransferId, OutgoingFile, ReceiveDestination, Sharing, SharingView},
};

const PEER_OFFLINE_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Unset,
    Host,
    Peer,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    pub address: Ipv4Addr,
    pub name: String,
    pub(crate) fingerprint: Fingerprint,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub role: Role,
    pub peer: Option<Device>,
    pub peer_alias: Option<String>,
    pub shortcuts: Shortcuts,
    pub logging: LogSettings,
    pub preferences: Preferences,
    pub receive_directory: Option<PathBuf>,
    pub volume: u32,
    pub muted: bool,
    pub keyboard_paused: bool,
    pub output: Option<String>,
    pub offset: Option<Offset>,
    pub interface: Option<Ipv4Addr>,
    pub network: NetworkSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkSettings {
    pub control_port: u16,
    pub audio_port: u16,
    pub discovery_port: u16,
    pub discovery_timeout_ms: u32,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            control_port: 24860,
            audio_port: 24861,
            discovery_port: 24862,
            discovery_timeout_ms: 700,
        }
    }
}

impl NetworkSettings {
    fn valid(self) -> bool {
        self.control_port != 0
            && self.audio_port != 0
            && self.discovery_port != 0
            && self.control_port != self.audio_port
            && (100..=10_000).contains(&self.discovery_timeout_ms)
    }

    async fn discover(self, interface: Option<Ipv4Addr>) -> Result<Vec<Device>> {
        network::discover(
            interface,
            self.discovery_port,
            Duration::from_millis(self.discovery_timeout_ms.into()),
        )
        .await
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            role: Role::Unset,
            peer: None,
            peer_alias: None,
            shortcuts: Shortcuts::default(),
            logging: LogSettings::default(),
            preferences: Preferences::default(),
            receive_directory: None,
            volume: 100,
            muted: false,
            keyboard_paused: false,
            output: None,
            offset: None,
            interface: None,
            network: NetworkSettings::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    pub config: Config,
    pub name: String,
    pub address: Option<Ipv4Addr>,
    pub fingerprint: String,
    pub connected: bool,
    pub remote_focus: bool,
    pub input_unavailable: bool,
    pub elevated_input: bool,
    pub listening: bool,
    pub listener_stopped: bool,
    pub pairing_open: bool,
    pub pairing: Option<Pairing>,
    pub audio: AudioStatus,
    pub local_desktop: Desktop,
    pub remote_desktop: Desktop,
    pub offset: Offset,
    pub error: Option<Problem>,
    pub error_revision: u64,
    pub connection_paused: bool,
    pub peer_offline: bool,
    pub sharing_supported: bool,
    pub sharing: SharingView,
    pub receive_directory: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Pairing {
    pub name: String,
    pub code: String,
    pub fingerprint: String,
    pub confirmed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStatus {
    #[default]
    Idle,
    Streaming,
    Retrying,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    Connection,
    Pairing,
    Listening,
    Discovery,
    Input,
}

#[derive(Default)]
struct State {
    config: Config,
    status: Snapshot,
    pairing_until: Option<Instant>,
    pending: Option<PendingPairing>,
    address: Option<Ipv4Addr>,
    running: bool,
    logs: LogStore,
    connection_paused: bool,
    peer_unreachable_since: Option<Instant>,
    listener_stopped: bool,
    session: Option<mpsc::Sender<EndSession>>,
}

struct EndSession {
    forget: bool,
    completed: oneshot::Sender<Result<()>>,
}

struct PendingPairing {
    prompt: Pairing,
    decision: Option<oneshot::Sender<bool>>,
}

pub struct App {
    path: PathBuf,
    default_log_directory: PathBuf,
    platform: Arc<dyn Platform>,
    identity: Identity,
    name: String,
    state: Mutex<State>,
    router: Arc<Mutex<Router>>,
    playback: Arc<Playback>,
    sharing: Sharing,
    input_trace: Trace,
    #[cfg(test)]
    input_helper_test_address: Mutex<Option<SocketAddrV4>>,
    signal: watch::Sender<u64>,
    finished: (Mutex<bool>, Condvar),
}

fn validate_receive_directory(path: &std::path::Path) -> Result<()> {
    ensure!(path.is_absolute(), "Receive directory must be absolute");
    ensure!(fs::metadata(path)?.is_dir(), "Receive location must be a directory");
    Ok(())
}

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<Result<Runtime, std::io::Error>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
        })
        .as_ref()
        .map_err(|error| anyhow!("无法启动会话线程：{error}"))
}

impl App {
    pub fn open(
        path: PathBuf,
        default_log_directory: PathBuf,
        platform: Arc<dyn Platform>,
    ) -> Result<Arc<Self>> {
        Self::open_with_trace(path, default_log_directory, platform, None)
    }

    fn open_with_trace(
        path: PathBuf,
        default_log_directory: PathBuf,
        platform: Arc<dyn Platform>,
        trace: Option<Trace>,
    ) -> Result<Arc<Self>> {
        let identity = Identity::open(&path)?;
        let mut config: Config = match fs::read(path.join("settings.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(error) => return Err(error.into()),
        };
        let name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "我的电脑".into())
            .chars()
            .take(24)
            .collect();
        if !config.shortcuts.valid() {
            config.shortcuts = Shortcuts::default();
        }
        if !config.network.valid() {
            config.network = NetworkSettings::default();
        }
        if !ZOOM_LEVELS.contains(&config.preferences.zoom) {
            config.preferences.zoom = Preferences::default().zoom;
        }
        if !FILE_OFFER_TIMEOUTS.contains(&config.preferences.file_offer_timeout_secs) {
            config.preferences.file_offer_timeout_secs = Preferences::default().file_offer_timeout_secs;
        }
        #[cfg(all(windows, not(test)))]
        let input_trace = trace.unwrap_or_else(|| Trace::start(path.join("input-diagnostics"), "main", Some(match config.role {
            Role::Host => "host",
            Role::Peer => "peer",
            Role::Unset => "unset",
        })));
        #[cfg(any(not(windows), test))]
        let input_trace = trace.unwrap_or_default();
        let logs = LogStore::start(&default_log_directory, &config.logging);
        let mut router = Router::default();
        router.set_shortcuts(config.shortcuts);
        let (signal, receiver) = watch::channel(0);
        let app = Arc::new(Self {
            path,
            default_log_directory,
            name,
            identity,
            platform,
            signal,
            state: Mutex::new(State {
                config,
                running: true,
                logs,
                ..State::default()
            }),
            router: Arc::new(Mutex::new(router)),
            playback: Arc::new(Playback::default()),
            sharing: Sharing::default(),
            input_trace,
            #[cfg(test)]
            input_helper_test_address: Mutex::new(None),
            finished: (Mutex::new(false), Condvar::new()),
        });
        let config = app.config();
        app.playback.volume(config.volume, config.muted);
        app.sharing.set_clipboard(config.preferences.clipboard);
        app.log("程序已启动");
        runtime()?.spawn(supervise(app.clone(), receiver));
        Ok(app)
    }

    fn config(&self) -> Config {
        self.state.lock().unwrap().config.clone()
    }

    fn modify(&self, update: impl FnOnce(&mut Config)) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let mut config = state.config.clone();
        update(&mut config);
        self.save(&config)?;
        state.config = config;
        Ok(())
    }

    fn save(&self, config: &Config) -> Result<()> {
        let staged = self.path.join("settings.tmp");
        fs::write(&staged, serde_json::to_vec_pretty(config)?)?;
        fs::rename(staged, self.path.join("settings.json"))?;
        Ok(())
    }

    fn restart(&self) {
        self.signal.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().unwrap();
        let mut snapshot = state.status.clone();
        snapshot.config = state.config.clone();
        snapshot.connection_paused = state.connection_paused;
        snapshot.peer_offline = state.config.role == Role::Host
            && state.config.peer.is_some()
            && !snapshot.connected
            && !state.connection_paused
            && state.peer_unreachable_since.is_some_and(|since| since.elapsed() >= PEER_OFFLINE_AFTER);
        snapshot.listener_stopped = state.listener_stopped;
        snapshot.name = self.name.clone();
        snapshot.fingerprint = display(&self.identity.fingerprint);
        snapshot.address = state.config.interface.or_else(network::lan_address);
        snapshot.pairing_open = state
            .pairing_until
            .is_some_and(|deadline| deadline > Instant::now());
        snapshot.pairing = state.pending.as_ref().map(|pending| pending.prompt.clone());
        snapshot.offset = state
            .config
            .offset
            .unwrap_or_else(|| default_offset(&snapshot.local_desktop, &snapshot.remote_desktop));
        drop(state);
        snapshot.remote_focus = self.router.lock().unwrap().remote();
        snapshot.sharing_supported &= snapshot.connected;
        snapshot.elevated_input &= snapshot.connected;
        snapshot.sharing = self.sharing.view();
        snapshot.receive_directory = snapshot.config.receive_directory.clone()
            .or_else(|| self.sharing.default_directory().ok());
        snapshot
    }

    pub fn logs(&self) -> LogView {
        let state = self.state.lock().unwrap();
        state.logs.view(
            state.config.logging.clone(),
            self.default_log_directory.clone(),
        )
    }

    pub fn preferences(&self) -> Preferences {
        self.state.lock().unwrap().config.preferences.clone()
    }

    pub fn set_preference(&self, change: PreferenceChange) -> Result<()> {
        if let PreferenceChange::FileOfferTimeoutSecs(seconds) = change {
            ensure!(
                FILE_OFFER_TIMEOUTS.contains(&seconds),
                "Unsupported file request timeout: {seconds}"
            );
        }
        if let PreferenceChange::Zoom(zoom) = change {
            ensure!(
                ZOOM_LEVELS.contains(&zoom),
                "Unsupported zoom level: {zoom}"
            );
        }
        let clipboard_changed = matches!(change, PreferenceChange::Clipboard(_));
        self.modify(|config| match change {
            PreferenceChange::Language(language) => config.preferences.language = language,
            PreferenceChange::Theme(theme) => config.preferences.theme = theme,
            PreferenceChange::Font(font) => config.preferences.font = font,
            PreferenceChange::Zoom(zoom) => config.preferences.zoom = zoom,
            PreferenceChange::SilentStart(silent) => config.preferences.silent_start = silent,
            PreferenceChange::Clipboard(enabled) => config.preferences.clipboard = enabled,
            PreferenceChange::KeepSendDraft(enabled) => config.preferences.keep_send_draft = enabled,
            PreferenceChange::FileOfferTimeoutSecs(seconds) => config.preferences.file_offer_timeout_secs = seconds,
            PreferenceChange::AutoSaveReceived(enabled) => config.preferences.auto_save_received = enabled,
        })?;
        if clipboard_changed {
            let state = self.state.lock().unwrap();
            self.sharing.set_clipboard(state.config.preferences.clipboard);
        }
        Ok(())
    }

    fn input_helper_endpoint(&self) -> Option<SocketAddrV4> {
        #[cfg(test)]
        if let Some(address) = *self.input_helper_test_address.lock().unwrap() {
            return Some(address);
        }
        crate::elevated::endpoint()
    }

    pub fn on_file_offer(&self, handler: impl Fn(bool) + Send + Sync + 'static) {
        self.sharing.on_offer(Arc::new(handler));
    }

    pub fn offer_files(&self, paths: Vec<PathBuf>) -> Result<()> {
        self.offer_named_files(paths.into_iter().map(OutgoingFile::new).collect::<Result<_>>()?)
    }

    pub fn offer_named_files(&self, files: Vec<OutgoingFile>) -> Result<()> {
        self.offer_named_files_with_id(files).map(|_| ())
    }

    pub fn offer_named_files_with_id(&self, files: Vec<OutgoingFile>) -> Result<TransferId> {
        self.sharing
            .link()?
            .offer(files, self.preferences().file_offer_timeout_secs)
    }

    pub fn retry_file_transfer(&self, id: TransferId) -> Result<()> {
        self.sharing.link()?.retry(id, self.preferences().file_offer_timeout_secs)
    }

    fn auto_receive(self: &Arc<Self>) -> AutoReceive {
        let app = Arc::downgrade(self);
        Box::new(move || {
            let app = app.upgrade()?;
            let selected = {
                let state = app.state.lock().unwrap();
                if !state.config.preferences.auto_save_received {
                    return None;
                }
                state.config.receive_directory.clone()
            };
            tokio::task::block_in_place(|| app.resolve_receive_destination(selected).ok())
        })
    }

    pub fn set_receive_directory(&self, directory: Option<PathBuf>) -> Result<()> {
        if let Some(path) = &directory {
            validate_receive_directory(path)?;
        }
        self.modify(|config| config.receive_directory = directory)
    }

    pub fn receive_directory(&self) -> Result<PathBuf> {
        match self.state.lock().unwrap().config.receive_directory.clone() {
            Some(directory) => Ok(directory),
            None => self.sharing.default_directory(),
        }
    }

    fn resolve_receive_destination(&self, selected: Option<PathBuf>) -> Result<ReceiveDestination> {
        Ok(match selected {
            Some(path) => {
                validate_receive_directory(&path)?;
                ReceiveDestination { path, create_missing: false }
            }
            None => ReceiveDestination {
                path: self.sharing.default_directory()?,
                create_missing: true,
            },
        })
    }

    pub fn decide_file_transfer(&self, id: TransferId, accepted: bool) -> Result<()> {
        self.decide_file_transfer_to(id, accepted, None)
    }

    pub fn decide_file_transfer_to(
        &self,
        id: TransferId,
        accepted: bool,
        directory_override: Option<PathBuf>,
    ) -> Result<()> {
        let link = self.sharing.link()?;
        let directory = if accepted {
            let selected = directory_override
                .or_else(|| self.state.lock().unwrap().config.receive_directory.clone());
            Some(self.resolve_receive_destination(selected)?)
        } else {
            None
        };
        link.decide(id, directory)
    }

    pub fn cancel_file_transfer(&self, id: TransferId) -> Result<()> {
        self.sharing.link()?.cancel(id)
    }

    pub fn set_logging(&self, settings: LogSettings) -> Result<()> {
        let directory = settings
            .directory
            .as_deref()
            .unwrap_or(&self.default_log_directory);
        let store = LogStore::open(directory, settings.level)?;
        let mut state = self.state.lock().unwrap();
        let mut config = state.config.clone();
        config.logging = settings;
        self.save(&config)?;
        state.config = config;
        state.logs = store;
        state.logs.record(LogLevel::Info, "已更新日志设置");
        Ok(())
    }

    pub fn set_peer_alias(&self, alias: String) -> Result<()> {
        let alias = alias.trim();
        ensure!(
            alias.chars().count() <= 32 && !alias.chars().any(char::is_control),
            "备注名称最多填写 32 个字符"
        );
        let mut state = self.state.lock().unwrap();
        ensure!(state.config.peer.is_some(), "设备配对后可以设置备注");
        let mut config = state.config.clone();
        config.peer_alias = (!alias.is_empty()).then(|| alias.to_owned());
        self.save(&config)?;
        state.config = config;
        Ok(())
    }

    pub fn set_shortcuts(&self, shortcuts: Shortcuts) -> Result<()> {
        ensure!(shortcuts.valid(), "请选择两个不同的功能键");
        ensure!(self.config().role == Role::Host, "请在主机上修改快捷键");
        self.modify(|config| config.shortcuts = shortcuts)?;
        self.router.lock().unwrap().set_shortcuts(shortcuts);
        self.log("已更新键鼠快捷键");
        Ok(())
    }

    pub fn command_failure(&self, message: &str, error: impl std::fmt::Display) -> String {
        self.state
            .lock()
            .unwrap()
            .logs
            .record(LogLevel::Error, format!("{message}：{error}"));
        message.to_owned()
    }

    fn log(&self, message: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .logs
            .record(LogLevel::Info, message);
    }

    pub fn set_role(&self, role: Role) -> Result<()> {
        if self.config().role == role {
            return Ok(());
        }
        self.modify(|config| config.role = role)?;
        let mut state = self.state.lock().unwrap();
        state.address = None;
        state.listener_stopped = false;
        state.peer_unreachable_since = None;
        state.status.listening = false;
        state.pairing_until = None;
        state.pending = None;
        state.logs.record(
            LogLevel::Info,
            match role {
                Role::Host => "已切换到主机",
                Role::Peer => "已切换到副机",
                Role::Unset => "已取消本机角色",
            },
        );
        drop(state);
        self.restart();
        Ok(())
    }

    pub fn allow_pairing(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.config.role == Role::Peer && state.config.peer.is_none(),
            "请先选择副机角色并清除已有配对"
        );
        ensure!(!state.listener_stopped && state.status.listening, "副机未在监听");
        state.pairing_until = Some(Instant::now() + Duration::from_secs(90));
        state
            .logs
            .record(LogLevel::Info, "已开启配对，等待主机连接");
        Ok(())
    }

    pub async fn discover(&self) -> Result<Vec<Device>> {
        let config = self.config();
        config.network.discover(config.interface).await
    }

    pub fn set_network(&self, address: Option<Ipv4Addr>, settings: NetworkSettings) -> Result<()> {
        ensure!(
            address.is_none_or(network::private),
            "请输入本机的局域网 IPv4 地址"
        );
        ensure!(settings.valid(), "端口或搜索超时超出范围，或两个 TCP 端口相同");
        let mut state = self.state.lock().unwrap();
        let old = state.config.network;
        let interface_changed = state.config.interface != address;
        if old == settings && !interface_changed {
            return Ok(());
        }
        let mut config = state.config.clone();
        config.interface = address;
        config.network = settings;
        self.save(&config)?;
        state.config = config;
        state.logs.record(LogLevel::Info, "已更新网络设置");
        if interface_changed
            || (old.control_port, old.audio_port, old.discovery_port)
                != (settings.control_port, settings.audio_port, settings.discovery_port)
        {
            state.pairing_until = None;
            state.pending = None;
            state.status.listening = false;
            self.restart();
        }
        Ok(())
    }

    pub fn set_listener(&self, enabled: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(state.config.role == Role::Peer, "请先选择副机角色");
        if !enabled && state.listener_stopped {
            return Ok(());
        }
        state.listener_stopped = !enabled;
        state.pairing_until = None;
        state.pending = None;
        state.status.listening = false;
        self.restart();
        Ok(())
    }

    pub fn connect_to(&self, address: Ipv4Addr) -> Result<()> {
        ensure!(network::private(address), "请输入副机的局域网 IPv4 地址");
        let mut state = self.state.lock().unwrap();
        ensure!(state.config.role == Role::Host, "请先选择主机角色");
        state.address = Some(address);
        state.connection_paused = false;
        state.pending = None;
        state.logs.record(LogLevel::Info, "已发起连接请求");
        drop(state);
        self.restart();
        Ok(())
    }

    pub fn confirm(&self, accepted: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let pending = state
            .pending
            .as_mut()
            .ok_or_else(|| anyhow!("配对请求已经结束"))?;
        let decision = pending
            .decision
            .take()
            .ok_or_else(|| anyhow!("已经确认，正在等待对方"))?;
        decision
            .send(accepted)
            .map_err(|_| anyhow!("配对请求已经结束"))?;
        pending.prompt.confirmed = accepted;
        Ok(())
    }

    fn clear_pairing(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let mut config = state.config.clone();
        config.peer = None;
        config.peer_alias = None;
        config.offset = None;
        self.save(&config)?;
        state.config = config;
        state.address = None;
        state.pending = None;
        state.pairing_until = None;
        state.connection_paused = false;
        state.peer_unreachable_since = None;
        state.status.error = None;
        state.logs.record(LogLevel::Info, "已解除设备配对");
        Ok(())
    }

    async fn end_session(&self, forget: bool) -> Result<()> {
        self.router.lock().unwrap().stop();
        let sender = self.state.lock().unwrap().session.clone();
        let Some(sender) = sender else { return Ok(()) };
        let (completed, result) = oneshot::channel();
        timeout(Duration::from_millis(1400), async {
            sender
                .send(EndSession { forget, completed })
                .await
                .map_err(|_| anyhow!("会话已经结束"))?;
            result.await.map_err(|_| anyhow!("会话已经结束"))?
        })
        .await
        .map_err(|_| anyhow!("对方未确认断开请求"))?
    }

    pub async fn disconnect(&self) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            ensure!(state.config.role == Role::Host, "请在主机上断开连接");
            state.connection_paused = true;
            state.peer_unreachable_since = None;
        }
        let result = self.end_session(false).await;
        self.restart();
        self.log("已主动断开连接，自动重连已暂停");
        result
    }

    pub async fn forget(&self) -> Result<()> {
        // Save locally first. A failed save leaves the active pairing intact.
        self.clear_pairing()?;
        let result = self.end_session(true).await;
        self.restart();
        result
    }

    pub fn audio_devices(&self) -> Result<Vec<AudioDevice>> {
        self.platform.outputs()
    }

    pub fn set_audio(&self, volume: u32, muted: bool, output: Option<String>) -> Result<()> {
        ensure!(
            volume <= 100 && output.as_ref().is_none_or(|id| id.len() <= 1024),
            "音频设置无效"
        );
        self.modify(|config| {
            config.volume = volume;
            config.muted = muted;
            config.output = output;
        })?;
        self.playback.volume(volume, muted);
        Ok(())
    }

    pub fn set_offset(&self, offset: Option<Offset>) -> Result<()> {
        ensure!(
            offset.is_none_or(|p| p.x.abs_diff(0) <= 262_144 && p.y.abs_diff(0) <= 262_144),
            "显示器偏移超出范围"
        );
        self.modify(|config| config.offset = offset)
    }

    pub fn pause_input(&self, paused: bool) -> Result<()> {
        self.modify(|config| config.keyboard_paused = paused)?;
        if paused {
            let snapshot = self.snapshot();
            self.router.lock().unwrap().update(
                snapshot.local_desktop,
                snapshot.remote_desktop,
                snapshot.config.offset,
                false,
            );
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        self.router.lock().unwrap().stop();
        self.state.lock().unwrap().running = false;
        self.restart();
        let (finished, wake) = &self.finished;
        let _result = wake.wait_timeout_while(
            finished.lock().unwrap(),
            Duration::from_millis(500),
            |done| !*done,
        );
    }

    fn status(&self, update: impl FnOnce(&mut Snapshot)) {
        let mut state = self.state.lock().unwrap();
        let (connected, listening) = (state.status.connected, state.status.listening);
        let audio = state.status.audio;
        update(&mut state.status);
        if state.status.connected != connected {
            state.logs.record(
                LogLevel::Info,
                if connected {
                    "设备连接已断开"
                } else {
                    "设备已连接"
                },
            );
        }
        if state.status.listening && !listening {
            state
                .logs
                .record(LogLevel::Info, "副机已开始监听局域网连接");
        }
        if state.status.audio != audio && state.status.audio == AudioStatus::Streaming {
            state.logs.record(LogLevel::Info, "音频流已连接");
        }
    }

    fn error(&self, problem: Problem, error: impl std::fmt::Display) {
        let mut state = self.state.lock().unwrap();
        state.logs.record(LogLevel::Warn, error.to_string());
        if state.status.error != Some(problem) {
            state.status.error_revision = state.status.error_revision.wrapping_add(1);
        }
        state.status.error = Some(problem);
    }

    fn audio_failure(&self, error: impl std::fmt::Display) {
        let mut state = self.state.lock().unwrap();
        if state.status.audio != AudioStatus::Retrying {
            state
                .logs
                .record(LogLevel::Warn, "音频共享暂时中断，正在重试");
        }
        state
            .logs
            .record(LogLevel::Debug, format!("音频连接异常：{error}"));
        state.status.audio = AudioStatus::Retrying;
    }

    fn save_peer(&self, peer: Device) -> Result<()> {
        self.modify(|config| config.peer = Some(peer))?;
        let mut state = self.state.lock().unwrap();
        state.address = None;
        state.pairing_until = None;
        Ok(())
    }
}

async fn supervise(app: Arc<App>, mut changes: watch::Receiver<u64>) {
    loop {
        let (config, listener_stopped) = {
            let mut state = app.state.lock().unwrap();
            if !state.running {
                break;
            }
            state.status = Snapshot {
                local_desktop: app.platform.desktop(),
                ..Snapshot::default()
            };
            (state.config.clone(), state.listener_stopped)
        };
        tokio::select! {
            biased;
            _ = changes.changed() => {}
            _ = run(&app, config, listener_stopped) => {
                let _ = changes.changed().await;
            }
        }
        app.router.lock().unwrap().stop();
        app.playback.clear();
        app.status(|status| status.connected = false);
    }
    app.status(|status| {
        status.connected = false;
        status.listening = false;
        status.audio = AudioStatus::Idle;
    });
    let (finished, wake) = &app.finished;
    *finished.lock().unwrap() = true;
    wake.notify_all();
}

async fn run(app: &Arc<App>, config: Config, listener_stopped: bool) {
    match config.role {
        Role::Unset => {}
        Role::Host => host(app).await,
        Role::Peer if listener_stopped => {}
        Role::Peer => loop {
            match peer(app).await {
                Ok(()) => return,
                Err(error) => {
                    app.status(|status| {
                        status.listening = false;
                        status.connected = false;
                        status.audio = AudioStatus::Idle;
                    });
                    app.error(Problem::Listening, error);
                }
            }
            sleep(Duration::from_secs(2)).await;
        },
    }
}

struct ClearPrompt<'a>(&'a App);
impl Drop for ClearPrompt<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().pending = None;
    }
}

async fn pairing(app: &App, stream: SecureStream, address: Ipv4Addr) -> Result<()> {
    let SecureStream {
        io,
        fingerprint,
        comparison,
        ..
    } = stream;
    ensure!(fingerprint != app.identity.fingerprint, "不能与本机配对");
    let (read, mut write) = split(io);
    let mut read = Receiver::new(read);
    network::send(
        &mut write,
        &Packet::Identify {
            name: app.name.clone(),
        },
    )
    .await?;
    let Packet::Identify { name } = read.timed().await? else {
        bail!("配对消息顺序有误")
    };
    ensure!(!name.is_empty() && name.len() <= 96, "设备名无效");
    let (sender, decision) = oneshot::channel();
    let code = hex::encode_upper(&comparison[..8]);
    let code = code
        .as_bytes()
        .chunks(4)
        .map(|part| std::str::from_utf8(part).unwrap())
        .collect::<Vec<_>>()
        .join(" ");
    app.state.lock().unwrap().pending = Some(PendingPairing {
        prompt: Pairing {
            name: name.clone(),
            code,
            fingerprint: display(&fingerprint),
            confirmed: false,
        },
        decision: Some(sender),
    });
    let _cleanup = ClearPrompt(app);

    timeout(Duration::from_secs(90), async {
        tokio::try_join!(
            async {
                let accepted = decision.await.unwrap_or(false);
                network::send(&mut write, &Packet::Confirm { accepted }).await?;
                ensure!(accepted, "本机取消了配对");
                Ok::<_, anyhow::Error>(())
            },
            async {
                ensure!(
                    matches!(read.packet().await?, Packet::Confirm { accepted: true }),
                    "对方取消了配对"
                );
                Ok::<_, anyhow::Error>(())
            },
        )?;

        app.save_peer(Device {
            address,
            name,
            fingerprint,
        })
    })
    .await??;
    app.log("双端已确认设备配对");
    app.status(|status| status.error = None);
    Ok(())
}

async fn host(app: &Arc<App>) {
    let mut retries = 0u32;
    loop {
        let (address, pin, interface, settings) = {
            let state = app.state.lock().unwrap();
            (
                (!state.connection_paused)
                    .then(|| {
                        state
                            .address
                            .or(state.config.peer.as_ref().map(|peer| peer.address))
                    })
                    .flatten(),
                state.config.peer.as_ref().map(|peer| peer.fingerprint),
                state.config.interface,
                state.config.network,
            )
        };
        app.status(|status| status.local_desktop = app.platform.desktop());
        let Some(mut address) = address else {
            sleep(Duration::from_millis(600)).await;
            continue;
        };
        if retries > 0 && retries.is_multiple_of(3) {
            if let Some(pin) = pin {
                if let Ok(devices) = settings.discover(interface).await {
                    if let Some(device) =
                        devices.into_iter().find(|device| device.fingerprint == pin)
                    {
                        address = device.address;
                    }
                }
            }
        }
        let control_port = settings.control_port;
        app.state.lock().unwrap().logs.record(
            LogLevel::Debug,
            format!("TCP 连接尝试：{address}:{control_port}"),
        );
        let mut problem = Problem::Connection;
        let mut authenticated = false;
        let result = async {
            let stream = network::connect(
                SocketAddrV4::new(address, control_port),
                &app.identity,
                pin,
                interface,
            )
            .await?;
            problem = Problem::Pairing;
            if pin.is_none() {
                return pairing(app, stream, address).await;
            }
            authenticated = true;
            app.state.lock().unwrap().peer_unreachable_since = None;
            if let Some(mut peer) = app.config().peer.filter(|device| device.address != address) {
                peer.address = address;
                app.save_peer(peer)?;
            }
            host_session(app, stream, SocketAddrV4::new(address, settings.audio_port)).await
        }
        .await;
        let had_session = app.state.lock().unwrap().status.connected;
        if had_session {
            retries = 0;
        }
        app.router.lock().unwrap().stop();
        app.playback.clear();
        app.status(|status| {
            status.connected = false;
            status.audio = AudioStatus::Idle;
            if status.error == Some(Problem::Input) {
                status.error = None;
            }
        });
        if let Err(error) = result {
            retries = retries.saturating_add(1);
            if pin.is_some() {
                let mut state = app.state.lock().unwrap();
                if (!authenticated || had_session)
                    && state.config.role == Role::Host
                    && !state.connection_paused
                    && state.config.peer.as_ref().is_some_and(|peer| Some(peer.fingerprint) == pin)
                {
                    state.peer_unreachable_since.get_or_insert_with(Instant::now);
                }
                if retries == 1 {
                    state.logs.record(LogLevel::Warn, "副机连接中断，正在自动重连");
                }
                state.logs.record(
                    LogLevel::Debug,
                    format!("自动重连第 {retries} 次失败：{error:#}"),
                );
            } else {
                app.error(problem, error);
            }
            if pin.is_none() {
                app.state.lock().unwrap().address = None;
            }
        } else {
            retries = 0;
        }
        sleep(retry_delay(retries)).await;
    }
}

fn retry_delay(retries: u32) -> Duration {
    Duration::from_secs((1u64 << retries.saturating_sub(1).min(4)).min(15))
}

struct SessionRegistration<'a> {
    app: &'a App,
    sender: mpsc::Sender<EndSession>,
}

impl<'a> SessionRegistration<'a> {
    fn open(app: &'a App) -> (Self, mpsc::Receiver<EndSession>) {
        let (sender, receiver) = mpsc::channel(1);
        app.state.lock().unwrap().session = Some(sender.clone());
        (Self { app, sender }, receiver)
    }
}

impl Drop for SessionRegistration<'_> {
    fn drop(&mut self) {
        let mut state = self.app.state.lock().unwrap();
        if state
            .session
            .as_ref()
            .is_some_and(|sender| sender.same_channel(&self.sender))
        {
            state.session = None;
        }
    }
}

async fn close_control<W, R>(
    app: &App,
    write: &mut W,
    read: &mut Receiver<R>,
    forget: bool,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    network::send(write, &Packet::Disconnect { forget }).await?;
    timeout(Duration::from_millis(800), async {
        loop {
            match read.packet().await? {
                Packet::Disconnected => return Ok(()),
                Packet::Ping => network::send(write, &Packet::Pong).await?,
                Packet::Disconnect {
                    forget: remote_forget,
                } => {
                    if remote_forget {
                        app.clear_pairing()?;
                    }
                    network::send(write, &Packet::Disconnected).await?;
                    return Ok(());
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| anyhow!("对方未确认断开请求"))?
}

fn tick(period: Duration) -> tokio::time::Interval {
    let mut ticks = interval(period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticks
}

async fn host_session(
    app: &Arc<App>,
    stream: SecureStream,
    audio_address: SocketAddrV4,
) -> Result<()> {
    let pin = stream.fingerprint;
    let (read, mut write) = split(stream.io);
    let mut read = Receiver::new(read);
    network::send(&mut write, &Packet::HostReady { sharing: true, elevated_input: true }).await?;
    let Packet::PeerReady {
        sharing,
        token,
        mut desktop,
        mut interactive,
        mut generation,
        mut input_challenge,
    } = read.timed().await?
    else {
        bail!("副机未就绪");
    };
    ensure!(desktop.valid(), "副机布局数据无效");
    let (_session, mut ending) = SessionRegistration::open(app);
    let (outbound, mut inputs) = mpsc::channel(256);
    app.router.lock().unwrap().start(outbound);
    app.status(|status| {
        status.connected = true;
        status.error = None;
        status.remote_desktop = desktop.clone();
        status.input_unavailable = !interactive;
        status.elevated_input = input_challenge.is_some();
        status.sharing_supported = sharing;
    });
    use std::sync::atomic::{AtomicU32, Ordering};

    let router = app.router.clone();
    let focus_generation = Arc::new(AtomicU32::new(generation));
    let focus_generation_for_hook = focus_generation.clone();
    let focus_trace = app.input_trace.clone();
    let hook = match app.platform.hook(Arc::new(move |input| {
        let mut router = router.lock().unwrap();
        let was_remote = router.remote();
        let handled = router.event(input);
        let remote = router.remote();
        if remote != was_remote {
            focus_trace.record(Some(focus_generation_for_hook.load(Ordering::Relaxed)), "host_focus", "changed", None, || serde_json::json!({"remote_focus": remote}));
        }
        handled
    }))
    {
        Ok(guard) => Some(guard),
        Err(error) => {
            app.error(Problem::Input, format!("键鼠捕获初始化失败：{error}"));
            None
        }
    };
    let mut deferred = None;
    let mut sequence = 0u64;
    let mut last_router_state = None;
    let mut audio = Box::pin(host_audio(app, audio_address, pin, token));
    // Poll sharing on its own task so its file or clipboard I/O cannot stall control.
    let _sharing_task = if sharing {
        let app = app.clone();
        let task = tokio::spawn(async move { host_sharing(&app, audio_address, pin, token).await });
        Some(AbortOnDrop(task))
    } else {
        None
    };
    let mut heartbeat = tick(HEARTBEAT);
    let mut activity = Instant::now();
    loop {
        tokio::select! {
            biased;
            Some(command) = ending.recv() => {
                app.router.lock().unwrap().stop();
                let result = close_control(app, &mut write, &mut read, command.forget).await;
                drop(audio);
                app.playback.clear();
                let _ = command.completed.send(result);
                return Ok(());
            }
            message = read.packet() => {
                match message? {
                    Packet::Disconnect { forget } => {
                        app.router.lock().unwrap().stop();
                        drop(audio);
                        app.playback.clear();
                        if forget { app.clear_pairing()?; }
                        else { app.state.lock().unwrap().connection_paused = true; }
                        network::send(&mut write, &Packet::Disconnected).await?;
                        return Ok(());
                    }
                    Packet::Pong => {}
                    Packet::Desktop { desktop: updated, interactive: ready, generation: next, input_challenge: next_challenge } if updated.valid() => {
                        if generation != next || input_challenge != next_challenge {
                            let local = app.platform.desktop();
                            let config = app.config();
                            let can_keep_focus = input_challenge != next_challenge
                                && interactive && ready && hook.is_some()
                                && !config.keyboard_paused && app.platform.interactive();
                            let cursor = {
                                let mut router = app.router.lock().unwrap();
                                let cursor = router.switch_execution_route(local, updated.clone(), config.offset, can_keep_focus);
                                // Drain under the router lock so no new-route input is lost.
                                deferred = None;
                                while inputs.try_recv().is_ok() {}
                                generation = next;
                                focus_generation.store(generation, Ordering::Relaxed);
                                cursor
                            };
                            input_challenge = next_challenge;
                            let retained = cursor.is_some();
                            app.input_trace.record(Some(generation), "host_router", if retained { "transition_preserved" } else { "transition_closed" }, None, || serde_json::json!({
                                "router_open": retained, "challenge_present": input_challenge.is_some(),
                                "peer_interactive": ready, "hook_available": hook.is_some(),
                                "paused": config.keyboard_paused, "remote_focus": retained,
                            }));
                            last_router_state = None;
                            let packet = routed_input(&app.identity, input_challenge, Input::Release, generation, &mut sequence)?;
                            network::send(&mut write, &packet).await?;
                            if let Some(cursor) = cursor {
                                let packet = routed_input(&app.identity, input_challenge, cursor, generation, &mut sequence)?;
                                network::send(&mut write, &packet).await?;
                            }
                        }
                        desktop = updated;
                        interactive = ready;
                        app.status(|status| {
                            status.remote_desktop = desktop.clone();
                            status.input_unavailable = !interactive;
                            status.elevated_input = input_challenge.is_some();
                        });
                    }
                    _ => bail!("收到无效的副机控制消息"),
                }
                activity = Instant::now();
            }
            _ = heartbeat.tick() => {
                ensure!(activity.elapsed() < DEADLINE, "副机连接超时");
                let local = app.platform.desktop();
                let config = app.config();
                let enabled = hook.is_some() && interactive && app.platform.interactive() && !config.keyboard_paused;
                let remote_focus = {
                    let mut router = app.router.lock().unwrap();
                    ensure!(!router.failed(), "输入队列中断，正在重新连接");
                    router.update(local.clone(), desktop.clone(), config.offset, enabled);
                    router.remote()
                };
                let state = (generation, input_challenge.is_some(), interactive, enabled, config.keyboard_paused, remote_focus);
                if last_router_state != Some(state) {
                    last_router_state = Some(state);
                    app.input_trace.record(Some(generation), "host_router", if enabled { "open" } else { "closed" }, None, || serde_json::json!({
                        "router_open": enabled, "challenge_present": input_challenge.is_some(),
                        "peer_interactive": interactive, "hook_available": hook.is_some(),
                        "paused": config.keyboard_paused, "remote_focus": remote_focus,
                        "input_route": if input_challenge.is_some() { "helper" } else { "local" },
                    }));
                }
                app.status(|status| status.local_desktop = local);
                network::send(&mut write, &Packet::Ping).await?;
            }
            _ = &mut audio => bail!("音频会话意外结束"),
            input = next_input(&mut inputs, &mut deferred) => {
                let Some(input) = input else { bail!("键鼠会话已关闭"); };
                let event = match input {
                    Outbound::Send(event) => event,
                    Outbound::Home(point) => {
                        if let Some(point) = point { let _ = app.platform.place(point); }
                        Input::Release
                    }
                };
                let packet = routed_input(&app.identity, input_challenge, event, generation, &mut sequence)?;
                network::send(&mut write, &packet).await?;
            }
        }
    }
}

fn routed_input(
    identity: &Identity,
    challenge: Option<Challenge>,
    event: Input,
    generation: u32,
    sequence: &mut u64,
) -> Result<Packet> {
    if let Some(challenge) = challenge {
        *sequence = sequence.checked_add(1).ok_or_else(|| anyhow!("Input sequence exhausted"))?;
        let input = SignedInput::sign(identity, challenge, event, generation, *sequence)?;
        return Ok(Packet::ProtectedInput { input });
    }
    Ok(Packet::Input { event, generation })
}

async fn next_input(
    inputs: &mut mpsc::Receiver<Outbound>,
    deferred: &mut Option<Outbound>,
) -> Option<Outbound> {
    let first = match deferred.take() {
        Some(input) => input,
        None => inputs.recv().await?,
    };
    let mut newest = first;
    if matches!(newest, Outbound::Send(Input::Cursor { .. })) {
        for _ in 0..64 {
            match inputs.try_recv() {
                Ok(cursor @ Outbound::Send(Input::Cursor { .. })) => newest = cursor,
                Ok(other) => {
                    *deferred = Some(other);
                    break;
                }
                Err(_) => break,
            }
        }
    }
    Some(newest)
}

async fn host_audio(app: &App, address: SocketAddrV4, pin: Fingerprint, token: [u8; 16]) {
    loop {
        let attempt = async {
            let stream = network::connect(
                address,
                &app.identity,
                Some(pin),
                app.config().interface,
            )
            .await?;
            let (read, mut write) = split(stream.io);
            let mut read = Receiver::new(read);
            network::send(&mut write, &Packet::Audio { token }).await?;
            ensure!(
                matches!(read.timed().await?, Packet::AudioReady),
                "副机音频流未就绪"
            );
            app.status(|status| status.audio = AudioStatus::Streaming);
            let mut output = app.config().output;
            let mut player = app.platform.play(output.clone(), app.playback.clone())?;
            let mut settings = tick(HEARTBEAT);
            loop {
                tokio::select! {
                    _ = settings.tick() => {
                        let selected = app.config().output;
                        if selected != output {
                            app.playback.clear();
                            drop(player);
                            player = app.platform.play(selected.clone(), app.playback.clone())?;
                            output = selected;
                        }
                    }
                    frame = read.frame() => {
                        let frame = frame?;
                        ensure!(frame.len() == FRAME * 2, "收到不支持的音频帧");
                        let mut pcm = [0i16; FRAME];
                        for (sample, bytes) in pcm.iter_mut().zip(frame.chunks_exact(2)) {
                            *sample = i16::from_le_bytes([bytes[0], bytes[1]]);
                        }
                        app.playback.push(&pcm);
                    }
                }
            }
            #[allow(unreachable_code)]
            Ok::<_, anyhow::Error>(())
        }
        .await;
        app.playback.clear();
        if let Err(error) = attempt {
            app.audio_failure(error);
        }
        sleep(Duration::from_millis(600)).await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Active {
    sharing: bool,
    token: [u8; 16],
    pin: Fingerprint,
}

struct CloseActive(watch::Sender<Option<Active>>);
impl Drop for CloseActive {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

async fn peer(app: &Arc<App>) -> Result<()> {
    let config = app.config();
    let ip = config
        .interface
        .or_else(network::lan_address)
        .ok_or_else(|| anyhow!("未检测到本机局域网 IPv4 地址"))?;
    let control = TcpListener::bind((ip, config.network.control_port)).await?;
    let audio = TcpListener::bind((ip, config.network.audio_port)).await?;
    let discovery = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, config.network.discovery_port)).await;
    let (active, sessions) = watch::channel(None);
    app.status(|status| {
        status.listening = true;
        status.error = None;
        status.local_desktop = app.platform.desktop();
    });
    let discovery = async {
        match discovery {
            Ok(socket) => {
                if let Err(error) =
                    network::respond(socket, ip, app.name.clone(), app.identity.fingerprint).await
                {
                    app.error(Problem::Discovery, format!("局域网发现不可用：{error}"));
                }
            }
            Err(error) => app.error(Problem::Discovery, format!("局域网发现不可用：{error}")),
        }
        std::future::pending::<()>().await;
    };
    let address_changes = async {
        let mut check = tick(Duration::from_secs(1));
        loop {
            check.tick().await;
            if app.config().interface.or_else(network::lan_address) != Some(ip) {
                return Err(anyhow!("局域网地址已变化，正在重新监听"));
            }
        }
    };
    tokio::select! {
        result = peer_controls(app, &control, active) => result,
        result = peer_aux_listener(app, &audio, sessions) => result,
        result = address_changes => result,
        _ = discovery => Ok(()),
    }
}

async fn peer_controls(
    app: &App,
    listener: &TcpListener,
    active: watch::Sender<Option<Active>>,
) -> Result<()> {
    loop {
        let (socket, address) = listener.accept().await?;
        let SocketAddr::V4(address) = address else {
            continue;
        };
        if !network::private(*address.ip()) {
            continue;
        }
        let pin = {
            let state = app.state.lock().unwrap();
            let pin = state.config.peer.as_ref().map(|device| device.fingerprint);
            if pin.is_none()
                && state
                    .pairing_until
                    .is_none_or(|deadline| deadline <= Instant::now())
            {
                continue;
            }
            pin
        };
        let secure = network::accept(socket, &app.identity, pin).await;
        let Ok(secure) = secure else { continue };
        if pin.is_none() {
            if let Err(error) = pairing(app, secure, *address.ip()).await {
                app.error(Problem::Pairing, error);
            }
            continue;
        }
        let _active = CloseActive(active.clone());
        if let Err(error) = peer_session(app, secure, &active).await {
            app.state.lock().unwrap().logs.record(LogLevel::Warn, error.to_string());
        }
        app.status(|status| {
            status.connected = false;
            status.audio = AudioStatus::Idle;
            if status.error == Some(Problem::Input) {
                status.error = None;
            }
        });
    }
}

async fn peer_session(
    app: &App,
    secure: SecureStream,
    active: &watch::Sender<Option<Active>>,
) -> Result<()> {
    let (read, mut write) = split(secure.io);
    let mut read = Receiver::new(read);
    let Packet::HostReady { sharing, elevated_input } = read.timed().await? else {
        bail!("主机尚未就绪");
    };
    let token = network::nonce()?;
    let mut desktop = app.platform.desktop();
    let mut interactive = app.platform.input_ready();
    let mut generation = 0u32;
    let mut input_challenge = None;
    let mut helper = None::<InputHelper>;
    let mut helper_retry = Instant::now();
    active.send_replace(Some(Active {
        sharing,
        token,
        pin: secure.fingerprint,
    }));
    network::send(
        &mut write,
        &Packet::PeerReady {
            sharing: true,
            token,
            desktop: desktop.clone(),
            interactive,
            generation,
            input_challenge,
        },
    )
    .await?;
    let (_session, mut ending) = SessionRegistration::open(app);
    let trace = &app.input_trace;
    let mut injection = Injection::new(app.platform.clone(), desktop.clone(), trace.clone());
    injection.set_generation(generation);
    let mut last_route = None;
    let mut last_helper = None;
    let mut last_installation = None;
    let mut write_sampled_generation = None;
    let mut last_rejected_route = None;
    let mut heartbeat = tick(HEARTBEAT);
    let mut activity = Instant::now();
    app.status(|status| {
        status.connected = true;
        status.error = None;
        status.local_desktop = desktop.clone();
        status.input_unavailable = !interactive;
        status.elevated_input = false;
        status.sharing_supported = sharing;
    });
    loop {
        tokio::select! {
            biased;
            Some(command) = ending.recv() => {
                let _ = injection.release("local_disconnect");
                active.send_replace(None);
                let result = close_control(app, &mut write, &mut read, command.forget).await;
                let _ = command.completed.send(result);
                return Ok(());
            }
            event = async {
                match helper.as_mut() {
                    Some(connection) => connection.probe_event().await,
                    None => std::future::pending().await,
                }
            } => {
                let failure = match event {
                    Ok(ProbeEvent::Slow) => {
                        trace.record(Some(generation), "helper_probe", "slow", None, || serde_json::json!({}));
                        continue;
                    }
                    Ok(ProbeEvent::Reply { interactive, elapsed, was_slow }) => {
                        let state = if interactive { HelperState::Ready } else { HelperState::NotInteractive };
                        if last_helper != Some(state) || was_slow {
                            trace.record(Some(generation), "helper_probe", if interactive { "ready" } else { "not_interactive" }, None, || serde_json::json!({
                                "helper_state": state, "helper_interactive": interactive,
                                "elapsed_ms": elapsed.as_millis(), "was_slow": was_slow,
                            }));
                        }
                        if last_helper == Some(state) {
                            continue;
                        }
                        last_helper = Some(state);
                        None
                    }
                    Ok(ProbeEvent::TimedOut) => Some("timeout"),
                    Err(error) => Some(ipc_error(&error)),
                };
                if let Some(reason) = failure {
                    trace.record(Some(generation), "helper_probe", reason, None, || serde_json::json!({"helper_state": HelperState::Disconnected}));
                    last_helper = Some(HelperState::Disconnected);
                    helper = None;
                }
            }
            _ = heartbeat.tick() => {
                ensure!(activity.elapsed() < DEADLINE, "主机连接超时");
                if elevated_input && helper.is_none() && Instant::now() >= helper_retry {
                    helper_retry = Instant::now() + Duration::from_secs(1);
                    let address = app.input_helper_endpoint();
                    let installed = address.is_some();
                    if last_installation != Some(installed) {
                        last_installation = Some(installed);
                        let state = if installed { HelperState::Installed } else { HelperState::NotInstalled };
                        trace.record(Some(generation), "helper_installation", "observed", None, || serde_json::json!({"helper_state": state}));
                    }
                    if let Some(address) = address {
                        trace.record(Some(generation), "helper_connection", "attempt", None, || serde_json::json!({"helper_state": HelperState::Connecting}));
                        match InputHelper::open(address, &secure.public_key).await {
                            Ok(connection) => {
                                trace.record(Some(generation), "helper_connection", "handshake_ok", None, || serde_json::json!({"helper_state": HelperState::Connected}));
                                helper = Some(connection);
                            }
                            Err(error) => {
                                trace.record(Some(generation), "helper_connection", ipc_error(&error), None, || serde_json::json!({"helper_state": HelperState::Disconnected}));
                            }
                        }
                    }
                }
                if let Some(connection) = helper.as_mut() {
                    if let Err(error) = connection.start_probe().await {
                        trace.record(Some(generation), "helper_probe_write", ipc_error(&error), None, || serde_json::json!({"helper_state": HelperState::Disconnected}));
                        last_helper = Some(HelperState::Disconnected);
                        helper = None;
                    }
                }
            }
            packet = read.packet() => {
                activity = Instant::now();
                match packet? {
                    Packet::Disconnect { forget } => {
                        let _ = injection.release("remote_disconnect");
                        active.send_replace(None);
                        if forget { app.clear_pairing()?; }
                        network::send(&mut write, &Packet::Disconnected).await?;
                        return Ok(());
                    }
                    Packet::Ping => network::send(&mut write, &Packet::Pong).await?,
                    Packet::Input { event: Input::Release, .. } => {
                        let _ = injection.release("received_local_release");
                    }
                    Packet::ProtectedInput { input } if input_challenge.is_some() && input.generation == generation
                        && (interactive || input.event == Input::Release) => {
                        if let Some(connection) = &mut helper {
                            let sequence = input.sequence;
                            match connection.send(input).await {
                                Ok(()) if write_sampled_generation != Some(generation) => {
                                    write_sampled_generation = Some(generation);
                                    trace.record(Some(generation), "helper_ipc_write", "written", None, || serde_json::json!({"sequence": sequence}));
                                }
                                Ok(()) => {}
                                Err(error) => {
                                    trace.record(Some(generation), "helper_ipc_write", ipc_error(&error), None, || serde_json::json!({"sequence": sequence, "helper_state": HelperState::Disconnected}));
                                    last_helper = Some(HelperState::Disconnected);
                                    helper = None;
                                }
                            }
                        }
                    }
                    Packet::ProtectedInput { input } => {
                        let expected = generation;
                        let state = (expected, input.generation, interactive);
                        if last_rejected_route != Some(state) {
                            last_rejected_route = Some(state);
                            trace.record(Some(expected), "peer_generation", if expected != input.generation { "stale_generation" } else { "input_unavailable" }, None, || serde_json::json!({"received_generation": input.generation, "sequence": input.sequence}));
                        }
                    }
                    Packet::Input { event, generation: input_generation }
                        if input_challenge.is_none() && interactive && generation == input_generation => {
                        if let Err(error) = injection.handle(event) {
                            app.error(Problem::Input, format!("当前窗口无法接收键鼠：{error:#}"));
                            let _ = injection.release("local_execution_failed");
                            interactive = false;
                            generation = generation.wrapping_add(1);
                            injection.set_generation(generation);
                            app.status(|status| status.input_unavailable = true);
                            network::send(&mut write, &Packet::Desktop { desktop: desktop.clone(), interactive, generation, input_challenge }).await?;
                        }
                    }
                    Packet::Input { .. } => {}
                    _ => bail!("主机控制消息无效"),
                }
                // Only a failed write to the active helper requires rerouting here.
                if helper.is_some() || input_challenge.is_none() {
                    continue;
                }
            }
        }
        let (local_ready, local_probe) = observe(|| app.platform.input_ready());
        let helper_interactive = helper.as_ref().and_then(|connection| connection.interactive);
        let next_challenge = helper.as_ref().and_then(|connection| connection.interactive.map(|_| connection.challenge));
        let mut ready = helper_interactive.unwrap_or(local_ready);
        let current = app.platform.desktop();
        let ready_before_release = ready;
        let mut release_ok = None;
        if !interactive || !ready || current != desktop || input_challenge != next_challenge {
            let reason = if input_challenge != next_challenge {
                "execution_route_changed"
            } else if current != desktop {
                "desktop_layout_changed"
            } else {
                "input_not_ready"
            };
            let released = injection.release(reason).is_ok();
            release_ok = Some(released);
            ready = released && ready;
        }
        let route = PeerRoute {
            challenge_present: next_challenge.is_some(),
            helper_connected: helper.is_some(),
            helper_interactive,
            local_ready,
            ready_before_release,
            release_ok,
            local_held_count: injection.held_count(),
            interactive: ready,
            local_probe,
        };
        let route_changed = current != desktop || ready != interactive || input_challenge != next_challenge;
        let published_generation = if route_changed {
            generation.wrapping_add(1)
        } else {
            generation
        };
        if last_route != Some((published_generation, route)) {
            last_route = Some((published_generation, route));
            route.record(trace, published_generation);
        }
        if route_changed {
            input_challenge = next_challenge;
            generation = published_generation;
            desktop = current;
            interactive = ready;
            injection.update(desktop.clone());
            injection.set_generation(generation);
            app.status(|status| {
                status.local_desktop = desktop.clone();
                status.input_unavailable = !interactive;
                status.elevated_input = input_challenge.is_some();
                if interactive && status.error == Some(Problem::Input) {
                    status.error = None;
                }
            });
            network::send(&mut write, &Packet::Desktop { desktop: desktop.clone(), interactive, generation, input_challenge }).await?;
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn host_sharing(app: &Arc<App>, address: SocketAddrV4, pin: Fingerprint, token: [u8; 16]) {
    loop {
        let attempt = async {
            let stream = network::connect(address, &app.identity, Some(pin), app.config().interface).await?;
            let (read, mut write) = split(stream.io);
            let mut read = Receiver::new(read);
            network::send(&mut write, &Packet::Sharing { token }).await?;
            ensure!(matches!(read.timed().await?, Packet::SharingReady), "Sharing channel unavailable");
            let (start, files) = mpsc::channel(4);
            let (connection, outgoing) = app.sharing.open(true, pin, start, Some(app.auto_receive()));
            let link = connection.0.clone();
            let app_for_files = app.clone();
            let _transfers = AbortOnDrop(tokio::spawn(async move {
                host_files(&app_for_files, address, pin, token, &link, files).await;
            }));
            app.sharing.run(&connection.0, outgoing, &mut read, &mut write).await
        };
        let _ = attempt.await;
        sleep(Duration::from_secs(1)).await;
    }
}

async fn host_files(
    app: &App,
    address: SocketAddrV4,
    pin: Fingerprint,
    token: [u8; 16],
    link: &crate::sharing::Link,
    mut files: mpsc::Receiver<TransferId>,
) {
    while let Some(id) = files.recv().await {
        let result = async {
            let stream = network::connect(address, &app.identity, Some(pin), app.config().interface).await?;
            let (read, mut write) = split(stream.io);
            let mut read = Receiver::new(read);
            network::send(&mut write, &Packet::FileData { token, id }).await?;
            link.transfer(id, &mut read, &mut write).await
        }.await;
        if result.is_err() {
            link.fail(id);
        }
    }
}

async fn peer_aux_listener(
    app: &Arc<App>,
    listener: &TcpListener,
    sessions: watch::Receiver<Option<Active>>,
) -> Result<()> {
    let audio = Arc::new(tokio::sync::Semaphore::new(1));
    let sharing = Arc::new(tokio::sync::Semaphore::new(1));
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = tasks.join_next(), if !tasks.is_empty() => {}
            connection = listener.accept() => {
                let (socket, address) = connection?;
                if !matches!(address, SocketAddr::V4(from) if network::private(*from.ip()))
                    || tasks.len() >= 8
                {
                    continue;
                }
                let mut sessions = sessions.clone();
                let active = *sessions.borrow_and_update();
                let Some(active) = active else { continue };
                let app = app.clone();
                let audio = audio.clone();
                let sharing = sharing.clone();
                tasks.spawn(async move {
                    let run = async {
                        let stream = network::accept(socket, &app.identity, Some(active.pin)).await?;
                        let (read, mut write) = split(stream.io);
                        let mut read = Receiver::new(read);
                        match read.timed().await? {
                            Packet::Audio { token } if token == active.token => {
                                let _permit = audio.try_acquire()?;
                                if let Err(error) = peer_audio(&app, &mut read, &mut write).await {
                                    app.audio_failure(error);
                                }
                            }
                            Packet::Sharing { token } if active.sharing && token == active.token => {
                                let _permit = sharing.try_acquire()?;
                                let (start, _files) = mpsc::channel(1);
                                let (connection, outgoing) = app.sharing.open(false, active.pin, start, Some(app.auto_receive()));
                                network::send(&mut write, &Packet::SharingReady).await?;
                                app.sharing.run(&connection.0, outgoing, &mut read, &mut write).await?;
                            }
                            Packet::FileData { token, id } if active.sharing && token == active.token => {
                                let link = app.sharing.link()?;
                                if let Err(error) = link.transfer(id, &mut read, &mut write).await {
                                    link.fail(id);
                                    return Err(error);
                                }
                            }
                            _ => bail!("Invalid auxiliary channel or session"),
                        }
                        Ok::<_, anyhow::Error>(())
                    };
                    tokio::select! {
                        biased;
                        _ = sessions.changed() => {}
                        _ = run => {}
                    }
                });
            }
        }
    }
}

async fn peer_audio<R: tokio::io::AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(
    app: &App,
    read: &mut Receiver<R>,
    write: &mut W,
) -> Result<()> {
    let (sender, mut audio) = mpsc::channel(8);
    let mut samples = Vec::with_capacity(FRAME);
    let _capture = app.platform.capture(Box::new(move |pcm| {
        for &sample in pcm {
            samples.push(sample);
            if samples.len() == FRAME {
                let mut frame = Vec::with_capacity(FRAME * 2);
                for &sample in &samples {
                    frame.extend_from_slice(&sample.to_le_bytes());
                }
                let _ = sender.try_send(frame);
                samples.clear();
            }
        }
    }))?;
    network::send(write, &Packet::AudioReady).await?;
    app.status(|status| status.audio = AudioStatus::Streaming);
    loop {
        tokio::select! {
            unexpected = read.frame() => { unexpected?; bail!("音频连接收到无效消息"); }
            frame = audio.recv() => {
                let Some(frame) = frame else { bail!("系统音频采集已停止"); };
                network::send_frame(write, &frame).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use crate::{
        platform::{AudioGuard, AudioSink, Capture, Input, InputGuard, LocalInput},
        routing::{Monitor, Point, Rect},
    };

    #[derive(Default)]
    struct SimulatedPlatform {
        callback: Mutex<Option<Capture>>,
        injected: Mutex<Vec<Input>>,
        output: Mutex<Option<Arc<Playback>>>,
        blocked: AtomicBool,
        reject_next_input: AtomicBool,
        reject_key_ups: Mutex<Vec<u16>>,
    }

    struct Guard;
    impl InputGuard for Guard {}
    struct CaptureGuard {
        _sink: AudioSink,
    }
    impl AudioGuard for CaptureGuard {}
    impl AudioGuard for Guard {}

    impl Platform for SimulatedPlatform {
        fn desktop(&self) -> Desktop {
            Desktop {
                monitors: vec![Monitor {
                    id: "test".into(),
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    primary: true,
                }],
            }
        }
        fn interactive(&self) -> bool {
            true
        }
        fn input_ready(&self) -> bool {
            !self.blocked.load(Ordering::Relaxed)
        }
        fn hook(&self, callback: Capture) -> Result<Box<dyn InputGuard>> {
            *self.callback.lock().unwrap() = Some(callback);
            Ok(Box::new(Guard))
        }
        fn inject(&self, event: Input, _: &Desktop) -> Result<()> {
            if let Input::Key { usage, down: false } = event {
                ensure!(!self.reject_key_ups.lock().unwrap().contains(&usage), "simulated key-up failure");
            }
            if self.reject_next_input.swap(false, Ordering::Relaxed) {
                crate::input_diagnostics::note(|trace| {
                    trace.sendinput_requested_count = 1;
                    trace.sendinput_error = Some(0);
                });
                bail!("simulated injection failure");
            }
            self.injected.lock().unwrap().push(event);
            Ok(())
        }
        fn position(&self) -> Option<Point> {
            Some(Point::default())
        }
        fn place(&self, _: Point) -> Result<()> {
            Ok(())
        }
        fn outputs(&self) -> Result<Vec<AudioDevice>> {
            Ok(vec![])
        }
        fn capture(&self, mut sink: AudioSink) -> Result<Box<dyn AudioGuard>> {
            sink(&[2400; FRAME * 6]);
            Ok(Box::new(CaptureGuard { _sink: sink }))
        }
        fn play(&self, _: Option<String>, output: Arc<Playback>) -> Result<Box<dyn AudioGuard>> {
            *self.output.lock().unwrap() = Some(output);
            Ok(Box::new(Guard))
        }
    }

    async fn until(mut predicate: impl FnMut() -> bool) {
        timeout(Duration::from_secs(7), async {
            while !predicate() {
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("simulated session did not reach the expected state");
    }

    fn next_log(logs: &std::sync::mpsc::Receiver<crate::input_diagnostics::Record>, stage: &str) -> serde_json::Value {
        logs.try_iter().map(|record| serde_json::to_value(record).unwrap())
            .find(|record| record["stage"] == stage)
            .unwrap_or_else(|| panic!("missing stage {stage}"))
    }

    #[test]
    fn empty_release_and_partial_failures_preserve_held() {
        let platform = Arc::new(SimulatedPlatform::default());
        let (trace, logs) = Trace::capture();
        let mut injection = Injection::new(platform.clone(), platform.desktop(), trace);
        assert!(injection.release("empty").is_ok());
        assert!(platform.injected.lock().unwrap().is_empty());
        let log = next_log(&logs, "injection_release");
        assert_eq!(log["result"], "ok");
        assert_eq!(log["relevant_state"]["held_before"], 0);

        let key = |usage| Input::Key { usage, down: true };
        injection.handle(key(4)).unwrap();
        platform.reject_key_ups.lock().unwrap().push(4);
        assert!(injection.release("one").is_err());
        assert_eq!(injection.held_count(), 1);
        let log = next_log(&logs, "injection_release");
        assert_eq!(log["relevant_state"]["held_after"], 1);
        assert_eq!(log["relevant_state"]["failure_count"], 1);

        injection.handle(key(5)).unwrap();
        assert!(injection.release("partial").is_err());
        let log = next_log(&logs, "injection_release");
        assert_eq!(log["result"], "failed");
        assert_eq!(log["relevant_state"]["success_count"], 1);
        assert_eq!(log["relevant_state"]["failure_count"], 1);
        assert_eq!(injection.held_count(), 1);
        platform.reject_key_ups.lock().unwrap().clear();
        assert!(injection.release("recovery").is_ok());
        assert_eq!(injection.held_count(), 0);
    }

    #[tokio::test]
    async fn helper_probe_distinguishes_false_timeout_and_eof() {
        for expected in ["not_interactive", "timeout", "eof"] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else { unreachable!() };
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                let mut read = Receiver::new(read);
                assert!(matches!(read.packet().await.unwrap(), Packet::HelperConnect { .. }));
                network::send(&mut write, &Packet::HelperReady { challenge: [0; 16] }).await.unwrap();
                assert!(matches!(read.packet().await.unwrap(), Packet::Ping));
                match expected {
                    "not_interactive" => network::send(&mut write, &Packet::HelperInteractive { interactive: false }).await.unwrap(),
                    "timeout" => assert!(read.packet().await.unwrap_err().is::<network::PeerEof>()),
                    _ => {}
                }
            });
            let mut client = InputHelper::open(endpoint, &[]).await.unwrap();
            client.start_probe().await.unwrap();
            let mut result = client.probe_event().await;
            if matches!(result, Ok(ProbeEvent::Slow)) {
                result = client.probe_event().await;
            }
            if expected == "not_interactive" {
                assert!(matches!(result.unwrap(), ProbeEvent::Reply { interactive: false, .. }));
                assert_eq!(client.interactive, Some(false));
                let (trace, logs) = Trace::capture();
                PeerRoute {
                    challenge_present: true, helper_connected: true, helper_interactive: Some(false),
                    local_ready: true, ready_before_release: false, release_ok: Some(true),
                    local_held_count: 0, interactive: false, local_probe: Default::default(),
                }.record(&trace, 1);
                let log = next_log(&logs, "peer_route");
                assert_eq!(log["result"], "helper_not_interactive");
                assert_eq!(log["relevant_state"]["helper_connected"], true);
                assert_eq!(log["relevant_state"]["interactive"], false);
            } else if expected == "timeout" {
                assert!(matches!(result.unwrap(), ProbeEvent::TimedOut));
            } else {
                assert_eq!(ipc_error(&result.unwrap_err()), expected);
            }
            drop(client);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn helper_rejects_signature_and_reports_execution_failure_separately() {
        let path = std::env::temp_dir().join(format!("yo-desk-input-diag-{}", hex::encode(network::nonce().unwrap())));
        let identity = Identity::open(&path).unwrap();
        for tampered in [true, false] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else { unreachable!() };
            let (trace, logs) = Trace::capture();
            let platform = Arc::new(SimulatedPlatform::default());
            platform.reject_next_input.store(true, Ordering::Relaxed);
            let approved = identity.fingerprint;
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                crate::elevated::receive_input(socket, platform, approved, Arc::new(tokio::sync::Semaphore::new(1)), trace).await
            });
            let mut client = InputHelper::open(endpoint, identity.public_key()).await.unwrap();
            client.start_probe().await.unwrap();
            let mut status = client.probe_event().await.unwrap();
            if matches!(status, ProbeEvent::Slow) {
                status = client.probe_event().await.unwrap();
            }
            assert!(matches!(status, ProbeEvent::Reply { interactive: true, .. }));
            let mut signed = SignedInput::sign(&identity, client.challenge, Input::Key { usage: 4, down: true }, 7, 1).unwrap();
            if tampered {
                signed.signature[0] ^= 1;
            }
            assert!(client.send(signed).await.is_ok());
            assert!(server.await.unwrap().is_err());
            let records: Vec<_> = logs.try_iter().map(|record| serde_json::to_value(record).unwrap()).collect();
            let exit = records.iter().find(|record| record["stage"] == "helper_connection_exit").unwrap();
            if tampered {
                assert_eq!(exit["result"], "authorization_rejected");
                assert_eq!(exit["relevant_state"]["failed_stage"], "signature_validation");
                assert!(!records.iter().any(|record| record["stage"] == "execution"));
            } else {
                assert_eq!(exit["result"], "execution_failed");
                assert_eq!(exit["relevant_state"]["helper_state"], "ExecutionFailed");
                let execution = records.iter().find(|record| record["stage"] == "execution").unwrap();
                assert_eq!(execution["generation"], 7);
                assert_eq!(execution["relevant_state"]["signature_validated"], true);
                assert_eq!(execution["relevant_state"]["error_class"], "sendinput");
                assert_eq!(execution["relevant_state"]["observation"]["sendinput_requested_count"], 1);
                assert_eq!(execution["relevant_state"]["observation"]["sendinput_inserted_count"], 0);
                assert_eq!(execution["error_code"], 0);
                assert!(!execution.to_string().contains("usage"));
            }
        }
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn pairs_controls_and_plays_over_separate_channels() {
        let dir = std::env::temp_dir().join(format!(
            "ms-v-session-{}",
            hex::encode(network::nonce().unwrap())
        ));
        let host_io = Arc::new(SimulatedPlatform::default());
        let peer_io = Arc::new(SimulatedPlatform::default());
        let host_logs = dir.join("host-portable").join("logs");
        let host = App::open(dir.join("host"), host_logs.clone(), host_io.clone()).unwrap();
        let (peer_trace, peer_logs) = Trace::capture();
        let peer = App::open_with_trace(dir.join("peer"), dir.join("peer-logs"), peer_io.clone(), Some(peer_trace)).unwrap();
        assert_eq!(host.logs().default_directory, host_logs);
        let host_downloads = dir.join("host-downloads");
        let peer_downloads = dir.join("peer-downloads");
        *host.sharing.destination.lock().unwrap() = Some(host_downloads.clone());
        *peer.sharing.destination.lock().unwrap() = Some(peer_downloads.clone());
        assert!(fs::read_dir(&host_logs).unwrap().flatten().any(|file| {
            let name = file.file_name();
            let name = name.to_string_lossy();
            name.starts_with("yo-desk.") && name.ends_with(".0001.jsonl")
        }));
        assert!(!dir.join("host").join("logs").exists());
        assert_eq!(host.preferences(), Preferences::default());
        assert_eq!(
            serde_json::from_str::<Config>(r#"{"role":"host"}"#)
                .unwrap()
                .preferences,
            Preferences::default()
        );

        host.set_role(Role::Host).unwrap();
        assert!(host.set_listener(false).is_err());
        let control = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let audio = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let discovery = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let settings = NetworkSettings {
            control_port: control.local_addr().unwrap().port(),
            audio_port: audio.local_addr().unwrap().port(),
            discovery_port: discovery.local_addr().unwrap().port(),
            discovery_timeout_ms: 150,
        };
        drop((control, audio, discovery));
        host.set_network(None, settings).unwrap();
        let peer_address = Some(Ipv4Addr::LOCALHOST);
        peer.set_network(peer_address, settings).unwrap();
        assert!(peer.set_network(None, NetworkSettings { audio_port: settings.control_port, ..settings }).is_err());
        assert!(peer.set_network(None, NetworkSettings { discovery_timeout_ms: 0, ..settings }).is_err());
        assert_eq!(peer.config().network, settings);
        assert_eq!(peer.config().interface, peer_address);
        peer.set_role(Role::Peer).unwrap();
        until(|| peer.snapshot().listening).await;
        peer.allow_pairing().unwrap();
        host.connect_to(Ipv4Addr::LOCALHOST).unwrap();
        until(|| host.snapshot().pairing.is_some() && peer.snapshot().pairing.is_some()).await;
        assert_eq!(
            host.snapshot().pairing.unwrap().code,
            peer.snapshot().pairing.unwrap().code
        );
        host.confirm(true).unwrap();
        peer.confirm(true).unwrap();
        until(|| {
            host.snapshot().connected
                && peer.snapshot().connected
                && host.snapshot().audio == AudioStatus::Streaming
                && host.snapshot().sharing.available
                && peer.snapshot().sharing.available
                && host.snapshot().sharing.folders_supported
                && peer.snapshot().sharing.folders_supported
        })
        .await;

        let wrong = network::connect(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, settings.audio_port),
            &host.identity,
            Some(peer.identity.fingerprint),
            Some(Ipv4Addr::LOCALHOST),
        ).await.unwrap();
        let (read, mut write) = split(wrong.io);
        network::send(&mut write, &Packet::Sharing { token: [0; 16] }).await.unwrap();
        assert!(Receiver::new(read).timed().await.is_err());
        assert!(host.snapshot().sharing.available && peer.snapshot().sharing.available);

        use crate::TransferStatus;
        let source = dir.join("跨电脑.txt");
        let payload = vec![0xAC; 135_000];
        fs::write(&source, &payload).unwrap();
        let is = |app: &App, status| app.snapshot().sharing.transfer.is_some_and(|view| view.status == status);

        assert!(host.set_preference(PreferenceChange::FileOfferTimeoutSecs(0)).is_err());
        host.set_preference(PreferenceChange::FileOfferTimeoutSecs(300)).unwrap();
        host.offer_files(vec![source.clone()]).unwrap();
        until(|| is(&peer, TransferStatus::Offered)).await;
        let offer = peer.snapshot().sharing.transfer.unwrap();
        assert!(offer.confirmation_secs_remaining.unwrap() > 60);
        host.set_preference(PreferenceChange::FileOfferTimeoutSecs(120)).unwrap();
        assert!(host.snapshot().sharing.transfer.unwrap().confirmation_secs_remaining.unwrap() > 120);
        let id = offer.id;
        peer.decide_file_transfer(id, false).unwrap();
        until(|| is(&host, TransferStatus::Rejected)).await;
        assert!(!peer_downloads.exists());

        for (sender, recipient, directory) in [(&host, &peer, &peer_downloads), (&peer, &host, &host_downloads)] {
            sender.offer_files(vec![source.clone()]).unwrap();
            until(|| is(recipient, TransferStatus::Offered)).await;
            let transfer = recipient.snapshot().sharing.transfer.unwrap();
            assert_eq!(transfer.names, ["跨电脑.txt"]);
            assert_eq!(transfer.sizes, [payload.len() as u64]);
            assert_eq!(transfer.total, payload.len() as u64);
            assert_eq!(transfer.bytes_per_second, 0);
            recipient.decide_file_transfer(transfer.id, true).unwrap();
            until(|| is(sender, TransferStatus::Complete) && is(recipient, TransferStatus::Complete)).await;
            assert_eq!(fs::read(directory.join("跨电脑.txt")).unwrap(), payload);
            for app in [sender, recipient] {
                let view = app.snapshot().sharing.transfer.unwrap();
                assert_eq!(view.completed_files, 1);
                assert_eq!(view.bytes, view.total);
                assert!(view.bytes_per_second > 0);
            }
            assert_eq!(host.snapshot().audio, AudioStatus::Streaming);
        }

        host.offer_files(vec![source.clone()]).unwrap();
        until(|| is(&peer, TransferStatus::Offered)).await;
        let id = host.snapshot().sharing.transfer.unwrap().id;
        host.cancel_file_transfer(id).unwrap();
        until(|| is(&peer, TransferStatus::Cancelled)).await;

        let folder = dir.join("项目.v1");
        fs::create_dir_all(folder.join("子目录/空目录")).unwrap();
        fs::write(folder.join("子目录/示例.txt"), &payload).unwrap();
        peer.offer_files(vec![folder.clone()]).unwrap();
        until(|| is(&host, TransferStatus::Offered)).await;
        let offer = host.snapshot().sharing.transfer.unwrap();
        assert_eq!(offer.folder_file_counts, [Some(1)]);
        host.decide_file_transfer(offer.id, false).unwrap();
        until(|| is(&peer, TransferStatus::Rejected)).await;
        assert!(!host_downloads.join("项目.v1").exists());

        for (sender, recipient, directory) in [
            (&host, &peer, &peer_downloads),
            (&peer, &host, &host_downloads),
        ] {
            fs::create_dir(directory.join("项目.v1")).unwrap();
            let empty = dir.join("空文件夹");
            fs::create_dir_all(&empty).unwrap();
            let mut accompanying_file = OutgoingFile::new(source.clone()).unwrap();
            accompanying_file.name = "随附.txt".into();
            sender
                .offer_named_files(vec![
                    OutgoingFile::new(folder.clone()).unwrap(),
                    OutgoingFile::new(empty).unwrap(),
                    accompanying_file,
                ])
                .unwrap();
            until(|| is(recipient, TransferStatus::Offered)).await;
            let offer = recipient.snapshot().sharing.transfer.unwrap();
            assert_eq!(offer.folder_file_counts, [Some(1), Some(0), None]);
            assert_eq!(offer.total, 2 * payload.len() as u64);
            recipient.decide_file_transfer(offer.id, true).unwrap();
            until(|| {
                is(sender, TransferStatus::Complete) && is(recipient, TransferStatus::Complete)
            })
            .await;
            let received = directory.join("项目.v1 (1)/子目录");
            assert!(received.join("空目录").is_dir());
            assert_eq!(fs::read(received.join("示例.txt")).unwrap(), payload);
            assert_eq!(fs::read(directory.join("随附.txt")).unwrap(), payload);
            assert!(directory.join("空文件夹").is_dir());
            assert!(directory
                .join("项目.v1")
                .read_dir()
                .unwrap()
                .next()
                .is_none());
            assert_eq!(
                recipient
                    .snapshot()
                    .sharing
                    .transfer
                    .unwrap()
                    .completed_files,
                3
            );
        }

        let text = r#"中文第一行
fn main() {
    println!("Hello");
}
"#.repeat(1024);
        let filename = "文字.txt";
        let png_name = "剪贴板图片.png";
        let png = hex::decode(concat!(
            "89504e470d0a1a0a0000000d49484452000000010000000108000000003a7e9b55",
            "0000000a49444154789c6338000000c200c1525e57510000000049454e44ae426082"
        )).unwrap();
        for accepted in [false, true] {
            host.offer_named_files(vec![
                OutgoingFile::text(filename.into(), text.clone()).unwrap(),
                OutgoingFile::clipboard_image(png_name.into(), png.clone()).unwrap(),
            ]).unwrap();
            until(|| is(&peer, TransferStatus::Offered)).await;
            let offer = peer.snapshot().sharing.transfer.unwrap();
            assert_eq!(offer.names, [filename, png_name]);
            assert_eq!(offer.sizes, [text.len() as u64, png.len() as u64]);
            assert!(!peer_downloads.join(filename).exists());
            assert!(!peer_downloads.join(png_name).exists());
            peer.decide_file_transfer(offer.id, accepted).unwrap();
            let status = if accepted { TransferStatus::Complete } else { TransferStatus::Rejected };
            until(|| is(&host, status) && is(&peer, status)).await;
        }
        assert_eq!(fs::read(peer_downloads.join(filename)).unwrap(), text.as_bytes());
        assert_eq!(fs::read(peer_downloads.join(png_name)).unwrap(), png);

        assert!(!peer.preferences().auto_save_received);
        assert!(!host.preferences().keep_send_draft);
        host.set_preference(PreferenceChange::KeepSendDraft(true)).unwrap();
        peer.set_preference(PreferenceChange::AutoSaveReceived(true)).unwrap();
        let auto_directory = dir.join("auto-save");
        fs::create_dir(&auto_directory).unwrap();
        peer.set_receive_directory(Some(auto_directory.clone())).unwrap();
        fs::remove_dir(&auto_directory).unwrap();

        host.offer_files(vec![source.clone()]).unwrap();
        until(|| is(&peer, TransferStatus::Offered)).await;
        let id = peer.snapshot().sharing.transfer.unwrap().id;
        peer.decide_file_transfer(id, false).unwrap();
        until(|| is(&host, TransferStatus::Rejected)).await;
        assert!(!auto_directory.exists());

        fs::create_dir(&auto_directory).unwrap();
        let mut renamed = OutgoingFile::new(source.clone()).unwrap();
        renamed.name = "新文件名.txt".into();
        fs::write(auto_directory.join(filename), b"existing").unwrap();
        let generated = OutgoingFile::text(filename.into(), text.clone()).unwrap();
        host.offer_named_files(vec![
            renamed,
            generated,
            OutgoingFile::new(folder.clone()).unwrap(),
        ])
        .unwrap();
        until(|| is(&host, TransferStatus::Complete) && is(&peer, TransferStatus::Complete)).await;
        assert_eq!(
            fs::read(auto_directory.join("新文件名.txt")).unwrap(),
            payload
        );
        assert_eq!(
            fs::read(auto_directory.join(filename)).unwrap(),
            b"existing"
        );
        assert_eq!(
            fs::read(auto_directory.join("文字 (1).txt")).unwrap(),
            text.as_bytes()
        );
        assert_eq!(
            fs::read(auto_directory.join("项目.v1/子目录/示例.txt")).unwrap(),
            payload
        );
        assert!(!auto_directory.join("跨电脑.txt").exists());
        assert_eq!(fs::read(&source).unwrap(), payload);

        let saved_host: Config = serde_json::from_slice(&fs::read(dir.join("host/settings.json")).unwrap()).unwrap();
        let saved_peer: Config = serde_json::from_slice(&fs::read(dir.join("peer/settings.json")).unwrap()).unwrap();
        assert!(saved_host.preferences.keep_send_draft);
        assert_eq!(saved_host.preferences.file_offer_timeout_secs, 120);
        assert!(saved_peer.preferences.auto_save_received);
        peer.set_preference(PreferenceChange::AutoSaveReceived(false)).unwrap();
        peer.set_receive_directory(None).unwrap();

        host.set_network(None, NetworkSettings { discovery_timeout_ms: 900, ..settings }).unwrap();
        assert!(host.snapshot().connected);
        host.set_peer_alias("  书房电脑  ".into()).unwrap();
        host.set_preference(PreferenceChange::Language(crate::Language::En))
            .unwrap();
        host.set_preference(PreferenceChange::Theme(crate::Theme::Dark))
            .unwrap();
        host.set_preference(PreferenceChange::Font(Some("Microsoft YaHei".into())))
            .unwrap();
        host.set_preference(PreferenceChange::Zoom(125)).unwrap();
        host.set_preference(PreferenceChange::SilentStart(true))
            .unwrap();
        assert!(host.set_preference(PreferenceChange::Zoom(500)).is_err());
        host.set_shortcuts(Shortcuts {
            switch: 9,
            return_home: 10,
        })
        .unwrap();
        assert_eq!(
            host.snapshot().config.peer_alias.as_deref(),
            Some("书房电脑")
        );
        let on_disk: Config =
            serde_json::from_slice(&fs::read(dir.join("host/settings.json")).unwrap()).unwrap();
        assert_eq!(on_disk.peer_alias.as_deref(), Some("书房电脑"));
        assert_eq!(on_disk.shortcuts.switch, 9);
        assert_eq!(
            on_disk.preferences,
            Preferences {
                language: crate::Language::En,
                theme: crate::Theme::Dark,
                font: Some("Microsoft YaHei".into()),
                zoom: 125,
                silent_start: true,
                clipboard: false,
                keep_send_draft: true,
                file_offer_timeout_secs: 120,
                auto_save_received: false,
            }
        );
        assert!(host
            .set_shortcuts(Shortcuts {
                switch: 9,
                return_home: 9
            })
            .is_err());

        host.error(
            Problem::Pairing,
            "peer closed connection without sending TLS close_notify",
        );
        let first_error_revision = host.snapshot().error_revision;
        host.error(Problem::Pairing, "pairing retry");
        assert_eq!(host.snapshot().error_revision, first_error_revision);
        host.status(|status| status.error = None);
        host.error(Problem::Pairing, "new pairing attempt failed");
        assert!(host.snapshot().error_revision > first_error_revision);
        let json = serde_json::to_value(host.snapshot()).unwrap();
        assert_eq!(json["error"], "pairing");
        assert!(host
            .logs()
            .entries
            .iter()
            .any(|entry| entry.message.contains("TLS close_notify")));

        let send = host_io.callback.lock().unwrap().clone().unwrap();
        let press = |usage| send(LocalInput::Input(Input::Key { usage, down: true }));
        let release = |usage| send(LocalInput::Input(Input::Key { usage, down: false }));
        let switch = || {
            press(0xe0);
            press(0xe2);
            let switched = press(0x42);
            release(0x42);
            release(0xe2);
            release(0xe0);
            switched
        };
        until(switch).await;
        peer_io.blocked.store(true, Ordering::Relaxed);
        until(|| host.snapshot().input_unavailable && !host.snapshot().remote_focus).await;
        assert!(!switch());
        assert_eq!(host.snapshot().audio, AudioStatus::Streaming);
        peer_io.blocked.store(false, Ordering::Relaxed);
        until(|| !host.snapshot().input_unavailable).await;
        until(switch).await;
        peer_io.reject_next_input.store(true, Ordering::Relaxed);
        assert!(press(0x05));
        release(0x05);
        until(|| !host.snapshot().remote_focus).await;
        until(|| !host.snapshot().input_unavailable && peer.snapshot().error.is_none()).await;
        until(switch).await;
        assert!(host.snapshot().remote_focus);
        assert!(press(0x04));
        let held = Input::Key {
            usage: 0x04,
            down: true,
        };
        until(|| peer_io.injected.lock().unwrap().contains(&held)).await;

        until(|| {
            let mut pcm = [0; FRAME];
            if let Some(output) = host_io.output.lock().unwrap().as_ref() {
                output.render(&mut pcm);
            }
            pcm[0] == 2400
        })
        .await;
        host.disconnect().await.unwrap();
        until(|| {
            peer_io.injected.lock().unwrap().contains(&Input::Key {
                usage: 0x04,
                down: false,
            })
        })
        .await;
        assert!(!host.snapshot().remote_focus);
        until(|| !host.snapshot().connected && !peer.snapshot().connected).await;
        assert!(host.snapshot().connection_paused);
        assert!(!host.snapshot().peer_offline);
        assert!(host.snapshot().config.peer.is_some() && peer.snapshot().config.peer.is_some());
        sleep(Duration::from_millis(1600)).await;
        assert!(!host.snapshot().connected && !peer.snapshot().connected);

        host.connect_to(Ipv4Addr::LOCALHOST).unwrap();
        until(|| host.snapshot().connected && peer.snapshot().connected).await;
        assert!(!host.snapshot().connection_paused);

        until(switch).await;
        peer_io.reject_key_ups.lock().unwrap().push(0xe1);
        assert!(press(0xe1));
        until(|| peer_io.injected.lock().unwrap().contains(&Input::Key { usage: 0xe1, down: true })).await;
        let mut route_logs = Vec::new();
        route_logs.extend(peer_logs.try_iter().map(|record| serde_json::to_value(record).unwrap()));

        // Real loopback framing and signed input, with a simulated Windows injector.
        let helper_io = Arc::new(SimulatedPlatform::default());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else { unreachable!() };
        *peer.input_helper_test_address.lock().unwrap() = Some(endpoint);
        let helper_platform = helper_io.clone();
        let approved = host.identity.fingerprint;
        let helper_task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let _ = crate::elevated::receive_input(
                socket, helper_platform, approved, Arc::new(tokio::sync::Semaphore::new(1)), Trace::default(),
            ).await;
        });
        peer_io.blocked.store(true, Ordering::Relaxed);
        until(|| host.snapshot().elevated_input && host.snapshot().input_unavailable).await;
        route_logs.extend(peer_logs.try_iter().map(|record| serde_json::to_value(record).unwrap()));
        assert!(route_logs.iter().any(|entry| entry["stage"] == "peer_route"
            && entry["result"] == "old_release_blocked_ready"
            && entry["relevant_state"]["helper_interactive"] == true
            && entry["relevant_state"]["release_ok"] == false
            && entry["relevant_state"]["local_held_count"] == 1
            && entry["relevant_state"]["interactive"] == false));
        assert!(route_logs.iter().any(|entry| entry["stage"] == "injection_release"
            && entry["result"] == "failed" && entry["relevant_state"]["held_after"] == 1));
        peer_io.reject_key_ups.lock().unwrap().clear();
        release(0xe1);
        until(|| host.snapshot().elevated_input && !host.snapshot().input_unavailable).await;
        helper_io.blocked.store(true, Ordering::Relaxed);
        until(|| host.snapshot().elevated_input && host.snapshot().input_unavailable).await;
        route_logs.extend(peer_logs.try_iter().map(|record| serde_json::to_value(record).unwrap()));
        assert!(route_logs.iter().any(|entry| entry["stage"] == "peer_route"
            && entry["result"] == "helper_not_interactive"
            && entry["relevant_state"]["helper_connected"] == true
            && entry["relevant_state"]["helper_interactive"] == false
            && entry["relevant_state"]["release_ok"] == true
            && entry["relevant_state"]["interactive"] == false));
        helper_io.blocked.store(false, Ordering::Relaxed);
        until(|| host.snapshot().elevated_input && !host.snapshot().input_unavailable).await;
        until(switch).await;
        peer.offer_files(vec![source.clone()]).unwrap();
        until(|| is(&host, TransferStatus::Offered)).await;
        let id = host.snapshot().sharing.transfer.unwrap().id;
        let custom = dir.join("接收文件");
        assert!(host.set_receive_directory(Some(custom.clone())).is_err());
        assert!(host.set_receive_directory(Some(source.clone())).is_err());
        assert_eq!(host.snapshot().receive_directory.as_ref(), Some(&host_downloads));
        fs::create_dir(&custom).unwrap();
        host.set_receive_directory(Some(custom.clone())).unwrap();
        assert_eq!(host.snapshot().receive_directory.as_ref(), Some(&custom));
        let saved: Config = serde_json::from_slice(&fs::read(dir.join("host/settings.json")).unwrap()).unwrap();
        assert_eq!(saved.receive_directory.as_ref(), Some(&custom));
        let one_time = dir.join("本次接收");
        assert!(host
            .decide_file_transfer_to(id, true, Some(one_time.clone()))
            .is_err());
        fs::create_dir(&one_time).unwrap();
        host.decide_file_transfer_to(id, true, Some(one_time.clone()))
            .unwrap();
        assert_eq!(host.snapshot().receive_directory.as_ref(), Some(&custom));
        let saved: Config =
            serde_json::from_slice(&fs::read(dir.join("host/settings.json")).unwrap()).unwrap();
        assert_eq!(saved.receive_directory.as_ref(), Some(&custom));
        host.set_receive_directory(None).unwrap();
        assert_eq!(
            host.snapshot().receive_directory.as_ref(),
            Some(&host_downloads)
        );
        assert_eq!(
            host.snapshot()
                .sharing
                .transfer
                .unwrap()
                .destination
                .as_ref(),
            Some(&one_time)
        );
        assert!(press(0x06));
        until(|| helper_io.injected.lock().unwrap().contains(&Input::Key { usage: 0x06, down: true })).await;
        until(|| is(&host, TransferStatus::Complete) && is(&peer, TransferStatus::Complete)).await;
        assert_eq!(fs::read(one_time.join("跨电脑.txt")).unwrap(), payload);
        assert!(!custom.join("跨电脑.txt").exists());
        assert!(!host_downloads.join("跨电脑 (1).txt").exists());
        assert!(!peer_io.injected.lock().unwrap().contains(&Input::Key { usage: 0x06, down: true }));
        let mut generations = Vec::new();
        generations.extend(peer_logs.try_iter().map(|record| serde_json::to_value(record).unwrap()));
        let helper_generation = generations.iter().rev().find(|entry| entry["stage"] == "peer_route"
            && entry["relevant_state"]["helper_connected"] == true
            && entry["relevant_state"]["interactive"] == true).unwrap()["generation"].as_u64().unwrap();
        *peer.input_helper_test_address.lock().unwrap() = None;
        peer_io.blocked.store(false, Ordering::Relaxed);
        helper_io.reject_next_input.store(true, Ordering::Relaxed);
        assert!(press(0x07));
        helper_task.await.unwrap();
        until(|| helper_io.injected.lock().unwrap().contains(&Input::Key { usage: 0x06, down: false })).await;
        until(|| host.snapshot().connected && !host.snapshot().elevated_input && !host.snapshot().input_unavailable).await;
        assert!(peer.snapshot().connected);
        assert!(host.snapshot().remote_focus);
        assert!(press(0x06)); // A repeat from an old held key is swallowed.
        assert!(release(0x06));
        release(0x07);
        assert!(press(0x08));
        release(0x08);
        until(|| peer_io.injected.lock().unwrap().contains(&Input::Key { usage: 0x08, down: true })).await;
        assert!(!peer_io.injected.lock().unwrap().iter().any(|input| {
            matches!(input, Input::Key { usage: 0x06, .. })
        }));

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else { unreachable!() };
        *peer.input_helper_test_address.lock().unwrap() = Some(endpoint);
        let (hold_probe, mut probe_gate) = watch::channel(false);
        let (forwarded, mut forwarded_inputs) = mpsc::unbounded_channel();
        let helper_task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut read = Receiver::new(read);
            assert!(matches!(read.packet().await.unwrap(), Packet::HelperConnect { .. }));
            network::send(&mut write, &Packet::HelperReady { challenge: [1; 16] }).await.unwrap();
            let mut pending_reply = false;
            let reply = Packet::HelperInteractive { interactive: true };
            loop {
                tokio::select! {
                    changed = probe_gate.changed() => {
                        changed.unwrap();
                        if pending_reply && !*probe_gate.borrow_and_update() {
                            network::send(&mut write, &reply).await.unwrap();
                            pending_reply = false;
                        }
                    }
                    packet = read.packet() => match packet {
                        Ok(Packet::Ping) => {
                            assert!(!pending_reply, "probe sent before the previous reply");
                            pending_reply = *probe_gate.borrow();
                            if !pending_reply {
                                network::send(&mut write, &reply).await.unwrap();
                            }
                        }
                        Ok(Packet::ProtectedInput { input }) => forwarded.send(input).unwrap(),
                        Err(error) if error.is::<network::PeerEof>() => break,
                        other => panic!("unexpected helper message: {other:?}"),
                    }
                }
            }
        });
        until(|| host.snapshot().elevated_input && !host.snapshot().input_unavailable).await;
        generations.extend(peer_logs.try_iter().map(|record| serde_json::to_value(record).unwrap()));
        assert!(generations.iter().any(|entry| entry["stage"] == "peer_route"
            && entry["generation"].as_u64().is_some_and(|generation| generation > helper_generation)
            && entry["relevant_state"]["helper_connected"] == false
            && entry["relevant_state"]["interactive"] == true));
        assert!(generations.iter().any(|entry| entry["stage"] == "peer_route"
            && entry["generation"].as_u64().is_some_and(|generation| generation > helper_generation + 1)
            && entry["relevant_state"]["helper_connected"] == true));
        let resumed_generation = generations.iter().rev().find(|entry| entry["stage"] == "peer_route"
            && entry["relevant_state"]["helper_interactive"] == true).unwrap()["generation"].as_u64().unwrap();
        assert!(host.snapshot().remote_focus);
        timeout(Duration::from_secs(2), async {
            let release = forwarded_inputs.recv().await.unwrap();
            assert_eq!(release.event, Input::Release);
            let cursor = forwarded_inputs.recv().await.unwrap();
            assert!(matches!(cursor.event, Input::Cursor { .. }));
            assert_eq!(u64::from(cursor.generation), resumed_generation);
        }).await.expect("a resumed helper must receive the current remote cursor");
        hold_probe.send_replace(true);
        until(|| peer_logs.try_iter().any(|record| {
            let entry = serde_json::to_value(record).unwrap();
            entry["stage"] == "helper_probe" && entry["result"] == "slow"
                && entry["generation"] == resumed_generation
        })).await;
        assert!(host.snapshot().remote_focus && host.snapshot().elevated_input);
        let click = Input::Button { button: 1, down: true };
        assert!(send(LocalInput::Input(click)));
        assert!(send(LocalInput::Input(Input::Button { button: 1, down: false })));
        assert!(press(0x09));
        release(0x09);
        timeout(Duration::from_secs(2), async {
            let mut saw_click = false;
            loop {
                let input = forwarded_inputs.recv().await.unwrap();
                if input.event == click {
                    assert_eq!(u64::from(input.generation), resumed_generation);
                    saw_click = true;
                }
                if input.event == (Input::Key { usage: 0x09, down: true }) {
                    assert!(saw_click);
                    assert_eq!(u64::from(input.generation), resumed_generation);
                    break;
                }
            }
        }).await.expect("a pending helper probe must not block mouse or keyboard forwarding");
        hold_probe.send_replace(false);
        until(|| peer_logs.try_iter().any(|record| {
            let entry = serde_json::to_value(record).unwrap();
            entry["stage"] == "helper_probe" && entry["result"] == "ready"
                && entry["relevant_state"]["was_slow"] == true
                && entry["generation"] == resumed_generation
        })).await;
        assert!(host.snapshot().remote_focus && host.snapshot().elevated_input);

        *peer.input_helper_test_address.lock().unwrap() = None;
        peer_io.blocked.store(true, Ordering::Relaxed);
        hold_probe.send_replace(true);
        until(|| !host.snapshot().remote_focus && !host.snapshot().elevated_input && host.snapshot().input_unavailable).await;
        helper_task.await.unwrap();
        let hard_timeout = next_log(&peer_logs, "helper_probe");
        assert_eq!(hard_timeout["result"], "slow");
        let hard_timeout = next_log(&peer_logs, "helper_probe");
        assert_eq!(hard_timeout["result"], "timeout");
        assert!(host.snapshot().connected && peer.snapshot().connected);
        peer_io.blocked.store(false, Ordering::Relaxed);
        host.disconnect().await.unwrap();
        host.connect_to(Ipv4Addr::LOCALHOST).unwrap();
        until(|| host.snapshot().connected && peer.snapshot().connected).await;

        peer.shutdown();
        until(|| !host.snapshot().connected).await;
        assert!(!host.snapshot().peer_offline);
        assert!(host.snapshot().error.is_none());
        sleep(Duration::from_millis(3700)).await;
        let warnings: Vec<_> = host
            .logs()
            .entries
            .into_iter()
            .filter(|entry| entry.level == LogLevel::Warn)
            .collect();
        assert_eq!(
            warnings
                .iter()
                .filter(|entry| entry.message == "副机连接中断，正在自动重连")
                .count(),
            1
        );
        assert!(!warnings
            .iter()
            .any(|entry| entry.message.contains("deadline has elapsed")));
        {
            let mut state = host.state.lock().unwrap();
            assert!(state.peer_unreachable_since.is_some());
            state.peer_unreachable_since = Some(Instant::now() - PEER_OFFLINE_AFTER);
        }
        assert!(host.snapshot().peer_offline);
        let peer = App::open(dir.join("peer"), dir.join("peer-logs"), peer_io).unwrap();
        assert_eq!(peer.config().network, settings);
        until(|| host.snapshot().connected && peer.snapshot().connected).await;
        assert!(!host.snapshot().peer_offline);

        peer.set_listener(false).unwrap();
        until(|| !host.snapshot().connected && !peer.snapshot().connected).await;
        assert!(peer.snapshot().listener_stopped);
        assert!(!peer.snapshot().listening);
        assert!(std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, settings.discovery_port)).is_ok());
        assert!(peer.allow_pairing().is_err());
        peer.set_listener(true).unwrap();
        until(|| host.snapshot().connected && peer.snapshot().connected).await;
        let previous = host.state.lock().unwrap().session.clone().unwrap();
        peer.set_listener(true).unwrap();
        until(|| {
            peer.snapshot().listening && peer.snapshot().connected
                && host.state.lock().unwrap().session.as_ref()
                    .is_some_and(|current| !current.same_channel(&previous))
        }).await;
        assert!(peer.snapshot().config.peer.is_some());

        host.forget().await.unwrap();
        until(|| !host.snapshot().connected && !peer.snapshot().connected).await;
        assert!(host.snapshot().config.peer.is_none() && peer.snapshot().config.peer.is_none());
        until(|| peer.snapshot().listening).await;
        peer.allow_pairing().unwrap();
        host.connect_to(Ipv4Addr::LOCALHOST).unwrap();
        until(|| host.snapshot().pairing.is_some() && peer.snapshot().pairing.is_some()).await;
        host.confirm(true).unwrap();
        peer.confirm(true).unwrap();
        until(|| host.snapshot().connected && peer.snapshot().connected).await;
        peer.forget().await.unwrap();
        until(|| !host.snapshot().connected && !peer.snapshot().connected).await;
        assert!(host.snapshot().config.peer.is_none() && peer.snapshot().config.peer.is_none());
        let host_config: Config =
            serde_json::from_slice(&fs::read(dir.join("host/settings.json")).unwrap()).unwrap();
        let peer_config: Config =
            serde_json::from_slice(&fs::read(dir.join("peer/settings.json")).unwrap()).unwrap();
        assert!(host_config.peer.is_none() && peer_config.peer.is_none());
        host.shutdown();
        peer.shutdown();
        fs::remove_dir_all(dir).unwrap();
    }
}
