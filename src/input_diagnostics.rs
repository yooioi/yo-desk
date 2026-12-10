use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::SyncSender,
        Arc,
    },
};

use serde::Serialize;
use serde_json::{json, Value};

#[derive(Clone, Default)]
pub(crate) struct Trace(Option<TraceQueue>);

#[derive(Clone)]
struct TraceQueue {
    sender: SyncSender<Record>,
    dropped: Arc<AtomicUsize>,
}

#[derive(Serialize)]
pub(crate) struct Record {
    timestamp: u64,
    generation: Option<u32>,
    stage: &'static str,
    result: &'static str,
    error_code: Option<u32>,
    relevant_state: Value,
}

impl Trace {
    pub fn record(
        &self,
        generation: Option<u32>,
        stage: &'static str,
        result: &'static str,
        error_code: Option<u32>,
        state: impl FnOnce() -> Value,
    ) {
        if let Some(queue) = &self.0 {
            let record = Record {
                timestamp: crate::diagnostics::now_ms(),
                generation,
                stage,
                result,
                error_code,
                relevant_state: state(),
            };
            if queue.sender.try_send(record).is_err() {
                queue.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(test)]
    pub fn capture() -> (Self, std::sync::mpsc::Receiver<Record>) {
        let (tx, rx) = std::sync::mpsc::sync_channel(256);
        (
            Self(Some(TraceQueue {
                sender: tx,
                dropped: Arc::default(),
            })),
            rx,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) enum HelperState {
    NotInstalled,
    Installed,
    Connecting,
    Connected,
    Ready,
    NotInteractive,
    Disconnected,
    ExecutionFailed,
}

pub(crate) fn ipc_error(error: &anyhow::Error) -> &'static str {
    if error.is::<crate::network::PeerEof>() {
        return "eof";
    }
    if error.is::<serde_json::Error>() {
        return "decode_error";
    }
    if error
        .downcast_ref::<tokio::time::error::Elapsed>()
        .is_some()
    {
        return "timeout";
    }
    match error
        .downcast_ref::<std::io::Error>()
        .map(std::io::Error::kind)
    {
        Some(std::io::ErrorKind::UnexpectedEof) => "eof",
        Some(std::io::ErrorKind::ConnectionReset) => "connection_reset",
        Some(std::io::ErrorKind::ConnectionRefused) => "connection_refused",
        Some(std::io::ErrorKind::BrokenPipe) => "broken_pipe",
        Some(_) => "io_error",
        None => "protocol_error",
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Observation {
    pub desktop_state: Option<&'static str>,
    pub foreground_integrity: Option<u32>,
    pub desktop_check: Option<bool>,
    pub coordinate_decode: Option<bool>,
    pub set_cursor_pos: Option<bool>,
    pub set_cursor_pos_error: Option<u32>,
    pub cursor_fallback: Option<&'static str>,
    pub sendinput_requested_count: u32,
    pub sendinput_inserted_count: u32,
    pub sendinput_error: Option<u32>,
}

thread_local! {
    static OBSERVATION: Cell<Option<Observation>> = const { Cell::new(None) };
}

// Only wrap synchronous platform calls. No observation survives an await.
pub(crate) fn observe<T>(call: impl FnOnce() -> T) -> (T, Observation) {
    struct Restore(Option<Observation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OBSERVATION.with(|slot| slot.set(self.0));
        }
    }
    OBSERVATION.with(|slot| {
        let _restore = Restore(slot.replace(Some(Observation::default())));
        let result = call();
        (result, slot.get().unwrap_or_default())
    })
}

pub(crate) fn note(update: impl FnOnce(&mut Observation)) {
    OBSERVATION.with(|slot| {
        if let Some(mut observation) = slot.get() {
            update(&mut observation);
            slot.set(Some(observation));
        }
    });
}

pub(crate) fn execution_error(observation: &Observation) -> &'static str {
    if observation.sendinput_error.is_some() {
        "sendinput"
    } else if observation.set_cursor_pos == Some(false) {
        "set_cursor_pos"
    } else if observation.coordinate_decode == Some(false) {
        "coordinate_decode"
    } else if observation.desktop_check == Some(false) {
        "desktop_unavailable_or_release"
    } else {
        "injection_error"
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct PeerRoute {
    pub challenge_present: bool,
    pub helper_connected: bool,
    pub helper_interactive: Option<bool>,
    pub local_ready: bool,
    pub ready_before_release: bool,
    pub release_ok: Option<bool>,
    pub local_held_count: usize,
    pub interactive: bool,
    pub local_probe: Observation,
}

impl PeerRoute {
    pub fn record(self, trace: &Trace, generation: u32) {
        let result = if self.helper_interactive == Some(true) && self.release_ok == Some(false) {
            "old_release_blocked_ready"
        } else if self.helper_interactive == Some(false) {
            "helper_not_interactive"
        } else if self.interactive {
            "ready"
        } else {
            "unavailable"
        };
        trace.record(Some(generation), "peer_route", result, None, || json!(self));
    }
}

#[cfg(windows)]
impl Trace {
    pub fn start(
        directory: std::path::PathBuf,
        process_role: &'static str,
        device_role: Option<&'static str>,
    ) -> Self {
        use sha2::{Digest, Sha256};
        use std::{
            fs,
            io::{self, Write},
            sync::mpsc,
            thread,
        };

        let (sender, receiver) = mpsc::sync_channel::<Record>(256);
        let dropped = Arc::<AtomicUsize>::default();
        let dropped_for_writer = dropped.clone();
        let started = crate::diagnostics::now_ms();
        let pid = std::process::id();
        let launch = thread::Builder::new()
            .name("yo-desk-input-log".into())
            .spawn(move || {
                let (integrity, session_id, process_started) =
                    crate::platform::process_diagnostics();
                let sha256 = std::env::current_exe().ok().and_then(|path| {
                    let mut file = fs::File::open(path).ok()?;
                    let mut digest = Sha256::new();
                    io::copy(&mut file, &mut digest).ok()?;
                    Some(hex::encode(digest.finalize()))
                });
                let version = env!("CARGO_PKG_VERSION");
                let build_id = sha256.as_deref().unwrap_or("unknown");
                let mut segment = 0;
                let mut active = None::<(fs::File, u64)>;
                let startup = Record {
                    timestamp: started,
                    generation: None,
                    stage: "process_start",
                    result: "started",
                    error_code: None,
                    relevant_state: json!({
                        "version": version, "exe_sha256": sha256, "integrity_level": integrity,
                        "session_id": session_id, "pid": pid,
                        "process_started_at": process_started.unwrap_or(started),
                        "device_role": device_role
                    }),
                };
                for record in std::iter::once(startup).chain(receiver) {
                    #[derive(Serialize)]
                    struct Line<'a> {
                        process_role: &'a str,
                        build_id: &'a str,
                        dropped_records: usize,
                        #[serde(flatten)]
                        record: Record,
                    }
                    let mut line = match serde_json::to_vec(&Line {
                        process_role,
                        build_id,
                        dropped_records: dropped_for_writer.swap(0, Ordering::Relaxed),
                        record,
                    }) {
                        Ok(line) => line,
                        Err(_) => continue,
                    };
                    line.push(b'\n');
                    if active.as_ref().is_none_or(|(_, size)| {
                        *size + line.len() as u64 > crate::diagnostics::MAX_FILE_SIZE
                    }) {
                        segment += 1;
                        active = open_segment(&directory, started, pid, segment)
                            .ok()
                            .map(|file| (file, 0));
                    }
                    if let Some((file, size)) = &mut active {
                        if file.write_all(&line).is_ok() {
                            *size += line.len() as u64;
                        } else {
                            active = None;
                        }
                    }
                }
            });
        if launch.is_ok() {
            Self(Some(TraceQueue { sender, dropped }))
        } else {
            Self::default()
        }
    }
}

#[cfg(windows)]
fn open_segment(
    directory: &std::path::Path,
    started: u64,
    pid: u32,
    segment: u64,
) -> std::io::Result<std::fs::File> {
    use std::{fs, io, os::windows::fs::MetadataExt};
    fs::create_dir_all(directory)?;
    if fs::symlink_metadata(directory)?.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other(
            "Unexpected diagnostic directory reparse point",
        ));
    }
    let prefix = "yo-desk-input.";
    let name = format!("{prefix}{started:016}.{pid:010}.{segment:08}.jsonl");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(directory.join(&name))?;
    let mut owned: Vec<_> = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let parts: Vec<_> = name
                .to_str()?
                .strip_prefix(prefix)?
                .strip_suffix(".jsonl")?
                .split('.')
                .collect();
            if parts.len() == 3
                && parts
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                && entry.file_type().ok()?.is_file()
            {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    owned.sort_unstable();
    let extra = owned.len().saturating_sub(8);
    for old in owned
        .into_iter()
        .filter(|old| old != name.as_str())
        .take(extra)
    {
        let _ = fs::remove_file(directory.join(old));
    }
    Ok(file)
}

#[cfg(all(test, windows))]
#[test]
fn writer_records_process_identity_and_retains_eight_segments() {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    let pid = std::process::id();
    let started = crate::diagnostics::now_ms();
    let directory = std::env::temp_dir().join(format!("yo-desk-diag-{pid}-{started}"));
    for segment in 1..=10 {
        open_segment(&directory, started, pid, segment).unwrap();
    }
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 8);
    // Use a separate directory because this process can start in the same millisecond.
    let writer_directory = directory.join("writer");
    let trace = Trace::start(writer_directory.clone(), "helper", Some("peer"));
    trace.record(
        Some(7),
        "test_diagnostic",
        "ok",
        None,
        || json!({"challenge_present": true}),
    );
    drop(trace);
    let deadline = Instant::now() + Duration::from_secs(5);
    let records = loop {
        let records: Vec<Value> = fs::read_dir(&writer_directory)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_to_string(entry.path()).ok())
            .flat_map(|lines| {
                lines
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect::<Vec<_>>()
            })
            .collect();
        if records.len() == 2 {
            break records;
        }
        assert!(
            Instant::now() < deadline,
            "diagnostic writer did not flush its records"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(records[0]["stage"], "process_start");
    assert_eq!(records[0]["process_role"], "helper");
    assert_eq!(records[0]["build_id"].as_str().unwrap().len(), 64);
    assert_eq!(
        records[0]["build_id"],
        records[0]["relevant_state"]["exe_sha256"]
    );
    assert!(records[0]["relevant_state"]["session_id"].is_u64());
    assert!(records[0]["relevant_state"]["integrity_level"].is_u64());
    assert_eq!(records[1]["generation"], 7);
    assert_eq!(records[1]["build_id"], records[0]["build_id"]);
    fs::remove_dir_all(directory).unwrap();
}
