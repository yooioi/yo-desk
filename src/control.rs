use crate::input_diagnostics::{execution_error, note, observe, Trace};

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::{
    platform::{Input, LocalInput, Platform},
    routing::{default_offset, Desktop, Layout, Offset, Point},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Control {
    Key(u16),
    Button(u8),
}

impl Control {
    fn from_input(input: Input) -> Option<(Self, bool)> {
        match input {
            Input::Key { usage, down } => Some((Self::Key(usage), down)),
            Input::Button { button, down } => Some((Self::Button(button), down)),
            _ => None,
        }
    }

    fn up(self) -> Input {
        match self {
            Self::Key(usage) => Input::Key { usage, down: false },
            Self::Button(button) => Input::Button {
                button,
                down: false,
            },
        }
    }
}

pub(crate) enum Outbound {
    Send(Input),
    Home(Option<Point>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortcuts {
    pub switch: u8,
    pub return_home: u8,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            switch: 11,
            return_home: 12,
        }
    }
}

impl Shortcuts {
    pub(crate) fn valid(self) -> bool {
        (1..=12).contains(&self.switch)
            && (1..=12).contains(&self.return_home)
            && self.switch != self.return_home
    }

    fn function_key(number: u8) -> Control {
        Control::Key(0x39 + u16::from(number))
    }
}

pub(crate) struct Router {
    layout: Layout,
    enabled: bool,
    remote: Option<Point>,
    cooldown: Instant,
    physical: HashSet<Control>,
    local_pressed: HashSet<Control>,
    remote_pressed: HashSet<Control>,
    suppressed: HashSet<Control>,
    outbound: Option<mpsc::Sender<Outbound>>,
    failed: bool,
    shortcuts: Shortcuts,
}

impl Default for Router {
    fn default() -> Self {
        Self {
            layout: Layout::new(Desktop::default(), Desktop::default(), None),
            enabled: false,
            remote: None,
            cooldown: Instant::now(),
            physical: HashSet::new(),
            local_pressed: HashSet::new(),
            remote_pressed: HashSet::new(),
            suppressed: HashSet::new(),
            outbound: None,
            failed: false,
            shortcuts: Shortcuts::default(),
        }
    }
}

impl Router {
    pub fn set_shortcuts(&mut self, shortcuts: Shortcuts) {
        self.shortcuts = shortcuts;
    }

    pub fn start(&mut self, sender: mpsc::Sender<Outbound>) {
        self.stop();
        self.failed = false;
        self.physical.clear();
        self.local_pressed.clear();
        self.suppressed.clear();
        self.outbound = Some(sender);
    }

    pub fn stop(&mut self) {
        self.leave(None);
        self.enabled = false;
        self.outbound = None;
    }

    pub fn remote(&self) -> bool {
        self.remote.is_some()
    }
    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn update(&mut self, host: Desktop, peer: Desktop, offset: Option<Offset>, enabled: bool) {
        let changed = host != self.layout.host
            || peer != self.layout.peer
            || offset.unwrap_or_else(|| default_offset(&host, &peer)) != self.layout.offset();
        if changed || !enabled {
            self.leave(None);
        }
        if changed {
            self.layout = Layout::new(host, peer, offset);
        }
        self.enabled = enabled;
    }

    pub fn switch_execution_route(
        &mut self,
        host: Desktop,
        peer: Desktop,
        offset: Option<Offset>,
        can_keep_focus: bool,
    ) -> Option<Input> {
        self.update(host, peer, offset, self.enabled && can_keep_focus && self.remote());
        let point = self.remote?;
        // The old route releases its held controls. Suppress the rest of each
        // physical press so a repeat or key-up cannot target the new route.
        self.suppressed.extend(self.remote_pressed.drain());
        self.layout.peer.encode(point).map(|position| Input::Cursor { position })
    }

    fn emit(&mut self, msg: Outbound, motion: bool) -> bool {
        if let Some(outbound) = &self.outbound {
            match outbound.try_send(msg) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(_)) if motion => return false,
                _ => {}
            }
        }
        self.failed = true;
        self.enabled = false;
        self.remote = None;
        self.suppressed.extend(self.remote_pressed.drain());
        false
    }

    fn enter(&mut self, point: Point) {
        if let Some(position) = self.layout.peer.encode(point) {
            if self.emit(Outbound::Send(Input::Cursor { position }), false) {
                self.remote = Some(point);
                self.cooldown = Instant::now() + Duration::from_millis(200);
            }
        }
    }

    fn leave(&mut self, point: Option<Point>) {
        if self.remote.take().is_none() {
            return;
        }
        self.suppressed.extend(self.remote_pressed.drain());
        self.emit(Outbound::Home(point), false);
        self.cooldown = Instant::now() + Duration::from_millis(200);
    }

    pub fn event(&mut self, event: LocalInput) -> bool {
        match event {
            LocalInput::CaptureLost => {
                self.leave(None);
                self.physical.clear();
                self.local_pressed.clear();
                false
            }
            LocalInput::MotionGate => self.remote(),
            LocalInput::Motion {
                position,
                dx,
                dy,
                raw: _,
            } => {
                let dx = dx.clamp(-1024, 1024);
                let dy = dy.clamp(-1024, 1024);
                let can_cross = Instant::now() >= self.cooldown;
                if let Some(current) = self.remote {
                    if can_cross {
                        if let Some(home) = self.layout.cross(true, current, dx, dy) {
                            self.leave(Some(home));
                            return true;
                        }
                    }
                    let next = Point {
                        x: current.x + dx,
                        y: current.y + dy,
                    };
                    if let Some(point) = self.layout.peer.clamp(next) {
                        self.remote = Some(point);
                        if let Some(position) = self.layout.peer.encode(point) {
                            self.emit(Outbound::Send(Input::Cursor { position }), true);
                        }
                    }
                    return true;
                }
                if self.enabled && can_cross {
                    if let Some(target) = self.layout.cross(false, position, dx, dy) {
                        self.enter(target);
                        return self.remote();
                    }
                }
                false
            }
            LocalInput::Input(input) => self.input(input),
        }
    }

    fn input(&mut self, input: Input) -> bool {
        if let Some((control, down)) = Control::from_input(input) {
            let fresh = if down {
                self.physical.insert(control)
            } else {
                self.physical.remove(&control)
            };
            if self.suppressed.contains(&control) {
                if !down {
                    self.suppressed.remove(&control);
                }
                return true;
            }
            if down
                && fresh
                && (self.enabled || self.remote())
                && [0xe0, 0xe4]
                    .iter()
                    .any(|key| self.physical.contains(&Control::Key(*key)))
                && [0xe2, 0xe6]
                    .iter()
                    .any(|key| self.physical.contains(&Control::Key(*key)))
            {
                let switch = control == Shortcuts::function_key(self.shortcuts.switch);
                let return_home = control == Shortcuts::function_key(self.shortcuts.return_home);
                if switch || return_home {
                    self.suppressed.insert(control);
                    if self.remote() {
                        self.leave(None);
                    } else if switch {
                        if let Some(target) = self.layout.peer.origin() {
                            self.enter(target);
                        }
                    }
                    return true;
                }
            }
            if self.local_pressed.contains(&control) {
                if !down {
                    self.local_pressed.remove(&control);
                }
                return false;
            }
            if self.remote() {
                if down {
                    self.remote_pressed.insert(control);
                } else {
                    self.remote_pressed.remove(&control);
                }
                self.emit(Outbound::Send(input), false);
                return true;
            }
            if down {
                self.local_pressed.insert(control);
            }
            return false;
        }
        if self.remote() {
            self.emit(Outbound::Send(input), false);
            return true;
        }
        false
    }
}

pub(crate) struct Injection {
    platform: Arc<dyn Platform>,
    desktop: Desktop,
    held: HashSet<Control>,
    trace: Trace,
    generation: Option<u32>,
    last_release: Option<ReleaseState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReleaseState {
    reason: &'static str,
    before: usize,
    remaining: usize,
    failure: Option<(&'static str, Option<u32>)>,
}

impl Injection {
    pub fn new(platform: Arc<dyn Platform>, desktop: Desktop, trace: Trace) -> Self {
        Self {
            platform,
            desktop,
            held: HashSet::new(),
            trace,
            generation: None,
            last_release: None,
        }
    }

    pub fn set_generation(&mut self, generation: u32) {
        if self.generation != Some(generation) {
            self.generation = Some(generation);
            self.last_release = None;
        }
    }

    pub fn held_count(&self) -> usize {
        self.held.len()
    }

    pub fn update(&mut self, desktop: Desktop) {
        self.desktop = desktop;
    }

    pub fn handle(&mut self, input: Input) -> anyhow::Result<()> {
        if input == Input::Release {
            return self.release("received_release");
        }
        let interactive = self.platform.interactive();
        note(|trace| trace.desktop_check = Some(interactive));
        if !interactive {
            self.release("desktop_unavailable")?;
            anyhow::bail!("当前 Windows 桌面无法接收键鼠");
        }
        self.platform.inject(input, &self.desktop)?;
        if let Some((control, down)) = Control::from_input(input) {
            if down {
                self.held.insert(control);
            } else {
                self.held.remove(&control);
            }
        }
        Ok(())
    }

    pub fn release(&mut self, reason: &'static str) -> anyhow::Result<()> {
        let before = self.held.len();
        let mut error = None;
        let mut failure = None;
        self.held.retain(|control| {
            let (result, observation) =
                observe(|| self.platform.inject(control.up(), &self.desktop));
            match result {
                Ok(()) => false,
                Err(err) => {
                    error = Some(err);
                    failure = Some((execution_error(&observation), observation.sendinput_error));
                    true
                }
            }
        });
        let remaining = self.held.len();
        let state = ReleaseState {
            reason,
            before,
            remaining,
            failure,
        };
        if self.last_release != Some(state) {
            self.last_release = Some(state);
            self.trace.record(
                self.generation,
                "injection_release",
                if error.is_some() { "failed" } else { "ok" },
                failure.and_then(|(_, code)| code),
                || {
                    serde_json::json!({
                        "reason": reason, "held_before": before, "held_after": remaining,
                        "success_count": before - remaining, "failure_count": remaining,
                        "error_class": failure.map(|(class, _)| class),
                    })
                },
            );
        }
        error.map_or(Ok(()), Err)
    }
}

impl Drop for Injection {
    fn drop(&mut self) {
        if self.release("drop").is_ok() {
            return;
        }
        let mut held = std::mem::take(&mut self.held);
        let platform = self.platform.clone();
        let desktop = self.desktop.clone();
        // A locked Windows desktop can reject key-up; retry once it is interactive again.
        static PENDING: Mutex<bool> = Mutex::new(false);
        let mut pending = PENDING.lock().unwrap();
        let trace = self.trace.clone();
        let generation = self.generation;
        let pending_count = held.len();
        if *pending {
            trace.record(
                generation,
                "release_retry",
                "slot_occupied",
                None,
                || serde_json::json!({"held_remaining": pending_count}),
            );
            return;
        }
        *pending = true;
        trace.record(
            generation,
            "release_retry",
            "started",
            None,
            || serde_json::json!({"held_remaining": pending_count}),
        );
        std::thread::spawn(move || {
            for _ in 0..600 {
                if platform.input_ready() {
                    held.retain(|key| platform.inject(key.up(), &desktop).is_err());
                    if held.is_empty() {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            *PENDING.lock().unwrap() = false;
            trace.record(
                generation,
                "release_retry",
                if held.is_empty() { "ok" } else { "exhausted" },
                None,
                || serde_json::json!({"held_before": pending_count, "held_remaining": held.len()}),
            );
        });
    }
}
