use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Mutex,
    },
};

pub(crate) const CHANNELS: usize = 2;
pub(crate) const FRAME: usize = 480 * CHANNELS;
const TARGET: usize = FRAME * 4;
const LIMIT: usize = FRAME * 12;

#[derive(Default)]
struct Buffer {
    queue: VecDeque<i16>,
    running: bool,
    fractional: f64,
}

pub struct Playback {
    buffer: Mutex<Buffer>,
    volume: AtomicU32,
    muted: AtomicBool,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            buffer: Mutex::new(Buffer::default()),
            volume: AtomicU32::new(100),
            muted: AtomicBool::new(false),
        }
    }
}

impl Playback {
    pub fn volume(&self, percent: u32, muted: bool) {
        self.volume.store(percent.min(100), Ordering::Relaxed);
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn clear(&self) {
        *self.buffer.lock().unwrap() = Buffer::default();
    }

    pub fn push(&self, samples: &[i16]) {
        let mut state = self.buffer.lock().unwrap();
        state.queue.extend(samples);
        if state.queue.len() > LIMIT {
            let remove = state.queue.len() - TARGET;
            state.queue.drain(..remove);
            state.fractional = 0.0;
        }
    }

    pub fn render(&self, output: &mut [i16]) {
        let mut state = self.buffer.lock().unwrap();
        let gain = if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f64::from(self.volume.load(Ordering::Relaxed)) / 100.0
        };
        if state.queue.len() >= TARGET {
            state.running = true;
        }
        output.fill(0);
        if !state.running {
            return;
        }
        let correction = (state.queue.len() as f64 / TARGET as f64 - 1.0).clamp(-1.0, 1.0) * 0.006;
        let mut position = state.fractional;
        for frame in output.chunks_exact_mut(CHANNELS) {
            let first = position.floor() as usize * CHANNELS;
            if first + 3 >= state.queue.len() {
                state.queue.clear();
                state.fractional = 0.0;
                state.running = false;
                return;
            }
            let fraction = position.fract();
            for (channel, sample) in frame.iter_mut().enumerate() {
                let a = f64::from(state.queue[first + channel]);
                let b = f64::from(state.queue[first + channel + CHANNELS]);
                *sample = ((a + (b - a) * fraction) * gain) as i16;
            }
            position += 1.0 + correction;
        }
        let consumed = ((position.floor() as usize) * CHANNELS).min(state.queue.len());
        state.queue.drain(..consumed);
        state.fractional = position.fract();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_then_plays_and_mutes() {
        let playback = Playback::default();
        let mut output = [99; FRAME];
        playback.push(&[1500; FRAME]);
        playback.render(&mut output);
        assert_eq!(output[0], 0);
        playback.push(&[1500; TARGET]);
        playback.volume(50, false);
        playback.render(&mut output);
        assert_eq!(output[0], 750);
        playback.volume(100, true);
        playback.render(&mut output);
        assert!(output.iter().all(|x| *x == 0));
        playback.clear();
    }
}
