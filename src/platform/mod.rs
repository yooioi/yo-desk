use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    audio::Playback,
    routing::{Desktop, Point, Position},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Input {
    Key { usage: u16, down: bool },
    Button { button: u8, down: bool },
    Scroll { x: i16, y: i16 },
    Cursor { position: Position },
    Release,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum LocalInput {
    Motion {
        position: Point,
        dx: i32,
        dy: i32,
        raw: bool,
    },
    Input(Input),
    MotionGate,
    #[serde(skip)]
    CaptureLost,
}

#[derive(Clone, Debug, Serialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

pub trait InputGuard: Send {}
pub trait AudioGuard: Send {}

pub type Capture = Arc<dyn Fn(LocalInput) -> bool + Send + Sync>;
pub type AudioSink = Box<dyn FnMut(&[i16]) + Send>;

pub trait Platform: Send + Sync {
    fn desktop(&self) -> Desktop;
    fn interactive(&self) -> bool;
    fn input_ready(&self) -> bool {
        self.interactive()
    }
    fn hook(&self, callback: Capture) -> Result<Box<dyn InputGuard>>;
    fn inject(&self, input: Input, desktop: &Desktop) -> Result<()>;
    fn position(&self) -> Option<Point>;
    fn place(&self, point: Point) -> Result<()>;
    fn outputs(&self) -> Result<Vec<AudioDevice>>;
    fn capture(&self, sink: AudioSink) -> Result<Box<dyn AudioGuard>>;
    fn play(&self, output: Option<String>, playback: Arc<Playback>) -> Result<Box<dyn AudioGuard>>;
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{lan_interfaces, process_diagnostics};
#[cfg(windows)]
pub use windows::Windows;
