use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
    time::{timeout, Instant},
};

use crate::{
    identity::Fingerprint,
    network::{self, Receiver},
    preferences::{DEFAULT_FILE_OFFER_TIMEOUT, FILE_OFFER_TIMEOUTS},
};

#[cfg(windows)]
#[path = "sharing_windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::{read_transfer_clipboard, ClipboardImage, TransferClipboard};

pub(crate) const TEXT_LIMIT: usize = 256 * 1024;
pub const TEXT_FILE_LIMIT: usize = 256 * 1024;
pub const CLIPBOARD_IMAGE_FILE_LIMIT: usize = 64 * 1024 * 1024;
pub const CLIPBOARD_IMAGE_PIXEL_LIMIT: u64 = 32_000_000;
// JSON can escape a single UTF-8 byte as six bytes.
pub(crate) const MESSAGE_LIMIT: usize = 6 * TEXT_LIMIT + 1024;
pub const FILE_LIMIT: usize = 64;
const FOLDER_ENTRY_LIMIT: usize = 4096;
const FOLDER_DEPTH_LIMIT: usize = 24;
const FOLDER_PATH_LIMIT: usize = 1024;
const HISTORY_LIMIT: usize = 12;
const CHUNK: usize = 32 * 1024;
const DATA_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) type Id = [u8; 16];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    name: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<Vec<FolderEntry>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FolderEntry {
    path: Vec<String>,
    size: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Message {
    Settings {
        clipboard: bool,
        epoch: u64,
        #[serde(default)]
        folders: bool,
        #[serde(default)]
        custom_offer_timeout: bool,
        #[serde(default)]
        resume: bool,
    },
    Clipboard {
        text: String,
        epoch: u64,
        target: u64,
    },
    Offer {
        id: Id,
        files: Vec<Entry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u16>,
        #[serde(default)]
        resume: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_id: Option<Id>,
    },
    Decision {
        id: Id,
        accepted: bool,
    },
    Ready {
        id: Id,
    },
    Cancel {
        id: Id,
        #[serde(default)]
        failed: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Offered,
    Waiting,
    Transferring,
    Complete,
    Rejected,
    Cancelled,
    Expired,
    Failed,
}

impl TransferStatus {
    fn pending(self) -> bool {
        matches!(self, Self::Offered | Self::Waiting | Self::Transferring)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TransferView {
    pub id: Id,
    pub retryable: bool,
    pub attempt: Id,
    pub status: TransferStatus,
    pub incoming: bool,
    pub names: Vec<String>,
    pub sizes: Vec<u64>,
    pub folder_file_counts: Vec<Option<usize>>,
    pub total: u64,
    pub bytes: u64,
    pub bytes_per_second: u64,
    pub completed_files: usize,
    pub destination: Option<PathBuf>,
    pub confirmation_secs_remaining: Option<u64>,
}

#[derive(Default, Clone, Debug, Serialize)]
pub struct SharingView {
    pub available: bool,
    pub folders_supported: bool,
    pub clipboard_active: bool,
    pub clipboard_notice: u64,
    pub clipboard_too_large: bool,
    pub transfer: Option<TransferView>,
    pub history: Vec<TransferView>,
}

#[derive(Clone)]
pub struct OutgoingFile {
    content: OutgoingContent,
    pub name: String,
    pub size: u64,
}

#[derive(Clone)]
enum OutgoingContent {
    File(PathBuf),
    Folder { path: PathBuf, file_count: usize },
    Text(String),
    Image(Arc<[u8]>),
}

impl OutgoingFile {
    pub fn new(path: PathBuf) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid file name"))?
            .to_owned();
        ensure!(
            path.is_absolute() && valid_name(&name),
            "Invalid source path"
        );
        let metadata = fs::symlink_metadata(&path)?;
        let (content, size) = if regular_directory(&metadata) {
            let folder = scan_folder(&path, FOLDER_ENTRY_LIMIT)?;
            let content = OutgoingContent::Folder {
                path,
                file_count: folder.sources.len(),
            };
            (content, folder.size)
        } else {
            ensure!(
                regular_file(&metadata),
                "Only regular files and folders can be sent"
            );
            File::open(&path)?;
            (OutgoingContent::File(path), metadata.len())
        };
        Ok(Self {
            content,
            name,
            size,
        })
    }

    pub fn text(name: String, body: String) -> Result<Self> {
        check_text_file(&name, &body)?;
        let size = body.len() as u64;
        Ok(Self { content: OutgoingContent::Text(body), name, size })
    }

    pub fn clipboard_image(name: String, png: Vec<u8>) -> Result<Self> {
        ensure!(valid_name(&name), "Invalid image file name");
        ensure!(
            png.starts_with(b"\x89PNG\r\n\x1a\n") && png.len() <= CLIPBOARD_IMAGE_FILE_LIMIT,
            "Invalid clipboard PNG"
        );
        let size = png.len() as u64;
        Ok(Self { content: OutgoingContent::Image(png.into()), name, size })
    }

    pub fn clipboard_png(&self) -> Option<Arc<[u8]>> {
        match &self.content {
            OutgoingContent::Image(bytes) => Some(bytes.clone()),
            _ => None,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match &self.content {
            OutgoingContent::File(path) | OutgoingContent::Folder { path, .. } => Some(path),
            OutgoingContent::Text(_) | OutgoingContent::Image(_) => None,
        }
    }

    pub fn folder_file_count(&self) -> Option<usize> {
        match &self.content {
            OutgoingContent::Folder { file_count, .. } => Some(*file_count),
            _ => None,
        }
    }
}

fn check_text_file(name: &str, body: &str) -> Result<()> {
    ensure!(valid_name(name) && name.len() > 4 && name.to_ascii_lowercase().ends_with(".txt"), "Invalid TXT file name");
    ensure!(!body.is_empty() && body.len() <= TEXT_FILE_LIMIT, "Invalid TXT file size");
    Ok(())
}

enum Source {
    File(FileSource),
    Bytes(Arc<[u8]>),
    Folder {
        root: PathBuf,
        files: Vec<FileSource>,
    },
}

struct FileSource {
    path: PathBuf,
    modified: SystemTime,
}

struct Folder {
    entries: Vec<FolderEntry>,
    sources: Vec<FileSource>,
    size: u64,
}

pub(crate) struct ReceiveDestination {
    pub path: PathBuf,
    pub create_missing: bool,
}

struct Batch {
    view: TransferView,
    files: Vec<Entry>,
    sources: Option<Arc<[Source]>>,
    deadline: Instant,
    cancel: watch::Sender<bool>,
    claimed: bool,
    destination: Option<ReceiveDestination>,
    checkpoint: Option<Arc<tokio::sync::Mutex<Checkpoint>>>,
    resume: bool,
}

impl Batch {
    fn new(
        id: Id,
        files: Vec<Entry>,
        sources: Option<Vec<Source>>,
        timeout_secs: u16,
    ) -> Result<Self> {
        let total = validate_entries(&files)?;
        Ok(Self {
            view: TransferView {
                id,
                retryable: false,
                attempt: id,
                status: if sources.is_some() {
                    TransferStatus::Waiting
                } else {
                    TransferStatus::Offered
                },
                incoming: sources.is_none(),
                names: files.iter().map(|file| file.name.clone()).collect(),
                sizes: files.iter().map(|file| file.size).collect(),
                folder_file_counts: files
                    .iter()
                    .map(|entry| {
                        entry
                            .folder
                            .as_ref()
                            .map(|items| items.iter().filter(|item| item.size.is_some()).count())
                    })
                    .collect(),
                total,
                bytes: 0,
                bytes_per_second: 0,
                completed_files: 0,
                destination: None,
                confirmation_secs_remaining: None,
            },
            files,
            sources: sources.map(Arc::from),
            deadline: Instant::now() + Duration::from_secs(timeout_secs.into()),
            cancel: watch::channel(false).0,
            claimed: false,
            destination: None,
            checkpoint: None,
            resume: false,
        })
    }

    fn view(&self) -> TransferView {
        let mut view = self.view.clone();
        if matches!(view.status, TransferStatus::Offered | TransferStatus::Waiting) {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            view.confirmation_secs_remaining =
                Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0));
        }
        view
    }

    fn finish(&mut self, status: TransferStatus) {
        self.cancel.send_replace(true);
        let retryable = status == TransferStatus::Failed;
        self.view.retryable = retryable && self.sources.is_some();
        if !retryable {
            self.sources = None;
        }
        if !retryable && status != TransferStatus::Complete {
            self.checkpoint = None;
        }
        self.view.status = status;
    }
}

#[derive(Default)]
struct State {
    available: bool,
    folders_supported: bool,
    custom_offer_timeout: bool,
    clipboard_active: bool,
    clipboard_notice: u64,
    clipboard_too_large: bool,
    batch: Option<Batch>,
    history: VecDeque<Batch>,
    resume: bool,
}

#[derive(Default)]
pub(crate) struct Sharing {
    link: Mutex<Option<Arc<Link>>>,
    clipboard: Arc<Mutex<(bool, u64)>>,
    incoming: Mutex<Option<FileOfferHandler>>,
    #[cfg(test)]
    pub(crate) destination: Mutex<Option<PathBuf>>,
}

pub(crate) type FileOfferHandler = Arc<dyn Fn(bool) + Send + Sync>;
pub(crate) type AutoReceive = Box<dyn Fn() -> Option<ReceiveDestination> + Send + Sync>;

pub(crate) struct Link {
    peer: Fingerprint,
    state: Mutex<State>,
    send: mpsc::Sender<Message>,
    host: bool,
    start: mpsc::Sender<Id>,
    incoming: Option<FileOfferHandler>,
    auto_receive: Option<AutoReceive>,
}

pub(crate) struct Connection(pub Arc<Link>);

impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.available = false;
        state.clipboard_active = false;
        if let Some(batch) = state
            .batch
            .as_mut()
            .filter(|batch| batch.view.status.pending())
        {
            batch.finish(TransferStatus::Failed);
        }
    }
}

impl Sharing {
    pub(crate) fn open(
        &self,
        host: bool,
        peer: Fingerprint,
        start: mpsc::Sender<Id>,
        auto_receive: Option<AutoReceive>,
    ) -> (Connection, mpsc::Receiver<Message>) {
        let (send, recv) = mpsc::channel(16);
        let mut current = self.link.lock().unwrap();
        let history = current.as_ref().filter(|link| link.peer == peer).map(|link| {
            let mut state = link.state.lock().unwrap();
            state.available = false;
            if let Some(mut batch) = state.batch.take() {
                if batch.view.status.pending() {
                    batch.finish(TransferStatus::Failed);
                }
                state.archive(batch);
            }
            std::mem::take(&mut state.history)
        }).unwrap_or_default();
        let link = Arc::new(Link {
            peer,
            state: Mutex::new(State {
                available: true,
                history,
                ..State::default()
            }),
            send,
            host,
            start,
            incoming: self.incoming.lock().unwrap().clone(),
            auto_receive,
        });
        *current = Some(link.clone());
        (Connection(link), recv)
    }

    pub(crate) fn link(&self) -> Result<Arc<Link>> {
        self.link
            .lock()
            .unwrap()
            .clone()
            .filter(|link| link.state.lock().unwrap().available)
            .ok_or_else(|| anyhow::anyhow!("Sharing connection unavailable"))
    }

    pub(crate) fn view(&self) -> SharingView {
        let link = self.link.lock().unwrap();
        let Some(link) = link.as_ref() else {
            return SharingView::default();
        };
        let state = link.state.lock().unwrap();
        SharingView {
            available: state.available,
            folders_supported: state.folders_supported && state.available,
            clipboard_active: state.clipboard_active,
            clipboard_notice: state.clipboard_notice,
            clipboard_too_large: state.clipboard_too_large,
            transfer: state.batch.as_ref().map(Batch::view),
            history: state.history.iter().map(Batch::view).collect(),
        }
    }

    pub(crate) fn on_offer(&self, handler: FileOfferHandler) {
        self.incoming.lock().unwrap().replace(handler);
    }

    pub(crate) fn set_clipboard(&self, enabled: bool) {
        let mut setting = self.clipboard.lock().unwrap();
        if setting.0 != enabled {
            *setting = (enabled, setting.1.wrapping_add(1));
        }
    }
}

impl Sharing {
    pub(crate) fn default_directory(&self) -> Result<PathBuf> {
        #[cfg(test)]
        if let Some(directory) = self.destination.lock().unwrap().as_ref() {
            return Ok(directory.clone());
        }
        downloads()
    }
}

impl State {
    fn archive(&mut self, batch: Batch) {
        self.history.retain(|prior| prior.view.id != batch.view.id);
        self.history.push_front(batch);
        self.history.truncate(HISTORY_LIMIT);
    }

    fn activate(&mut self, batch: Batch) {
        let id = batch.view.id;
        if let Some(prior) = self.batch.replace(batch) {
            self.archive(prior);
        }
        self.history.retain(|prior| prior.view.id != id);
    }

    fn previous(&self, id: Id) -> Option<&Batch> {
        self.batch.iter().chain(&self.history).find(|batch| batch.view.id == id)
    }
}

impl Link {
    pub(crate) fn offer(&self, draft: Vec<OutgoingFile>, timeout_secs: u16) -> Result<Id> {
        ensure!((1..=FILE_LIMIT).contains(&draft.len()), "Select 1–64 files");
        ensure!(
            FILE_OFFER_TIMEOUTS.contains(&timeout_secs),
            "Invalid file request timeout"
        );
        let has_folders = draft.iter().any(|item| item.folder_file_count().is_some());
        let custom_offer_timeout = {
            let state = self.state.lock().unwrap();
            ensure!(
                !has_folders || state.folders_supported,
                "Peer does not support folders"
            );
            state.custom_offer_timeout
        };
        let mut files = Vec::with_capacity(draft.len());
        let mut sources = Vec::with_capacity(draft.len());
        let mut remaining_entries = FOLDER_ENTRY_LIMIT;
        for OutgoingFile { content, name, .. } in draft {
            let (source, size, folder) = match content {
                OutgoingContent::File(path) => {
                    let info = inspect_file(&path)?;
                    (
                        Source::File(FileSource {
                            path,
                            modified: info.modified()?,
                        }),
                        info.len(),
                        None,
                    )
                }
                OutgoingContent::Folder { path, .. } => {
                    let prepared = scan_folder(&path, remaining_entries)?;
                    remaining_entries -= prepared.entries.len();
                    (
                        Source::Folder {
                            root: path,
                            files: prepared.sources,
                        },
                        prepared.size,
                        Some(prepared.entries),
                    )
                }
                OutgoingContent::Text(body) => {
                    check_text_file(&name, &body)?;
                    let size = body.len() as u64;
                    (Source::Bytes(body.into_bytes().into()), size, None)
                }
                OutgoingContent::Image(bytes) => {
                    ensure!(valid_name(&name), "Invalid image file name");
                    let size = bytes.len() as u64;
                    (Source::Bytes(bytes), size, None)
                }
            };
            files.push(Entry { name, size, folder });
            sources.push(source);
        }
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.available && !busy(&state) && (!has_folders || state.folders_supported),
            "Transfer unavailable or busy"
        );
        let id = network::nonce()?;
        let mut batch = Batch::new(id, files, Some(sources), DEFAULT_FILE_OFFER_TIMEOUT)?;
        batch.resume = state.resume;
        self.send_offer(&mut state, batch, timeout_secs, custom_offer_timeout)?;
        Ok(id)
    }

    pub(crate) fn retry(&self, id: Id, timeout_secs: u16) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(state.available && !busy(&state), "Transfer unavailable or busy");
        let prior = state.previous(id).filter(|batch| batch.view.retryable)
            .ok_or_else(|| anyhow::anyhow!("Transfer is no longer retryable"))?;
        ensure!(state.folders_supported || prior.files.iter().all(|file| file.folder.is_none()),
            "Peer does not support folders");
        let mut batch = Batch::new(id, prior.files.clone(), None, DEFAULT_FILE_OFFER_TIMEOUT)?;
        batch.view.attempt = network::nonce()?;
        batch.sources = prior.sources.clone();
        batch.view.incoming = false;
        batch.view.status = TransferStatus::Waiting;
        batch.resume = state.resume;
        let custom = state.custom_offer_timeout;
        self.send_offer(&mut state, batch, timeout_secs, custom)
    }

    fn send_offer(&self, state: &mut State, mut batch: Batch, timeout_secs: u16, custom: bool) -> Result<()> {
        let negotiated = (custom && state.custom_offer_timeout && timeout_secs != DEFAULT_FILE_OFFER_TIMEOUT)
            .then_some(timeout_secs);
        let offer = Message::Offer {
            id: batch.view.attempt,
            files: batch.files.clone(),
            timeout_secs: negotiated,
            resume: batch.resume,
            resume_id: (batch.resume && batch.view.attempt != batch.view.id).then_some(batch.view.id),
        };
        ensure!(serde_json::to_vec(&offer)?.len() <= MESSAGE_LIMIT, "Transfer manifest is too large");
        batch.deadline = Instant::now() + Duration::from_secs(negotiated.unwrap_or(DEFAULT_FILE_OFFER_TIMEOUT).into());
        self.send.try_send(offer)?;
        state.activate(batch);
        Ok(())
    }

    pub(crate) fn decide(&self, id: Id, destination: Option<ReceiveDestination>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let batch = state.batch.as_mut().filter(|batch| batch.view.id == id && batch.view.status.pending())
            .ok_or_else(|| anyhow::anyhow!("Request no longer available"))?;
        ensure!(
            batch.view.status == TransferStatus::Offered && Instant::now() < batch.deadline,
            "Request no longer available"
        );
        let accepted = destination.is_some();
        self.send.try_send(Message::Decision { id: batch.view.attempt, accepted })?;
        batch.view.destination = destination.as_ref().map(|directory| directory.path.clone());
        batch.destination = destination;
        Self::apply_decision(batch, accepted);
        Ok(())
    }

    pub(crate) fn cancel(&self, id: Id) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let batch = state.batch.as_mut().filter(|batch| batch.view.id == id && batch.view.status.pending())
            .ok_or_else(|| anyhow::anyhow!("Transfer no longer available"))?;
        batch.finish(TransferStatus::Cancelled);
        self.send.try_send(Message::Cancel { id: batch.view.attempt, failed: false })?;
        Ok(())
    }

    fn apply_decision(batch: &mut Batch, accepted: bool) {
        if accepted {
            batch.view.status = TransferStatus::Transferring;
            batch.deadline = Instant::now() + DATA_TIMEOUT;
        } else {
            batch.finish(TransferStatus::Rejected);
        }
    }

    fn message(&self, message: Message) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        match message {
            Message::Offer { id, files, timeout_secs, resume, resume_id } => {
                let timeout_secs = timeout_secs
                    .filter(|_| state.custom_offer_timeout)
                    .unwrap_or(DEFAULT_FILE_OFFER_TIMEOUT);
                let batch = if FILE_OFFER_TIMEOUTS.contains(&timeout_secs)
                    && (state.folders_supported || files.iter().all(|file| file.folder.is_none()))
                {
                    Batch::new(id, files, None, timeout_secs).ok()
                } else {
                    None
                };
                match batch {
                    Some(mut batch) if !busy(&state) && state.previous(id).is_none() => {
                        batch.resume = resume;
                        if let Some(prior_id) = resume_id.filter(|prior_id| resume && state.previous(*prior_id).is_some_and(|prior| prior.view.incoming && prior.files == batch.files)) {
                            batch.view.id = prior_id;
                            batch.view.destination = state.previous(prior_id).and_then(|prior| prior.view.destination.clone());
                        }
                        let transfer_id = batch.view.id;
                        if batch.resume {
                            batch.checkpoint = state.previous(transfer_id)
                                .filter(|prior| prior.view.incoming && prior.files == batch.files)
                                .and_then(|prior| prior.checkpoint.clone())
                                .or_else(|| Some(Arc::new(tokio::sync::Mutex::new(Checkpoint::default()))));
                        }
                        state.activate(batch);
                        drop(state);
                        let automatic = self.auto_receive.as_ref().and_then(|resolve| resolve())
                            .map(|directory| {
                                let state = self.state.lock().unwrap();
                                state.batch.as_ref().filter(|batch| batch.view.attempt == id)
                                    .and_then(|batch| batch.view.destination.clone())
                                    .map_or(directory, |path| ReceiveDestination { path, create_missing: false })
                            })
                            .is_some_and(|directory| self.decide(transfer_id, Some(directory)).is_ok());
                        if let Some(incoming) = &self.incoming {
                            incoming(automatic);
                        }
                    }
                    _ => self.send.try_send(Message::Decision {
                        id,
                        accepted: false,
                    })?,
                }
            }
            Message::Decision { id, accepted } => {
                if let Some(batch) = matching(&mut state, id).filter(|batch| {
                    batch.view.status == TransferStatus::Waiting && Instant::now() < batch.deadline
                }) {
                    Self::apply_decision(batch, accepted);
                    if accepted {
                        if self.host {
                            self.start.try_send(id)?;
                        } else {
                            self.send.try_send(Message::Ready { id })?;
                        }
                    }
                }
            }
            Message::Ready { id } => {
                if self.host
                    && matching(&mut state, id).is_some_and(|batch| {
                        batch.view.incoming
                            && batch.view.status == TransferStatus::Transferring
                            && !batch.claimed
                    })
                {
                    self.start.try_send(id)?;
                }
            }
            Message::Cancel { id, failed } => {
                if let Some(batch) = matching(&mut state, id) {
                    batch.finish(if failed { TransferStatus::Failed } else { TransferStatus::Cancelled });
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn expire(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(batch) = state.batch.as_mut().filter(|batch| {
            batch.view.status.pending() && !batch.claimed && Instant::now() >= batch.deadline
        }) {
            let status = if batch.view.status == TransferStatus::Transferring {
                TransferStatus::Failed
            } else {
                TransferStatus::Expired
            };
            batch.finish(status);
        }
    }

    pub(crate) fn fail(&self, id: Id) {
        let mut state = self.state.lock().unwrap();
        let failed = state.resume;
        if let Some(batch) = state.batch.as_mut().filter(|batch| batch.view.attempt == id) {
            if batch.view.status.pending() {
                batch.finish(TransferStatus::Failed);
            }
            if batch.view.status == TransferStatus::Failed {
                let _ = self.send.try_send(Message::Cancel { id, failed });
            }
        }
    }

    pub(crate) async fn transfer<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        id: Id,
        read: &mut Receiver<R>,
        write: &mut W,
    ) -> Result<()> {
        let (files, sources, destination, resume, checkpoint, mut cancelled) = {
            let mut state = self.state.lock().unwrap();
            let batch = matching(&mut state, id)
                .filter(|batch| batch.view.status == TransferStatus::Transferring && !batch.claimed)
                .ok_or_else(|| anyhow::anyhow!("Transfer was not accepted"))?;
            batch.claimed = true;
            (
                batch.files.clone(),
                batch.sources.clone(),
                batch.destination.take(),
                batch.resume,
                batch.checkpoint.clone(),
                batch.cancel.subscribe(),
            )
        };
        let started = Instant::now();
        let mut transferred = 0;
        let mut progress = |update| {
            if let Some(batch) = matching(&mut self.state.lock().unwrap(), id) {
                match update {
                    FileProgress::Bytes(n) => {
                        batch.view.bytes += n;
                        transferred += n;
                        let elapsed = started.elapsed().as_secs_f64();
                        if elapsed > 0.0 {
                            batch.view.bytes_per_second = (transferred as f64 / elapsed) as u64;
                        }
                    }
                    FileProgress::Reused(n) => batch.view.bytes += n,
                    FileProgress::Completed => batch.view.completed_files += 1,
                }
            }
        };
        let exchange = async {
            if let Some(sources) = sources {
                send_files(&files, &sources, read, write, &mut progress, resume).await
            } else {
                let destination = destination.ok_or_else(|| anyhow::anyhow!("Missing receive destination"))?;
                let mut checkpoint = match &checkpoint {
                    Some(checkpoint) => Some(checkpoint.lock().await),
                    None => None,
                };
                receive_files(&destination.path, destination.create_missing, &files, read, write, &mut progress, checkpoint.as_deref_mut()).await
            }
        };
        let result = tokio::select! {
            biased;
            _ = cancelled.wait_for(|value| *value) => return Ok(()),
            result = exchange => result,
        };
        if let Some(batch) = matching(&mut self.state.lock().unwrap(), id) {
            batch.finish(if result.is_ok() {
                TransferStatus::Complete
            } else {
                TransferStatus::Failed
            });
        }
        result
    }
}

fn busy(state: &State) -> bool {
    state
        .batch
        .as_ref()
        .is_some_and(|batch| batch.view.status.pending())
}

fn matching(state: &mut State, id: Id) -> Option<&mut Batch> {
    state
        .batch
        .as_mut()
        .filter(|batch| batch.view.attempt == id && batch.view.status.pending())
}

fn validate_entries(files: &[Entry]) -> Result<u64> {
    ensure!(
        (1..=FILE_LIMIT).contains(&files.len()),
        "Invalid file count"
    );
    let mut remaining = FOLDER_ENTRY_LIMIT;
    files.iter().try_fold(0u64, |total, entry| {
        ensure!(valid_name(&entry.name), "Invalid file name");
        if let Some(folder) = &entry.folder {
            ensure!(folder.len() <= remaining, "Too many folder entries");
            remaining -= folder.len();
            ensure!(
                validate_folder(folder)? == entry.size,
                "Invalid folder size"
            );
        }
        total
            .checked_add(entry.size)
            .ok_or_else(|| anyhow::anyhow!("Invalid total size"))
    })
}

fn validate_folder(entries: &[FolderEntry]) -> Result<u64> {
    let mut paths = HashMap::new();
    entries.iter().try_fold(0u64, |total, item| {
        ensure!(
            (1..=FOLDER_DEPTH_LIMIT).contains(&item.path.len())
                && item.path.iter().all(|name| valid_name(name))
                && item
                    .path
                    .iter()
                    .map(|name| name.encode_utf16().count() + 1)
                    .sum::<usize>()
                    <= FOLDER_PATH_LIMIT,
            "Invalid folder path"
        );
        let parent = &item.path[..item.path.len() - 1];
        ensure!(
            parent.is_empty() || paths.get(parent) == Some(&true),
            "Missing parent directory"
        );
        ensure!(
            paths
                .insert(item.path.as_slice(), item.size.is_none())
                .is_none(),
            "Duplicate folder path"
        );
        total
            .checked_add(item.size.unwrap_or(0))
            .ok_or_else(|| anyhow::anyhow!("Invalid folder size"))
    })
}

fn scan_folder(root: &Path, limit: usize) -> Result<Folder> {
    let mut folder = Folder {
        entries: Vec::new(),
        sources: Vec::new(),
        size: 0,
    };
    let mut pending = vec![(root.to_owned(), Vec::new(), 0)];
    while let Some((directory, prefix, prefix_len)) = pending.pop() {
        ensure!(
            regular_directory(&fs::symlink_metadata(&directory)?),
            "Folder changed"
        );
        for child in fs::read_dir(directory)? {
            ensure!(folder.entries.len() < limit, "Too many folder entries");
            let child = child?;
            let name = child
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid folder item name"))?;
            let path_len = prefix_len + name.encode_utf16().count() + 1;
            ensure!(
                valid_name(&name)
                    && prefix.len() < FOLDER_DEPTH_LIMIT
                    && path_len <= FOLDER_PATH_LIMIT,
                "Invalid folder item path"
            );
            let mut path = prefix.clone();
            path.push(name);
            let local_path = child.path();
            let metadata = fs::symlink_metadata(&local_path)?;
            let size = if regular_directory(&metadata) {
                pending.push((local_path, path.clone(), path_len));
                None
            } else {
                ensure!(
                    regular_file(&metadata),
                    "Folder contains a link or unsupported item"
                );
                let size = metadata.len();
                folder.size = folder
                    .size
                    .checked_add(size)
                    .ok_or_else(|| anyhow::anyhow!("Invalid folder size"))?;
                folder.sources.push(FileSource {
                    path: local_path,
                    modified: metadata.modified()?,
                });
                Some(size)
            };
            folder.entries.push(FolderEntry { path, size });
        }
    }
    Ok(folder)
}

pub fn valid_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    !reserved
        && !name.is_empty()
        && name.encode_utf16().count() <= 255
        && !name.ends_with(['.', ' '])
        && !name.contains(|c: char| c.is_control() || "<>:\"/\\|?*".contains(c))
}

fn inspect_file(path: &Path) -> Result<fs::Metadata> {
    ensure!(path.is_absolute(), "File path must be absolute");
    let info = fs::symlink_metadata(path)?;
    ensure!(regular_file(&info), "Only regular files can be sent");
    Ok(info)
}

fn regular_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && !is_link(metadata)
}

fn regular_directory(metadata: &fs::Metadata) -> bool {
    metadata.is_dir() && !is_link(metadata)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.is_symlink()
}

#[cfg(windows)]
fn downloads() -> Result<PathBuf> {
    windows::downloads()
}

#[cfg(not(windows))]
fn downloads() -> Result<PathBuf> {
    bail!("File receiving is available on Windows")
}

async fn data<R: AsyncRead + Unpin>(read: &mut Receiver<R>) -> Result<Vec<u8>> {
    timeout(DATA_TIMEOUT, read.frame()).await?
}

enum FileProgress {
    Bytes(u64),
    Reused(u64),
    Completed,
}

enum OpenSource<'a> {
    File { file: File, modified: SystemTime },
    Bytes(Cursor<&'a [u8]>),
}

impl<'a> OpenSource<'a> {
    fn file(source: &FileSource) -> Result<Self> {
        Ok(Self::File {
            file: disk(|| open_source(&source.path))?,
            modified: source.modified,
        })
    }

    fn check(&self, size: u64) -> Result<()> {
        if let Self::File { file, modified } = self {
            disk(|| {
                let info = file.metadata()?;
                ensure!(
                    regular_file(&info) && info.len() == size && info.modified()? == *modified,
                    "Source file changed"
                );
                Ok(())
            })?;
        }
        Ok(())
    }

    fn rewind(&mut self) -> std::io::Result<()> {
        match self {
            Self::File { file, .. } => disk(|| file.seek(SeekFrom::Start(0))).map(|_| ()),
            Self::Bytes(body) => body.rewind(),
        }
    }

    fn read_exact(&mut self, buffer: &mut [u8]) -> std::io::Result<()> {
        match self {
            Self::File { file, .. } => disk(|| file.read_exact(buffer)),
            Self::Bytes(body) => body.read_exact(buffer),
        }
    }
}

async fn send_files<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    files: &[Entry],
    sources: &[Source],
    read: &mut Receiver<R>,
    write: &mut W,
    progress: &mut impl FnMut(FileProgress),
    resume: bool,
) -> Result<()> {
    let mut buffer = vec![0; CHUNK];
    let completed = if resume {
        let index = u64::from_be_bytes(data(read).await?.try_into()
            .map_err(|_| anyhow::anyhow!("Invalid resume index"))?);
        ensure!(index <= files.len() as u64, "Invalid resume index");
        index as usize
    } else { 0 };
    for entry in &files[..completed] {
        progress(FileProgress::Reused(entry.size));
        progress(FileProgress::Completed);
    }
    for (entry, source) in files.iter().zip(sources).skip(completed) {
        match source {
            Source::File(source) => {
                send_file(
                    OpenSource::file(source)?,
                    entry.size,
                    &mut buffer,
                    read,
                    write,
                    progress,
                    resume,
                )
                .await?;
            }
            Source::Bytes(body) => {
                let source = OpenSource::Bytes(Cursor::new(body.as_ref()));
                send_file(source, entry.size, &mut buffer, read, write, progress, resume).await?;
            }
            Source::Folder { root, files } => {
                let manifest = entry.folder.as_ref().expect("Folder source has a manifest");
                let sizes = manifest.iter().filter_map(|item| item.size);
                for (size, source) in sizes.zip(files) {
                    // Recheck the selected tree before opening each file in case it changed after the offer.
                    disk(|| check_folder_parents(root, &source.path))?;
                    send_file(
                        OpenSource::file(source)?,
                        size,
                        &mut buffer,
                        read,
                        write,
                        progress,
                    resume,
                    )
                    .await?;
                }
                ensure!(
                    data(read).await? == [1],
                    "Receiver did not confirm the folder"
                );
            }
        }
        progress(FileProgress::Completed);
    }
    Ok(())
}

fn check_folder_parents(root: &Path, path: &Path) -> Result<()> {
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|parent| parent.starts_with(root))
    {
        ensure!(
            regular_directory(&fs::symlink_metadata(parent)?),
            "Source folder changed"
        );
    }
    Ok(())
}

async fn send_file<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut source: OpenSource<'_>,
    size: u64,
    buffer: &mut [u8],
    read: &mut Receiver<R>,
    write: &mut W,
    progress: &mut impl FnMut(FileProgress),
    resume: bool,
) -> Result<()> {
    source.check(size)?;
    let mut remaining = size;
    let mut hash = Sha256::new();
    if resume {
        let request = resume_frame(read).await?;
        ensure!(request.len() == 40, "Invalid resume checkpoint");
        let offset = u64::from_be_bytes(request[..8].try_into()?);
        ensure!(offset <= size, "Resume offset exceeds offered size");
        hash = hash_prefix(&mut source, offset, buffer, write).await?;
        if hash.clone().finalize()[..] == request[8..] {
            remaining -= offset;
            progress(FileProgress::Reused(offset));
            network::send_frame(write, &[1]).await?;
        } else {
            source.rewind()?;
            hash = Sha256::new();
            network::send_frame(write, &[0]).await?;
        }
    }
    while remaining > 0 {
        let size = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..size])?;
        hash.update(&buffer[..size]);
        network::send_frame(write, &buffer[..size]).await?;
        progress(FileProgress::Bytes(size as u64));
        remaining -= size as u64;
        tokio::task::yield_now().await;
    }
    source.check(size)?;
    network::send_frame(write, &hash.finalize()).await?;
    ensure!(
        data(read).await? == [1],
        "Receiver did not confirm the file"
    );
    Ok(())
}

fn open_source(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Disallow writers and replacement while reading. Inspect reparse points themselves.
        options.share_mode(1).custom_flags(0x0020_0000);
    }
    Ok(options.open(path)?)
}

struct Partial {
    path: PathBuf,
    directory: bool,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if self.directory {
            let _ = fs::remove_dir_all(&self.path);
        } else {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Default)]
struct Checkpoint {
    directory: PathBuf,
    completed: usize,
    partial: Option<Partial>,
}

async fn receive_files<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    directory: &Path,
    create_missing: bool,
    files: &[Entry],
    read: &mut Receiver<R>,
    write: &mut W,
    progress: &mut impl FnMut(FileProgress),
    checkpoint: Option<&mut Checkpoint>,
) -> Result<()> {
    let directory = disk(|| {
        if create_missing {
            fs::create_dir_all(directory)?;
        }
        fs::canonicalize(directory)
    })?;
    let resume = checkpoint.is_some();
    let mut temporary = Checkpoint::default();
    let checkpoint = checkpoint.unwrap_or(&mut temporary);
    if checkpoint.directory != directory {
        *checkpoint = Checkpoint { directory: directory.clone(), ..Checkpoint::default() };
    }
    if resume {
        network::send_frame(write, &(checkpoint.completed as u64).to_be_bytes()).await?;
    }
    for entry in &files[..checkpoint.completed] {
        progress(FileProgress::Reused(entry.size));
        progress(FileProgress::Completed);
    }
    for entry in &files[checkpoint.completed..] {
        if checkpoint.partial.is_none() {
            let path = directory.join(format!(".yo-desk-{}.part", hex::encode(network::nonce()?)));
            let directory = entry.folder.is_some();
            if directory {
                disk(|| fs::create_dir(&path))?;
            }
            checkpoint.partial = Some(Partial { path, directory });
        }
        let partial = checkpoint.partial.as_ref().expect("Partial was created");
        if let Some(folder) = &entry.folder {
            for item in folder {
                let target = item.path.iter().fold(partial.path.clone(), |path, name| path.join(name));
                disk(|| check_folder_parents(&partial.path, &target))?;
                if let Some(size) = item.size {
                    receive_file(&target, size, read, write, progress, resume).await?;
                    network::send_frame(write, &[1]).await?;
                } else {
                    disk(|| match fs::create_dir(&target) {
                        Ok(()) => Ok(()),
                        Err(error) if resume && error.kind() == std::io::ErrorKind::AlreadyExists => {
                            ensure!(regular_directory(&fs::symlink_metadata(&target)?), "Partial folder changed");
                            Ok(())
                        }
                        Err(error) => Err(error.into()),
                    })?;
                }
                tokio::task::yield_now().await;
            }
        } else {
            receive_file(&partial.path, entry.size, read, write, progress, resume).await?;
        }
        tokio::task::yield_now().await;
        disk(|| publish(partial, &directory, &entry.name))?;
        checkpoint.partial = None;
        checkpoint.completed += 1;
        progress(FileProgress::Completed);
        network::send_frame(write, &[1]).await?;
    }
    Ok(())
}

fn open_partial(path: &Path, allow_existing: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0).custom_flags(0x0020_0000);
    }
    match fs::symlink_metadata(path) {
        Ok(info) if allow_existing => ensure!(regular_file(&info), "Partial file changed"),
        Ok(_) => bail!("Partial file already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => { options.create_new(true); }
        Err(error) => return Err(error.into()),
    }
    let file = options.open(path)?;
    ensure!(regular_file(&file.metadata()?), "Partial file changed");
    Ok(file)
}

async fn resume_frame<R: AsyncRead + Unpin>(read: &mut Receiver<R>) -> Result<Vec<u8>> {
    loop {
        let frame = data(read).await?;
        if frame != [2] {
            return Ok(frame);
        }
    }
}

async fn hash_prefix<W: AsyncWrite + Unpin>(
    reader: &mut OpenSource<'_>,
    mut remaining: u64,
    buffer: &mut [u8],
    write: &mut W,
) -> Result<Sha256> {
    let mut hash = Sha256::new();
    let mut last_signal = Instant::now();
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        reader.read_exact(&mut buffer[..count])?;
        hash.update(&buffer[..count]);
        remaining -= count as u64;
        if last_signal.elapsed() >= DATA_TIMEOUT / 3 {
            network::send_frame(write, &[2]).await?;
            last_signal = Instant::now();
        }
        tokio::task::yield_now().await;
    }
    Ok(hash)
}

async fn receive_file<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    path: &Path,
    size: u64,
    read: &mut Receiver<R>,
    write: &mut W,
    progress: &mut impl FnMut(FileProgress),
    resume: bool,
) -> Result<()> {
    let mut file = disk(|| open_partial(path, resume))?;
    let mut remaining = size;
    let mut hash = Sha256::new();
    if resume {
        let info = disk(|| file.metadata())?;
        let offset = info.len().min(size);
        let mut reader = OpenSource::File { file, modified: info.modified()? };
        hash = hash_prefix(&mut reader, offset, &mut vec![0; CHUNK], write).await?;
        let OpenSource::File { file: opened, .. } = reader else { unreachable!() };
        file = opened;
        let mut request = [0; 40];
        request[..8].copy_from_slice(&offset.to_be_bytes());
        request[8..].copy_from_slice(&hash.clone().finalize());
        network::send_frame(write, &request).await?;
        match resume_frame(read).await?.as_slice() {
            [1] => {
                if info.len() != offset {
                    disk(|| file.set_len(offset))?;
                }
                remaining -= offset;
                progress(FileProgress::Reused(offset));
            }
            [0] => {
                disk(|| {
                    file.set_len(0)?;
                    file.rewind()
                })?;
                hash = Sha256::new();
            }
            _ => bail!("Invalid resume response"),
        }
    }
    while remaining > 0 {
        let bytes = data(read).await?;
        ensure!(bytes.len() as u64 <= remaining, "File exceeds offered size");
        disk(|| file.write_all(&bytes))?;
        hash.update(&bytes);
        remaining -= bytes.len() as u64;
        progress(FileProgress::Bytes(bytes.len() as u64));
        tokio::task::yield_now().await;
    }
    ensure!(
        data(read).await?.as_slice() == &hash.finalize()[..],
        "File checksum mismatch"
    );
    disk(|| file.sync_all())?;
    Ok(())
}

fn disk<T>(work: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(work)
}

fn publish(partial: &Partial, directory: &Path, name: &str) -> Result<()> {
    let path = Path::new(name);
    for number in 0..10_000 {
        let candidate = if number == 0 {
            name.to_owned()
        } else {
            let suffix = format!(" ({number})");
            let ext = (!partial.directory)
                .then(|| path.extension())
                .flatten()
                .and_then(|ext| ext.to_str())
                .map_or(String::new(), |ext| format!(".{ext}"));
            let ext = if ext.encode_utf16().count() + suffix.len() >= 255 {
                String::new()
            } else {
                ext
            };
            let mut remaining = 255 - ext.encode_utf16().count() - suffix.len();
            let stem: String = (!partial.directory)
                .then(|| path.file_stem())
                .flatten()
                .and_then(|stem| stem.to_str())
                .unwrap_or(name)
                .chars()
                .take_while(|c| {
                    let len = c.len_utf16();
                    if len > remaining {
                        return false;
                    }
                    remaining -= len;
                    true
                })
                .collect();
            format!("{stem}{suffix}{ext}")
        };
        let destination = directory.join(candidate);
        if fs::symlink_metadata(&destination).is_ok() {
            continue;
        }
        #[cfg(windows)]
        let result = windows::publish(&partial.path, &destination);
        #[cfg(not(windows))]
        let result = if partial.directory {
            // Reserve the destination before renaming, as rename can replace an empty directory.
            fs::create_dir(&destination).and_then(|()| {
                fs::rename(&partial.path, &destination).inspect_err(|_| {
                    let _ = fs::remove_dir(&destination);
                })
            })
        } else {
            fs::hard_link(&partial.path, &destination)
        };
        match result {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    bail!("No available file name")
}

#[derive(Clone, Default)]
struct ClipboardInput {
    gate: Option<(u64, u64)>,
    text: Option<(u64, Arc<str>)>,
}

enum ClipboardUpdate {
    Text { gate: (u64, u64), text: String },
    TooLarge,
    Unavailable,
}

#[derive(Default)]
struct ClipboardSync {
    local: (bool, u64),
    remote: (bool, u64),
    serial: u64,
}

impl ClipboardSync {
    fn gate(&self) -> Option<(u64, u64)> {
        (self.local.0 && self.remote.0).then_some((self.local.1, self.remote.1))
    }

    fn settings(&self) -> Message {
        Message::Settings {
            clipboard: self.local.0,
            epoch: self.local.1,
            folders: true,
            custom_offer_timeout: true,
            resume: true,
        }
    }

    fn send_text(&self, text: String) -> Message {
        Message::Clipboard {
            text,
            epoch: self.local.1,
            target: self.remote.1,
        }
    }
}

impl Sharing {
    pub(crate) async fn run<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        link: &Link,
        outgoing: mpsc::Receiver<Message>,
        read: &mut Receiver<R>,
        write: &mut W,
    ) -> Result<()> {
        let (clipboard, clipboard_input) = watch::channel(ClipboardInput::default());
        let (updates, clipboard_updates) = mpsc::channel(16);
        #[cfg(windows)]
        windows::spawn(clipboard_input, updates, self.clipboard.clone());
        #[cfg(not(windows))]
        let _worker = (clipboard_input, updates);
        self.run_messages(link, outgoing, read, write, clipboard, clipboard_updates)
            .await
    }

    async fn run_messages<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        link: &Link,
        mut outgoing: mpsc::Receiver<Message>,
        read: &mut Receiver<R>,
        write: &mut W,
        clipboard: watch::Sender<ClipboardInput>,
        mut clipboard_updates: mpsc::Receiver<ClipboardUpdate>,
    ) -> Result<()> {
        read.set_limit(MESSAGE_LIMIT);
        let mut sync = ClipboardSync {
            local: *self.clipboard.lock().unwrap(),
            ..ClipboardSync::default()
        };
        link.send.try_send(sync.settings())?;
        let mut ticks = tokio::time::interval(Duration::from_millis(20));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let writer = async {
            while let Some(message) = outgoing.recv().await {
                if let Message::Clipboard { epoch, .. } = &message {
                    if *self.clipboard.lock().unwrap() != (true, *epoch) {
                        continue;
                    }
                }
                network::send_bounded(write, &serde_json::to_vec(&message)?, MESSAGE_LIMIT).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let reader = async {
            loop {
                tokio::select! {
                    _ = ticks.tick() => {
                        link.expire();
                        let setting = *self.clipboard.lock().unwrap();
                        if setting != sync.local {
                            sync.local = setting;
                            update_gate(link, &clipboard, sync.gate());
                            link.send.try_send(sync.settings())?;
                        }
                    }
                    Some(update) = clipboard_updates.recv() => {
                        match update {
                            ClipboardUpdate::Text { gate, text }
                                if sync.gate() == Some(gate) && *self.clipboard.lock().unwrap() == sync.local =>
                            {
                                if link.host {
                                    apply_text(&clipboard, &mut sync, &text);
                                }
                                link.send.try_send(sync.send_text(text))?;
                            }
                            ClipboardUpdate::TooLarge | ClipboardUpdate::Unavailable => {
                                let mut state = link.state.lock().unwrap();
                                state.clipboard_notice = state.clipboard_notice.wrapping_add(1);
                                state.clipboard_too_large = matches!(update, ClipboardUpdate::TooLarge);
                            }
                            _ => {}
                        }
                    }
                    frame = read.frame() => {
                        match serde_json::from_slice::<Message>(&frame?)? {
                            Message::Settings { clipboard: enabled, epoch, folders, custom_offer_timeout, resume } => {
                                {
                                    let mut state = link.state.lock().unwrap();
                                    state.folders_supported = folders;
                                    state.custom_offer_timeout = custom_offer_timeout;
                                    state.resume = resume;
                                }
                                sync.remote = (enabled, epoch);
                                update_gate(link, &clipboard, sync.gate());
                            }
                            Message::Clipboard { text, epoch, target } => {
                                if text.len() <= TEXT_LIMIT && !text.contains('\0')
                                    && sync.gate() == Some((target, epoch))
                                    && *self.clipboard.lock().unwrap() == sync.local
                                {
                                    apply_text(&clipboard, &mut sync, &text);
                                    // The host sends the same ordered stream to the peer, including its own proposals.
                                    if link.host {
                                        link.send.try_send(sync.send_text(text))?;
                                    }
                                }
                            }
                            message => link.message(message)?,
                        }
                    }
                }
            }
        };
        tokio::select! {
            result = writer => result,
            result = reader => result,
        }
    }
}

fn update_gate(link: &Link, input: &watch::Sender<ClipboardInput>, gate: Option<(u64, u64)>) {
    input.send_if_modified(|input| {
        if input.gate == gate {
            return false;
        }
        *input = ClipboardInput { gate, text: None };
        true
    });
    link.state.lock().unwrap().clipboard_active = gate.is_some();
}

fn apply_text(input: &watch::Sender<ClipboardInput>, sync: &mut ClipboardSync, text: &str) {
    sync.serial = sync.serial.wrapping_add(1);
    input.send_modify(|input| input.text = Some((sync.serial, Arc::from(text))));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "yo-desk-files-{}",
                hex::encode(network::nonce().unwrap())
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn file_names_cannot_escape_the_destination() {
        for name in [
            "",
            ".",
            "..",
            "../a",
            "C:file",
            "t\\a",
            "CON.txt",
            "LPT²",
            "x. ",
            "file:stream",
            "x\u{0007}",
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
        for name in ["你好.txt", "hello world", ".gitignore", "report (3).txt"] {
            assert!(valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn folder_manifests_require_safe_paths_and_declared_parents() {
        let item = |path: &[&str], size| FolderEntry {
            path: path.iter().map(|name| (*name).to_owned()).collect(),
            size,
        };
        for path in [
            vec![],
            vec!["..", "escape"],
            vec!["C:", "escape"],
            vec!["nested/escape"],
            vec!["nested\\escape"],
            vec!["missing-parent", "file"],
        ] {
            assert!(validate_folder(&[item(&path, Some(1))]).is_err());
        }
        assert!(validate_folder(&[item(&["x"], Some(1)), item(&["x", "child"], Some(1))]).is_err());
        assert!(validate_folder(&[item(&["x"], None), item(&["x"], Some(1))]).is_err());
        assert_eq!(
            validate_folder(&[item(&["x"], None), item(&["x", "child"], Some(2))]).unwrap(),
            2
        );
    }

    #[test]
    fn folder_offers_require_peer_support_and_legacy_file_offers_still_decode() {
        let old = br#"{"type":"settings","clipboard":false,"epoch":0}"#;
        assert!(matches!(
            serde_json::from_slice::<Message>(old).unwrap(),
            Message::Settings { folders: false, .. }
        ));
        let old = br#"{"name":"old.txt","size":3}"#;
        let entry: Entry = serde_json::from_slice(old).unwrap();
        assert!(entry.folder.is_none());
        assert_eq!(serde_json::to_vec(&entry).unwrap(), old);

        let root = Fixture::new();
        let sharing = Sharing::default();
        let (link, mut messages) = sharing.open(true, [0; 32], mpsc::channel(1).0, None);
        let folder = OutgoingFile::new(root.0.clone()).unwrap();
        assert!(link.0.offer(vec![folder.clone()], DEFAULT_FILE_OFFER_TIMEOUT).is_err());
        assert!(messages.try_recv().is_err());
        link.0.state.lock().unwrap().folders_supported = true;
        link.0.offer(vec![folder], DEFAULT_FILE_OFFER_TIMEOUT).unwrap();
        let Message::Offer { files, .. } = messages.try_recv().unwrap() else {
            panic!("Expected a folder offer")
        };
        assert!(files[0].folder.as_ref().unwrap().is_empty());
        assert_eq!(files[0].size, 0);
    }

    #[test]
    fn confirmation_timeout_is_negotiated_and_legacy_defaults_to_one_minute() {
        let outgoing = Sharing::default();
        let incoming = Sharing::default();
        let (sender, mut offers) = outgoing.open(true, [0; 32], mpsc::channel(1).0, None);
        let (receiver, _) = incoming.open(false, [0; 32], mpsc::channel(1).0, None);
        let file = || OutgoingFile::text("notes.txt".into(), "notes".into()).unwrap();
        for (supported, expected) in [(false, 60), (true, 300)] {
            sender.0.state.lock().unwrap().custom_offer_timeout = supported;
            receiver.0.state.lock().unwrap().custom_offer_timeout = supported;
            sender.0.offer(vec![file()], 300).unwrap();
            let message = offers.try_recv().unwrap();
            let encoded = serde_json::to_string(&message).unwrap();
            assert_eq!(encoded.contains("timeout_secs"), supported);
            receiver.0.message(serde_json::from_str(&encoded).unwrap()).unwrap();
            for sharing in [&outgoing, &incoming] {
                let transfer = sharing.view().transfer.unwrap();
                let remaining = transfer.confirmation_secs_remaining.unwrap();
                assert!((expected - 1..=expected).contains(&remaining));
                let link = sharing.link().unwrap();
                link.state.lock().unwrap().batch.as_mut().unwrap().deadline = Instant::now();
                link.expire();
                assert!(link.decide(transfer.id, None).is_err());
                let expired = sharing.view().transfer.unwrap();
                assert_eq!(expired.status, TransferStatus::Expired);
                assert_eq!(expired.confirmation_secs_remaining, None);
            }
        }
    }

    #[test]
    fn text_file_offers_use_file_metadata_and_release_expired_content() {
        let name = "文字.txt";
        let valid = "中".repeat(TEXT_FILE_LIMIT / 3);
        let oversized = valid.clone() + "第三";
        assert!(OutgoingFile::text(name.into(), oversized).is_err());
        assert!(OutgoingFile::text("NUL.txt".into(), valid.clone()).is_err());
        assert!(OutgoingFile::text("notes.md".into(), valid.clone()).is_err());
        assert!(OutgoingFile::text(name.into(), String::new()).is_err());

        let sharing = Sharing::default();
        let (connection, mut messages) = sharing.open(true, [0; 32], mpsc::channel(1).0, None);
        let size = valid.len() as u64;
        connection.0.offer(vec![OutgoingFile::text(name.into(), valid).unwrap()], DEFAULT_FILE_OFFER_TIMEOUT).unwrap();
        let Message::Offer { id, files, .. } = messages.try_recv().unwrap() else { panic!("Expected a file offer") };
        assert_eq!(files[0].name, name);
        assert_eq!(files[0].size, size);
        connection.0.state.lock().unwrap().batch.as_mut().unwrap().deadline = Instant::now();
        connection.0.expire();
        assert!(connection.0.decide(id, None).is_err());
        let state = connection.0.state.lock().unwrap();
        let batch = state.batch.as_ref().unwrap();
        assert_eq!(batch.view.status, TransferStatus::Expired);
        assert!(batch.sources.is_none());
    }

    #[test]
    fn failed_batch_survives_reconnect_and_retry_uses_a_new_attempt() {
        let sharing = Sharing::default();
        let (connection, _initial_messages) = sharing.open(true, [1; 32], mpsc::channel(1).0, None);
        let id = connection.0.offer(
            vec![OutgoingFile::text("note.txt".into(), "hello".into()).unwrap()],
            DEFAULT_FILE_OFFER_TIMEOUT,
        ).unwrap();
        drop(connection);

        let (connection, mut messages) = sharing.open(true, [1; 32], mpsc::channel(1).0, None);
        assert!(sharing.view().transfer.is_none());
        assert_eq!(sharing.view().history[0].status, TransferStatus::Failed);
        connection.0.state.lock().unwrap().resume = true;
        connection.0.retry(id, DEFAULT_FILE_OFFER_TIMEOUT).unwrap();
        let Message::Offer { id: attempt, resume_id, .. } = messages.try_recv().unwrap() else {
            panic!("Expected retry offer");
        };
        assert_ne!(attempt, id);
        assert_eq!(resume_id, Some(id));
        connection.0.message(Message::Cancel { id, failed: true }).unwrap();
        assert_eq!(sharing.view().transfer.unwrap().status, TransferStatus::Waiting);
        let (_other_peer, _) = sharing.open(true, [2; 32], mpsc::channel(1).0, None);
        assert!(sharing.view().history.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumes_after_stream_break_and_restarts_a_corrupt_prefix() {
        for (corrupt, folder) in [(false, false), (true, false), (false, true)] {
            let fixture = Fixture::new();
            let directory = fs::canonicalize(&fixture.0).unwrap();
            let entries = [
                Entry { name: "saved.txt".into(), size: 5, folder: None },
                Entry {
                    name: if folder { "folder" } else { "resume.txt" }.into(),
                    size: 6,
                    folder: folder.then(|| vec![
                        FolderEntry { path: vec!["nested".into()], size: None },
                        FolderEntry { path: vec!["nested".into(), "resume.txt".into()], size: Some(6) },
                    ]),
                },
            ];
            let payload = b"abcdef";
            let mut checkpoint = Checkpoint::default();
            let mut receive_progress = |_| {};
            let (sender, receiver) = tokio::io::duplex(4096);
            let (sender_read, mut sender_write) = tokio::io::split(sender);
            let (receiver_read, mut receiver_write) = tokio::io::split(receiver);
            let mut sender_read = Receiver::new(sender_read);
            let mut receiver_read = Receiver::new(receiver_read);
            let interrupted_sender = async {
                assert_eq!(data(&mut sender_read).await.unwrap(), [0; 8]);
                assert_eq!(&data(&mut sender_read).await.unwrap()[..8], &[0; 8]);
                network::send_frame(&mut sender_write, &[1]).await.unwrap();
                network::send_frame(&mut sender_write, b"saved").await.unwrap();
                network::send_frame(&mut sender_write, &Sha256::digest(b"saved")).await.unwrap();
                assert_eq!(data(&mut sender_read).await.unwrap(), [1]);
                assert_eq!(&data(&mut sender_read).await.unwrap()[..8], &[0; 8]);
                network::send_frame(&mut sender_write, &[1]).await.unwrap();
                network::send_frame(&mut sender_write, &payload[..3]).await.unwrap();
                drop(sender_write);
                drop(sender_read);
            };
            let (_, received) = tokio::join!(
                interrupted_sender,
                receive_files(&directory, false, &entries, &mut receiver_read, &mut receiver_write, &mut receive_progress, Some(&mut checkpoint)),
            );
            assert!(received.is_err());
            assert_eq!(checkpoint.completed, 1);
            let partial = checkpoint.partial.as_ref().unwrap().path.clone();
            let partial = if folder { partial.join("nested/resume.txt") } else { partial };
            assert_eq!(fs::read(&partial).unwrap(), &payload[..3]);
            if corrupt {
                fs::write(partial, b"xxx").unwrap();
            }

            let input = Fixture::new();
            let source = if folder {
                let path = input.0.join("resume.txt");
                fs::write(&path, payload).unwrap();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                Source::Folder { root: input.0.clone(), files: vec![FileSource { path, modified }] }
            } else {
                Source::Bytes(Arc::from(payload.as_slice()))
            };
            let sources = [Source::Bytes(Arc::from(b"saved".as_slice())), source];
            let (sender, receiver) = tokio::io::duplex(4096);
            let (sender_read, mut sender_write) = tokio::io::split(sender);
            let (receiver_read, mut receiver_write) = tokio::io::split(receiver);
            let mut sender_read = Receiver::new(sender_read);
            let mut receiver_read = Receiver::new(receiver_read);
            let mut sent_bytes = 0;
            let mut count_bytes = |update| {
                if let FileProgress::Bytes(bytes) = update {
                    sent_bytes += bytes;
                }
            };
            tokio::try_join!(
                send_files(&entries, &sources, &mut sender_read, &mut sender_write, &mut count_bytes, true),
                receive_files(&directory, false, &entries, &mut receiver_read, &mut receiver_write, &mut receive_progress, Some(&mut checkpoint)),
            ).unwrap();
            assert_eq!(sent_bytes, if corrupt { 6 } else { 3 });
            assert_eq!(checkpoint.completed, 2);
            let received = if folder { "folder/nested/resume.txt" } else { "resume.txt" };
            assert_eq!(fs::read(directory.join(received)).unwrap(), payload);
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_multiple_files_without_overwriting_and_cleans_partial_on_failure() {
        let fixture = Fixture::new();
        let target = fixture.0.join("downloads");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("示例.txt"), "existing").unwrap();
        let entries = [
            Entry {
                name: "示例.txt".into(),
                size: 70_000,
                folder: None,
            },
            Entry {
                name: "empty".into(),
                size: 0,
                folder: None,
            },
        ];
        let sources: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let path = fixture.0.join(index.to_string());
                fs::write(&path, vec![42; entry.size as usize]).unwrap();
                Source::File(FileSource {
                    modified: fs::metadata(&path).unwrap().modified().unwrap(),
                    path,
                })
            })
            .collect();

        let (sender, receiver) = tokio::io::duplex(4096);
        let (sender_read, mut sender_write) = tokio::io::split(sender);
        let (receiver_read, mut receiver_write) = tokio::io::split(receiver);
        let mut sender_read = Receiver::new(sender_read);
        let mut receiver_read = Receiver::new(receiver_read);
        let mut send_progress = |_| {};
        let mut receive_progress = |_| {};
        let (sent, received) = tokio::join!(
            send_files(
                &entries,
                &sources,
                &mut sender_read,
                &mut sender_write,
                &mut send_progress,
                false,
            ),
            receive_files(
                &target,
                true,
                &entries,
                &mut receiver_read,
                &mut receiver_write,
                &mut receive_progress,
                None,
            ),
        );
        sent.unwrap();
        received.unwrap();
        assert_eq!(fs::read(target.join("示例.txt")).unwrap(), b"existing");
        assert_eq!(
            fs::read(target.join("示例 (1).txt")).unwrap(),
            vec![42; 70_000]
        );
        assert_eq!(fs::metadata(target.join("empty")).unwrap().len(), 0);

        for wrong_hash in [false, true] {
            let (mut sender, receiver) = tokio::io::duplex(4096);
            let (reader, mut writer) = tokio::io::split(receiver);
            let mut reader = Receiver::new(reader);
            network::send_frame(&mut sender, &[1]).await.unwrap();
            if wrong_hash {
                network::send_frame(&mut sender, &[0; 32]).await.unwrap();
            }
            drop(sender);
            let entry = Entry {
                name: "broken".into(),
                size: 1,
                folder: None,
            };
            assert!(
                receive_files(&target, true, &[entry], &mut reader, &mut writer, &mut |_| {}, None)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_dir(&target).unwrap().count(), 3);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_an_accepted_stream_removes_partial_file() {
        let fixture = Fixture::new();
        let target = fixture.0.join("downloads");
        let (mut sender, receiver) = tokio::io::duplex(4096);
        let (reader, mut writer) = tokio::io::split(receiver);
        let mut reader = Receiver::new(reader);
        let entry = Entry {
            name: "cancelled".into(),
            size: 2,
            folder: None,
        };
        let entries = [entry];
        let (wrote, progress) = tokio::sync::oneshot::channel();
        let mut wrote = Some(wrote);
        let mut report = |_| {
            let _ = wrote.take().unwrap().send(());
        };
        let flow = receive_files(&target, true, &entries, &mut reader, &mut writer, &mut report, None);
        let cancel = async {
            network::send_frame(&mut sender, &[1]).await.unwrap();
            progress.await.unwrap();
            assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        };
        tokio::select! {
            result = flow => panic!("transfer finished before cancellation: {result:?}"),
            _ = cancel => {}
        }
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incomplete_folder_is_removed_on_cancellation_and_disconnect() {
        let fixture = Fixture::new();
        let entry = Entry {
            name: "folder".into(),
            size: 2,
            folder: Some(vec![
                FolderEntry {
                    path: vec!["sub".into()],
                    size: None,
                },
                FolderEntry {
                    path: vec!["sub".into(), "file".into()],
                    size: Some(2),
                },
            ]),
        };
        for disconnect in [false, true] {
            let (mut sender, receiver) = tokio::io::duplex(4096);
            let (reader, mut writer) = tokio::io::split(receiver);
            let mut reader = Receiver::new(reader);
            let (wrote, progress) = tokio::sync::oneshot::channel();
            let mut wrote = Some(wrote);
            let mut report = |_| {
                let _ = wrote.take().unwrap().send(());
            };
            let flow = receive_files(
                &fixture.0,
                false,
                std::slice::from_ref(&entry),
                &mut reader,
                &mut writer,
                &mut report,
                None,
            );
            let interrupt = async {
                network::send_frame(&mut sender, &[1]).await.unwrap();
                progress.await.unwrap();
                assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
                if disconnect {
                    drop(sender);
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                result = flow => { assert!(disconnect); assert!(result.is_err()); }
                _ = interrupt => assert!(!disconnect),
            }
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
        }
    }
    async fn next_clipboard(input: &mut watch::Receiver<ClipboardInput>) -> (u64, Arc<str>) {
        timeout(
            Duration::from_secs(3),
            input.wait_for(|request| request.text.is_some()),
        )
        .await
        .unwrap()
        .unwrap()
        .text
        .clone()
        .unwrap()
    }

    #[tokio::test]
    async fn clipboard_updates_are_ordered_by_host_and_scoped_to_enabled_epochs() {
        let host = Sharing::default();
        let peer = Sharing::default();
        host.set_clipboard(true);
        peer.set_clipboard(true);
        let (host_link, host_outgoing) = host.open(true, [0; 32], mpsc::channel(1).0, None);
        let (peer_link, peer_outgoing) = peer.open(false, [0; 32], mpsc::channel(1).0, None);
        let (host_io, peer_io) = tokio::io::duplex(4096);
        let (host_read, mut host_write) = tokio::io::split(host_io);
        let (peer_read, mut peer_write) = tokio::io::split(peer_io);
        let mut host_read = Receiver::new(host_read);
        let mut peer_read = Receiver::new(peer_read);
        let (host_tx, mut host_rx) = watch::channel(ClipboardInput::default());
        let (peer_tx, mut peer_rx) = watch::channel(ClipboardInput::default());
        let (host_events, host_events_rx) = mpsc::channel(4);
        let (peer_events, peer_events_rx) = mpsc::channel(4);
        let commands = async {
            let gates = async {
                host_rx
                    .wait_for(|state| state.gate.is_some())
                    .await
                    .unwrap();
                peer_rx
                    .wait_for(|state| state.gate.is_some())
                    .await
                    .unwrap();
            };
            timeout(Duration::from_secs(3), gates).await.unwrap();
            let host_gate = host_rx.borrow().gate.unwrap();
            let peer_gate = peer_rx.borrow().gate.unwrap();
            assert_eq!(host_gate, (1, 1));
            let large = "\u{0001}".repeat(TEXT_LIMIT);
            host_events
                .send(ClipboardUpdate::Text {
                    gate: host_gate,
                    text: large.clone(),
                })
                .await
                .unwrap();
            assert_eq!(&*next_clipboard(&mut peer_rx).await.1, large);
            assert_eq!(&*next_clipboard(&mut host_rx).await.1, large);

            host_events
                .send(ClipboardUpdate::Text {
                    gate: host_gate,
                    text: "来自主机".into(),
                })
                .await
                .unwrap();
            peer_events
                .send(ClipboardUpdate::Text {
                    gate: peer_gate,
                    text: "副机\ntext".into(),
                })
                .await
                .unwrap();
            timeout(Duration::from_secs(3), async {
                let host_final = host_rx
                    .wait_for(|state| state.text.as_ref().is_some_and(|(serial, _)| *serial == 3))
                    .await
                    .unwrap()
                    .text
                    .clone();
                let peer_final = peer_rx
                    .wait_for(|state| state.text.as_ref().is_some_and(|(serial, _)| *serial == 3))
                    .await
                    .unwrap()
                    .text
                    .clone();
                assert_eq!(host_final, peer_final);
            })
            .await
            .unwrap();

            peer.set_clipboard(false);
            timeout(
                Duration::from_secs(3),
                host_rx.wait_for(|state| state.gate.is_none()),
            )
            .await
            .unwrap()
            .unwrap();
            peer.set_clipboard(true);
            timeout(
                Duration::from_secs(3),
                host_rx.wait_for(|state| state.gate == Some((1, 3))),
            )
            .await
            .unwrap()
            .unwrap();
            host_events
                .send(ClipboardUpdate::Text {
                    gate: host_gate,
                    text: "stale".into(),
                })
                .await
                .unwrap();
            assert!(timeout(
                Duration::from_millis(100),
                peer_rx.wait_for(|state| state.text.is_some())
            )
            .await
            .is_err());
        };
        tokio::select! {
            result = host.run_messages(&host_link.0, host_outgoing, &mut host_read, &mut host_write, host_tx, host_events_rx) => panic!("host failed: {result:?}"),
            result = peer.run_messages(&peer_link.0, peer_outgoing, &mut peer_read, &mut peer_write, peer_tx, peer_events_rx) => panic!("peer failed: {result:?}"),
            () = commands => {}
        }
    }
}
