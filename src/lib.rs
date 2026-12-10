mod audio;
mod control;
mod diagnostics;
mod elevated;
mod identity;
mod input_diagnostics;
mod network;
pub mod platform;
mod preferences;
mod routing;
mod service;
mod sharing;

pub use sharing::{
    valid_name as valid_transfer_name, OutgoingFile, SharingView, TransferStatus, TransferView,
    CLIPBOARD_IMAGE_FILE_LIMIT, CLIPBOARD_IMAGE_PIXEL_LIMIT, FILE_LIMIT, TEXT_FILE_LIMIT,
};
#[cfg(windows)]
pub use sharing::{read_transfer_clipboard, ClipboardImage, TransferClipboard};

pub use audio::Playback;
pub use control::Shortcuts;
#[cfg(windows)]
pub use elevated::{
    authorized as input_helper_authorized, installed as input_helper_installed,
    serve_from_installation,
};
pub use diagnostics::{LogLevel, LogSettings, LogView};
pub use preferences::{Language, PreferenceChange, Preferences, Theme, ZOOM_LEVELS};
pub use routing::{Desktop, Edge, Monitor, Offset, Point, Position, Rect};
pub use service::{App, AudioStatus, Config, Device, NetworkSettings, Problem, Role, Snapshot};
