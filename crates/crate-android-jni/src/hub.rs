// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Queues between the engine's threads, which put and never wait, and the
//! app's, which take and may wait.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// A queue bounded by dropping its oldest entries.
pub struct Queue<T> {
    items: Mutex<VecDeque<T>>,
    changed: Condvar,
    capacity: usize,
}

impl<T> Queue<T> {
    pub const fn new(capacity: usize) -> Self {
        Queue {
            items: Mutex::new(VecDeque::new()),
            changed: Condvar::new(),
            capacity,
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<T>> {
        self.items.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn push(&self, item: T) {
        let mut items = self.lock();
        if items.len() >= self.capacity {
            items.pop_front();
        }
        items.push_back(item);
        drop(items);
        self.changed.notify_all();
    }

    pub fn extend(&self, new: impl IntoIterator<Item = T>) {
        let mut items = self.lock();
        for item in new {
            if items.len() >= self.capacity {
                items.pop_front();
            }
            items.push_back(item);
        }
        drop(items);
        self.changed.notify_all();
    }

    /// Waits up to `timeout` for something to take.
    fn wait(&self, timeout: Duration) -> MutexGuard<'_, VecDeque<T>> {
        let items = self.lock();
        self.changed
            .wait_timeout_while(items, timeout, |items| items.is_empty())
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    pub fn pop(&self, timeout: Duration) -> Option<T> {
        self.wait(timeout).pop_front()
    }

    /// Everything waiting, up to `max` entries.
    pub fn drain(&self, max: usize, timeout: Duration) -> Vec<T> {
        let mut items = self.wait(timeout);
        let n = items.len().min(max);
        items.drain(..n).collect()
    }
}

/// What the app is told about the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// `crate_state` and `crate_stop_reason`; the message says why a machine
    /// stopped with an error.
    State {
        state: i32,
        reason: i32,
        message: String,
    },
    /// The console takes bytes again.
    InputReady,
}

impl Event {
    /// The form `NativeBridge.waitEvent` returns: fields separated by `|`,
    /// the message (which may hold any character) last.
    pub fn encode(&self) -> String {
        match self {
            Event::State {
                state,
                reason,
                message,
            } => format!("state|{state}|{reason}|{message}"),
            Event::InputReady => "input".into(),
        }
    }
}

struct Pcm {
    samples: VecDeque<u8>,
    /// Rate and channels while the guest plays.
    playing: Option<(u32, u32)>,
    format: (u32, u32),
}

/// The guest's sound on its way to the host's output. It holds at most a
/// quarter of a second; an output that falls further behind loses the oldest.
pub struct Audio {
    pcm: Mutex<Pcm>,
    changed: Condvar,
}

/// Samples read from [`Audio`], with the format they are in.
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    pub rate: u32,
    pub channels: u32,
    pub bytes: usize,
}

impl Audio {
    pub const fn new() -> Self {
        Audio {
            pcm: Mutex::new(Pcm {
                samples: VecDeque::new(),
                playing: None,
                format: (48_000, 2),
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pcm> {
        self.pcm.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn start(&self, rate: u32, channels: u32) {
        let mut pcm = self.lock();
        if pcm.format != (rate, channels) {
            pcm.samples.clear();
        }
        pcm.format = (rate, channels);
        pcm.playing = Some((rate, channels));
    }

    pub fn stop(&self) {
        self.lock().playing = None;
        self.changed.notify_all();
    }

    pub fn reset(&self) {
        let mut pcm = self.lock();
        pcm.samples.clear();
        pcm.playing = None;
    }

    pub fn play(&self, samples: &[u8]) {
        let mut pcm = self.lock();
        let frame = 2 * pcm.format.1.max(1) as usize;
        let capacity = pcm.format.0 as usize / 4 * frame;
        pcm.samples.extend(samples.iter().copied());
        if pcm.samples.len() > capacity {
            let over = (pcm.samples.len() - capacity).div_ceil(frame) * frame;
            let over = over.min(pcm.samples.len());
            pcm.samples.drain(..over);
        }
        drop(pcm);
        self.changed.notify_all();
    }

    /// Fills `out` with whole frames, waiting up to `timeout` for some.
    pub fn read(&self, out: &mut [u8], timeout: Duration) -> Chunk {
        let pcm = self.lock();
        let mut pcm = self
            .changed
            .wait_timeout_while(pcm, timeout, |p| p.samples.is_empty())
            .unwrap_or_else(|e| e.into_inner())
            .0;
        let (rate, channels) = pcm.format;
        let frame = 2 * channels.max(1) as usize;
        let bytes = pcm.samples.len().min(out.len()) / frame * frame;
        for (to, from) in out.iter_mut().zip(pcm.samples.drain(..bytes)) {
            *to = from;
        }
        Chunk {
            rate,
            channels,
            bytes,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.lock().playing.is_some()
    }
}

impl Default for Audio {
    fn default() -> Self {
        Self::new()
    }
}

/// Console output not yet taken by the app.
pub static CONSOLE: Queue<u8> = Queue::new(1 << 20);
pub static EVENTS: Queue<Event> = Queue::new(256);
/// The engine's log lines, as "level|message".
pub static LOG: Queue<String> = Queue::new(2048);
pub static AUDIO: Audio = Audio::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_drops_the_oldest() {
        let queue = Queue::new(3);
        queue.extend(1..=5);
        queue.push(6);
        assert_eq!(queue.drain(2, Duration::ZERO), [4, 5]);
        assert_eq!(queue.pop(Duration::ZERO), Some(6));
        assert_eq!(queue.pop(Duration::from_millis(1)), None);
    }

    #[test]
    fn events_keep_their_message_whole() {
        let event = Event::State {
            state: 3,
            reason: 4,
            message: "a|b".into(),
        };
        assert_eq!(event.encode(), "state|3|4|a|b");
    }

    #[test]
    fn sound_keeps_whole_frames_and_the_newest() {
        let audio = Audio::new();
        audio.start(8_000, 2);
        // A quarter second is 8000 bytes.
        audio.play(&[1; 8_000]);
        audio.play(&[2; 8]);
        let mut out = [0; 8_003];
        let chunk = audio.read(&mut out, Duration::ZERO);
        assert_eq!(chunk.bytes, 8_000, "the oldest two frames made room");
        assert_eq!(out[chunk.bytes - 1], 2);
        assert!(audio.is_playing());
        audio.stop();
        assert!(!audio.is_playing());
    }
}
