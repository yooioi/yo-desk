#[cfg(any(windows, test))]
use crate::input_diagnostics::{execution_error, ipc_error, observe, HelperState, Trace};
#[cfg(any(windows, test))]
use serde_json::json;

#[cfg(any(windows, test))]
use std::sync::Arc;
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    pin::Pin,
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Result};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use tokio::{
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpStream,
    },
    time::{sleep_until, timeout, Instant, Sleep},
};

#[cfg(windows)]
use std::{
    ffi::OsString,
    fs,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};

use crate::{
    identity::{fingerprint, Fingerprint, Identity},
    network::{self, Packet, Receiver},
    platform::Input,
};

#[cfg(any(windows, test))]
use crate::platform::Platform;

const PORT: u16 = 24863;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(45);
const INPUT_WRITE_TIMEOUT: Duration = Duration::from_millis(45);
const SLOW_PROBE: Duration = Duration::from_millis(45);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(any(windows, test))]
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0,
];
pub(crate) type Challenge = [u8; 16];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SignedInput {
    pub event: Input,
    pub generation: u32,
    pub sequence: u64,
    pub signature: Vec<u8>,
}

fn transcript(
    challenge: Challenge,
    event: Input,
    generation: u32,
    sequence: u64,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::from(&b"yo-desk elevated input v1\0"[..]);
    bytes.extend(challenge);
    bytes.extend(generation.to_be_bytes());
    bytes.extend(sequence.to_be_bytes());
    serde_json::to_writer(&mut bytes, &event)?;
    Ok(bytes)
}

impl SignedInput {
    pub fn sign(
        identity: &Identity,
        challenge: Challenge,
        event: Input,
        generation: u32,
        sequence: u64,
    ) -> Result<Self> {
        let signature = identity.sign(&transcript(challenge, event, generation, sequence)?)?;
        Ok(Self {
            event,
            generation,
            sequence,
            signature,
        })
    }
}

#[cfg(any(windows, test))]
struct Authorization {
    challenge: Challenge,
    key: [u8; 32],
    last: Option<u64>,
}

#[cfg(any(windows, test))]
impl Authorization {
    fn new(challenge: Challenge, public_key: &[u8], approved: Fingerprint) -> Result<Self> {
        ensure!(fingerprint(public_key) == approved, "Unapproved input host");
        let key = public_key
            .strip_prefix(&SPKI_PREFIX)
            .and_then(|raw| raw.try_into().ok())
            .ok_or_else(|| anyhow!("Invalid Ed25519 key"))?;
        Ok(Self {
            challenge,
            key,
            last: None,
        })
    }

    fn authorize(&mut self, input: &SignedInput) -> Result<()> {
        ensure!(
            self.last.is_none_or(|last| input.sequence > last),
            "Replayed input"
        );
        UnparsedPublicKey::new(&ED25519, self.key)
            .verify(
                &transcript(
                    self.challenge,
                    input.event,
                    input.generation,
                    input.sequence,
                )?,
                &input.signature,
            )
            .map_err(|_| anyhow!("Invalid input signature"))?;
        self.last = Some(input.sequence);
        Ok(())
    }
}

pub(crate) struct Client {
    pub challenge: Challenge,
    pub interactive: Option<bool>,
    read: Receiver<OwnedReadHalf>,
    write: OwnedWriteHalf,
    probe: Option<Probe>,
}

struct Probe {
    started: Instant,
    wake: Pin<Box<Sleep>>,
    slow: bool,
}

#[derive(Debug)]
pub(crate) enum ProbeEvent {
    Slow,
    Reply {
        interactive: bool,
        elapsed: Duration,
        was_slow: bool,
    },
    TimedOut,
}

impl Client {
    pub async fn open(address: SocketAddrV4, public_key: &[u8]) -> Result<Self> {
        timeout(HANDSHAKE_TIMEOUT, async {
            let socket = TcpStream::connect(address).await?;
            socket.set_nodelay(true)?;
            let (read, mut write) = socket.into_split();
            let mut read = Receiver::new(read);
            network::send(
                &mut write,
                &Packet::HelperConnect {
                    public_key: public_key.to_vec(),
                },
            )
            .await?;
            let Packet::HelperReady { challenge } = read.packet().await? else {
                bail!("Invalid input helper response");
            };
            Ok(Self {
                challenge,
                interactive: None,
                read,
                write,
                probe: None,
            })
        })
        .await?
    }

    pub async fn start_probe(&mut self) -> Result<()> {
        if self.probe.is_none() {
            let started = Instant::now();
            self.write_packet(&Packet::Ping).await?;
            self.probe = Some(Probe {
                started,
                wake: Box::pin(sleep_until(started + SLOW_PROBE)),
                slow: false,
            });
        }
        Ok(())
    }

    // The caller may stop polling this while forwarding input. Receiver keeps
    // partial frames, and the same probe and deadlines survive the next poll.
    pub async fn probe_event(&mut self) -> Result<ProbeEvent> {
        let Some(probe) = self.probe.as_mut() else {
            self.read.packet().await?;
            bail!("Unexpected input helper status");
        };
        tokio::select! {
            biased;
            _ = probe.wake.as_mut() => {
                if probe.slow || probe.started.elapsed() >= PROBE_TIMEOUT {
                    return Ok(ProbeEvent::TimedOut);
                }
                probe.slow = true;
                probe.wake.as_mut().reset(probe.started + PROBE_TIMEOUT);
                Ok(ProbeEvent::Slow)
            }
            packet = self.read.packet() => {
                let Packet::HelperInteractive { interactive } = packet? else {
                    bail!("Invalid input helper status");
                };
                let elapsed = probe.started.elapsed();
                let was_slow = probe.slow;
                self.probe = None;
                self.interactive = Some(interactive);
                Ok(ProbeEvent::Reply { interactive, elapsed, was_slow })
            }
        }
    }

    pub async fn send(&mut self, input: SignedInput) -> Result<()> {
        self.write_packet(&Packet::ProtectedInput { input }).await
    }

    async fn write_packet(&mut self, packet: &Packet) -> Result<()> {
        timeout(INPUT_WRITE_TIMEOUT, network::send(&mut self.write, packet)).await?
    }
}

#[cfg(windows)]
fn install_directory() -> Result<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    };
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let directory = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(directory.join("yo-desk Input Helper"))
    }
}

pub(crate) fn endpoint() -> Option<SocketAddrV4> {
    installed().then_some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT))
}

pub fn installed() -> bool {
    #[cfg(all(windows, not(test)))]
    return install_directory().is_ok_and(|path| path.join("host-fingerprint.txt").is_file());
    #[cfg(any(not(windows), test))]
    false
}

#[cfg(windows)]
pub fn authorized(host: &crate::Device) -> bool {
    install_directory()
        .and_then(|path| read_grant(&path.join("host-fingerprint.txt")))
        .is_ok_and(|approved| approved == host.fingerprint)
}

#[cfg(windows)]
fn read_grant(path: &Path) -> Result<Fingerprint> {
    let encoded = fs::read_to_string(path)?;
    let mut approved = [0; 32];
    hex::decode_to_slice(encoded.trim(), &mut approved)?;
    Ok(approved)
}

#[cfg(windows)]
pub fn serve_from_installation() -> Result<()> {
    ensure!(
        crate::platform::Windows::is_elevated(),
        "Input helper requires admin approval"
    );
    let installation = install_directory()?;
    let exe = std::env::current_exe()?;
    ensure!(
        fs::canonicalize(&exe)? == fs::canonicalize(installation.join("yo-desk.exe"))?,
        "Input helper must run from its protected installation"
    );
    let grant = installation.join("host-fingerprint.txt");
    let approved = read_grant(&grant)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(
            Arc::new(crate::platform::Windows),
            approved,
            &grant,
            Trace::start(
                installation.join("input-diagnostics"),
                "helper",
                Some("peer"),
            ),
        ))
}

#[cfg(windows)]
async fn serve(
    platform: Arc<dyn Platform>,
    approved: Fingerprint,
    grant: &Path,
    trace: Trace,
) -> Result<()> {
    let bound = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, PORT)).await;
    trace.record(
        None,
        "helper_listener",
        if bound.is_ok() {
            "listening"
        } else {
            "bind_failed"
        },
        bound
            .as_ref()
            .err()
            .and_then(std::io::Error::raw_os_error)
            .map(|code| code as u32),
        || json!({}),
    );
    let listener = bound?;
    let input_owner = Arc::new(tokio::sync::Semaphore::new(1));
    let mut clients = tokio::task::JoinSet::new();
    let mut check = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _ = check.tick() => {
                if !read_grant(grant).is_ok_and(|pin| pin == approved) {
                    trace.record(None, "helper_listener", "authorization_removed_or_changed", None, || json!({}));
                    clients.shutdown().await;
                    return Ok(());
                }
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
            connection = listener.accept() => {
                let (socket, _) = connection?;
                if clients.len() < 4 {
                    let platform = platform.clone();
                    let owner = input_owner.clone();
                    let trace = trace.clone();
                    clients.spawn(async move {
                        let _ = receive_input(socket, platform, approved, owner, trace).await;
                    });
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
struct ConnectionExit<'a> {
    trace: &'a Trace,
    generation: Option<u32>,
    completed: bool,
}

#[cfg(any(windows, test))]
impl Drop for ConnectionExit<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.trace.record(
                self.generation,
                "helper_connection_exit",
                "cancelled",
                None,
                || json!({"helper_state": HelperState::Disconnected}),
            );
        }
    }
}

#[cfg(any(windows, test))]
pub(crate) async fn receive_input(
    socket: TcpStream,
    platform: Arc<dyn Platform>,
    approved: Fingerprint,
    owner: Arc<tokio::sync::Semaphore>,
    trace: Trace,
) -> Result<()> {
    let mut connection_exit = ConnectionExit {
        trace: &trace,
        generation: None,
        completed: false,
    };
    let mut generation = None;
    let mut exit_stage = "handshake";
    let mut exit_reason = "disconnected";
    let result = async {
        let (read, mut write) = socket.into_split();
        let mut read = Receiver::new(read);
        let Packet::HelperConnect { public_key } = read.timed().await? else {
            bail!("Missing input helper greeting");
        };
        let challenge = network::nonce()?;
        let mut auth = Authorization::new(challenge, &public_key, approved)?;
        network::send(&mut write, &Packet::HelperReady { challenge }).await?;
        trace.record(None, "helper_handshake", "ok", None, || json!({"helper_state": HelperState::Connected}));
        let mut permit = None;
        let mut desktop = platform.desktop();
        let mut inject = crate::control::Injection::new(platform.clone(), desktop.clone(), trace.clone());
        let mut last_probe = None;
        let mut sampled = [false; 5];
        let mut cursor_fallback_sampled = false;
        let deadline = tokio::time::Instant::now() + network::DEADLINE;
        loop {
            exit_stage = "ipc_receive";
            exit_reason = "disconnected";
            let packet = if permit.is_none() {
                tokio::time::timeout_at(deadline, read.packet()).await?
            } else {
                read.timed().await
            };
            let packet = packet.inspect_err(|error| {
                if error.is::<serde_json::Error>() {
                    exit_stage = "packet_decode";
                }
            })?;
            match packet {
                Packet::Ping => {
                    let current = platform.desktop();
                    let (interactive, observation) = observe(|| platform.input_ready());
                    if last_probe != Some((interactive, observation)) {
                        last_probe = Some((interactive, observation));
                        trace.record(generation, "helper_probe", if interactive { "ready" } else { "not_interactive" }, None, || json!({
                            "helper_state": if interactive { HelperState::Ready } else { HelperState::NotInteractive },
                            "helper_interactive": interactive, "observation": observation,
                        }));
                    }
                    if current != desktop || !interactive {
                        let reason = if current != desktop { "desktop_layout_changed" } else { "input_not_ready" };
                        let _ = inject.release(reason);
                        inject.update(current.clone());
                        desktop = current;
                    }
                    exit_stage = "probe_reply";
                    network::send(&mut write, &Packet::HelperInteractive { interactive }).await?;
                }
                Packet::ProtectedInput { input } => {
                    let sequence = input.sequence;
                    let seen_generation = Some(input.generation);
                    let (kind, index) = match input.event {
                        Input::Cursor { .. } => ("cursor", 0),
                        Input::Key { .. } => ("keyboard", 1),
                        Input::Button { .. } => ("button", 2),
                        Input::Scroll { .. } => ("scroll", 3),
                        Input::Release => ("release", 4),
                    };
                    let first = generation != seen_generation || !sampled[index];
                    if first {
                        trace.record(seen_generation, "ipc_receive", "ok", None, || json!({"sequence": sequence}));
                        trace.record(seen_generation, "packet_decode", "ok", None, || json!({"sequence": sequence}));
                    }
                    exit_stage = "signature_validation";
                    if let Err(error) = auth.authorize(&input) {
                        exit_reason = "authorization_rejected";
                        trace.record(seen_generation, exit_stage, exit_reason, None, || json!({"sequence": sequence, "frame_received": true, "packet_decoded": true}));
                        return Err(error);
                    }
                    if first {
                        trace.record(seen_generation, "signature_validation", "ok", None, || json!({"sequence": sequence}));
                    }
                    exit_stage = "injection_ownership";
                    if permit.is_none() {
                        exit_reason = "ownership_unavailable";
                        permit = Some(owner.clone().try_acquire_owned()?);
                    }
                    if first {
                        trace.record(seen_generation, "injection_ownership", "acquired", None, || json!({"sequence": sequence}));
                    }
                    if generation != seen_generation {
                        let _ = inject.release("generation_changed");
                        generation = seen_generation;
                        connection_exit.generation = generation;
                        inject.set_generation(input.generation);
                        sampled = [false; 5];
                        cursor_fallback_sampled = false;
                    }
                    if first {
                        trace.record(generation, "generation", "observed", None, || json!({"sequence": sequence, "validated_by": "peer_route"}));
                    }
                    exit_stage = "execution";
                    exit_reason = "execution_failed";
                    let (result, observation) = observe(|| inject.handle(input.event));
                    let new_fallback = observation.cursor_fallback.is_some() && !cursor_fallback_sampled;
                    if first || result.is_err() || new_fallback {
                        sampled[index] = true;
                        let error = result.as_ref().err().map(|_| execution_error(&observation));
                        trace.record(generation, "execution", if result.is_ok() { "ok" } else { "failed" }, observation.sendinput_error.or(observation.set_cursor_pos_error), || json!({
                            "sequence": sequence, "event_class": kind, "observation": observation,
                            "error_class": error, "helper_state": error.map(|_| HelperState::ExecutionFailed),
                            "frame_received": true, "packet_decoded": true, "signature_validated": true,
                            "injection_owner": true,
                        }));
                    }
                    cursor_fallback_sampled |= observation.cursor_fallback.is_some();
                    result?;
                }
                _ => {
                    exit_stage = "packet_decode";
                    bail!("Invalid input helper message");
                }
            }
        }
    }.await;
    connection_exit.completed = true;
    if let Err(error) = &result {
        let reason = if exit_reason == "disconnected" {
            ipc_error(error)
        } else {
            exit_reason
        };
        trace.record(generation, "helper_connection_exit", reason, None, || json!({
            "failed_stage": exit_stage,
            "helper_state": if exit_stage == "execution" { HelperState::ExecutionFailed } else { HelperState::Disconnected },
        }));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_only_the_pinned_host_and_rejects_tampering_and_replay() {
        let path = std::env::temp_dir().join(format!(
            "yo-desk-input-auth-{}",
            hex::encode(network::nonce().unwrap())
        ));
        let approved = Identity::open(&path.join("approved")).unwrap();
        let unapproved = Identity::open(&path.join("unapproved")).unwrap();
        let challenge = [8; 16];
        assert!(
            Authorization::new(challenge, unapproved.public_key(), approved.fingerprint).is_err()
        );
        let mut auth =
            Authorization::new(challenge, approved.public_key(), approved.fingerprint).unwrap();
        let event = Input::Key {
            usage: 4,
            down: true,
        };
        let signed = SignedInput::sign(&approved, challenge, event, 1, 1).unwrap();
        let forged = SignedInput::sign(&unapproved, challenge, event, 1, 1).unwrap();
        assert!(auth.authorize(&forged).is_err());
        let mut tampered = signed.clone();
        tampered.event = Input::Release;
        assert!(auth.authorize(&tampered).is_err());
        let mut tampered = signed.clone();
        tampered.generation += 1;
        assert!(auth.authorize(&tampered).is_err());
        auth.authorize(&signed).unwrap();
        assert!(auth.authorize(&signed).is_err());
        let mut fresh =
            Authorization::new([2; 16], approved.public_key(), approved.fingerprint).unwrap();
        assert!(fresh.authorize(&signed).is_err());
        std::fs::remove_dir_all(path).unwrap();
    }
}
