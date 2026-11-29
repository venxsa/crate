// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A virtio sound device (VIRTIO 1.2, section 5.14) with one stereo playback
//! stream of signed 16-bit samples, played on an [`AudioSink`]. It has no
//! jacks and no capture stream.
//!
//! The control queue is answered on the vCPU that notifies it. Playback has a
//! thread of its own, because the driver measures time by when its buffers
//! come back: each is handed to the sink when its turn begins and returned
//! when, at the stream's rate, it has played. The guest so runs at the right
//! speed whether or not the host's output keeps up, or exists.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate_core::audio::{AudioSink, PcmFormat};
use crate_core::warn;

use super::queue::Chain;
use super::{
    Activation, F_INDIRECT_DESC, F_VERSION_1, Interrupt, Queue, VirtioDevice, read_config_bytes,
};

pub const ID_SOUND: u32 = 25;

const CONTROL_QUEUE: usize = 0;
const TX_QUEUE: usize = 2;
const RX_QUEUE: usize = 3;
const QUEUE_SIZES: [u16; 4] = [64, 64, 256, 64];

const R_JACK_INFO: u32 = 1;
const R_JACK_REMAP: u32 = 2;
const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const R_CHMAP_INFO: u32 = 0x0200;

const S_OK: u32 = 0x8000;
const S_BAD_MSG: u32 = 0x8001;
const S_NOT_SUPP: u32 = 0x8002;
const S_IO_ERR: u32 = 0x8003;

const D_OUTPUT: u8 = 0;
/// VIRTIO_SND_PCM_FMT_S16.
const FMT_S16: u8 = 5;
/// VIRTIO_SND_PCM_RATE_*: the code and the rate it stands for.
const RATES: [(u8, u32); 2] = [(6, 44_100), (7, 48_000)];
const CHANNELS_MIN: u8 = 1;
const CHANNELS_MAX: u8 = 2;
/// VIRTIO_SND_CHMAP_FL and _FR.
const CHMAP_FL: u8 = 3;
const CHMAP_FR: u8 = 4;

const PCM_INFO_BYTES: usize = 32;
const CHMAP_INFO_BYTES: usize = 24;
/// The most samples one buffer may hold.
const MAX_BUFFER: u64 = 1 << 20;
/// How far behind its clock playback may fall before it starts over rather
/// than catch up.
const MAX_LAG: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No parameters yet.
    Idle,
    /// Parameters set, or released.
    Set,
    Prepared,
    Running,
    Stopped,
}

/// A buffer whose samples the sink has, waiting for its time to pass.
struct Playing {
    chain: Chain,
    done: Instant,
    /// What was left of its time when the stream was stopped.
    left: Duration,
}

struct Active {
    queues: Vec<Queue>,
    interrupt: Arc<Interrupt>,
}

struct State {
    active: Option<Active>,
    phase: Phase,
    format: PcmFormat,
    /// Buffers waiting their turn.
    pending: VecDeque<Chain>,
    playing: Option<Playing>,
    /// When the last buffer finished: where the next one's time begins.
    clock: Option<Instant>,
    quit: bool,
}

impl State {
    /// Returns a transmit buffer with `status`.
    fn complete(&mut self, chain: &Chain, status: u32) {
        let Some(active) = &mut self.active else {
            return;
        };
        let queue = &mut active.queues[TX_QUEUE];
        // virtio_snd_pcm_status: the status and the latency in bytes.
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&status.to_le_bytes());
        let memory = queue.memory().clone();
        let written = chain.write_all(&memory, &bytes).unwrap_or(0);
        if let Err(e) = queue.add_used(chain.head, written as u32) {
            warn!("virtio-snd: {e}");
        } else if queue.needs_interrupt() {
            active.interrupt.signal_used();
        }
    }

    /// Returns every buffer the device holds.
    fn complete_all(&mut self) {
        if let Some(playing) = self.playing.take() {
            self.complete(&playing.chain, S_OK);
        }
        while let Some(chain) = self.pending.pop_front() {
            self.complete(&chain, S_OK);
        }
        self.clock = None;
    }

    /// How long `bytes` of the current format play for.
    fn duration(&self, bytes: u64) -> Duration {
        let frames = bytes / u64::from(self.format.frame_bytes().max(1));
        Duration::from_nanos(frames * 1_000_000_000 / u64::from(self.format.rate.max(1)))
    }

    /// Does what is due at `now`; returns when more will be.
    fn step(&mut self, now: Instant, sink: &dyn AudioSink) -> Option<Instant> {
        while self.phase == Phase::Running {
            if let Some(playing) = &self.playing {
                if now < playing.done {
                    return Some(playing.done);
                }
                let playing = self.playing.take().expect("just seen");
                self.clock = Some(playing.done);
                self.complete(&playing.chain, S_OK);
                continue;
            }
            let chain = self.pending.pop_front()?;
            let samples = match self.samples(&chain) {
                Some(samples) => samples,
                None => {
                    self.complete(&chain, S_IO_ERR);
                    continue;
                }
            };
            let start = match self.clock {
                Some(clock) if now.saturating_duration_since(clock) < MAX_LAG => clock,
                _ => now,
            };
            let done = start + self.duration(samples.len() as u64);
            sink.play(&samples);
            self.playing = Some(Playing {
                chain,
                done,
                left: Duration::ZERO,
            });
        }
        None
    }

    /// The samples of a transmit buffer: what follows its stream number.
    fn samples(&self, chain: &Chain) -> Option<Vec<u8>> {
        let memory = self.active.as_ref()?.queues[TX_QUEUE].memory().clone();
        if chain.readable_len() < 4 || chain.readable_len() > MAX_BUFFER + 4 {
            return None;
        }
        let mut bytes = chain.read_all(&memory, (MAX_BUFFER + 4) as usize).ok()?;
        if bytes[..4] != 0u32.to_le_bytes() {
            return None;
        }
        bytes.drain(..4);
        let frame = self.format.frame_bytes() as usize;
        bytes.truncate(bytes.len() / frame * frame);
        Some(bytes)
    }

    /// Takes what the driver put on a queue.
    fn pop(&mut self, index: usize) -> Option<Chain> {
        let queue = &mut self.active.as_mut()?.queues[index];
        match queue.pop() {
            Ok(chain) => chain,
            Err(e) => {
                warn!("virtio-snd: queue {index}: {e}");
                None
            }
        }
    }

    fn take_transmit(&mut self) {
        while let Some(chain) = self.pop(TX_QUEUE) {
            if matches!(
                self.phase,
                Phase::Prepared | Phase::Running | Phase::Stopped
            ) {
                self.pending.push_back(chain);
            } else {
                self.complete(&chain, S_IO_ERR);
            }
        }
    }

    /// There is no capture stream: receive buffers come straight back.
    fn refuse_receive(&mut self) {
        while let Some(chain) = self.pop(RX_QUEUE) {
            let Some(active) = &mut self.active else {
                return;
            };
            let queue = &mut active.queues[RX_QUEUE];
            // The status follows the sample buffers.
            let mut reply = vec![0u8; chain.writable_len().min(MAX_BUFFER) as usize];
            if let Some(at) = reply.len().checked_sub(8) {
                reply[at..at + 4].copy_from_slice(&S_IO_ERR.to_le_bytes());
            }
            let memory = queue.memory().clone();
            let written = chain.write_all(&memory, &reply).unwrap_or(0);
            if queue.add_used(chain.head, written as u32).is_ok() && queue.needs_interrupt() {
                active.interrupt.signal_used();
            }
        }
    }

    /// Answers one control request.
    fn control(&mut self, request: &[u8], now: Instant, sink: &dyn AudioSink) -> Vec<u8> {
        let status = |code: u32| code.to_le_bytes().to_vec();
        let word = |at: usize| {
            request
                .get(at..at + 4)
                .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")))
        };
        let Some(code) = word(0) else {
            return status(S_BAD_MSG);
        };
        match code {
            R_PCM_INFO => query(request, 1, &pcm_info()),
            R_CHMAP_INFO => query(request, 1, &chmap_info()),
            R_JACK_INFO => query(request, 0, &[]),
            R_JACK_REMAP => status(S_NOT_SUPP),
            R_PCM_SET_PARAMS | R_PCM_PREPARE | R_PCM_RELEASE | R_PCM_START | R_PCM_STOP => {
                if word(4) != Some(0) {
                    return status(S_BAD_MSG);
                }
                status(self.pcm_command(code, request, now, sink))
            }
            _ => status(S_NOT_SUPP),
        }
    }

    fn pcm_command(
        &mut self,
        code: u32,
        request: &[u8],
        now: Instant,
        sink: &dyn AudioSink,
    ) -> u32 {
        match (code, self.phase) {
            (R_PCM_SET_PARAMS, Phase::Idle | Phase::Set | Phase::Prepared) => {
                // After the header and stream: buffer, period and feature
                // words, then channels, format and rate bytes.
                let Some(&[channels, format, rate]) = request.get(20..23) else {
                    return S_BAD_MSG;
                };
                let features = u32::from_le_bytes(request[16..20].try_into().expect("four bytes"));
                let rate = RATES.iter().find(|r| r.0 == rate);
                let (Some(&(_, rate)), FMT_S16, CHANNELS_MIN..=CHANNELS_MAX, 0) =
                    (rate, format, channels, features)
                else {
                    return S_NOT_SUPP;
                };
                self.complete_all();
                self.format = PcmFormat { rate, channels };
                self.phase = Phase::Set;
                S_OK
            }
            (R_PCM_PREPARE, Phase::Set | Phase::Prepared) => {
                self.phase = Phase::Prepared;
                S_OK
            }
            (R_PCM_START, Phase::Prepared | Phase::Stopped) => {
                self.take_transmit();
                if let Some(playing) = &mut self.playing {
                    playing.done = now + playing.left;
                }
                self.clock = None;
                self.phase = Phase::Running;
                sink.start(self.format);
                S_OK
            }
            (R_PCM_STOP, Phase::Running) => {
                if let Some(playing) = &mut self.playing {
                    playing.left = playing.done.saturating_duration_since(now);
                }
                self.phase = Phase::Stopped;
                sink.stop();
                S_OK
            }
            (R_PCM_RELEASE, Phase::Prepared | Phase::Stopped) => {
                // Every buffer goes back before the answer does.
                self.take_transmit();
                self.complete_all();
                self.phase = Phase::Set;
                S_OK
            }
            _ => S_BAD_MSG,
        }
    }

    fn run_control(&mut self, now: Instant, sink: &dyn AudioSink) {
        while let Some(chain) = self.pop(CONTROL_QUEUE) {
            let Some(active) = &self.active else {
                return;
            };
            let memory = active.queues[CONTROL_QUEUE].memory().clone();
            let reply = match chain.read_all(&memory, 64) {
                Ok(request) => self.control(&request, now, sink),
                Err(e) => {
                    warn!("virtio-snd: reading a request: {e}");
                    S_BAD_MSG.to_le_bytes().to_vec()
                }
            };
            let Some(active) = &mut self.active else {
                return;
            };
            let written = chain.write_all(&memory, &reply).unwrap_or(0);
            let queue = &mut active.queues[CONTROL_QUEUE];
            if let Err(e) = queue.add_used(chain.head, written as u32) {
                warn!("virtio-snd: {e}");
            } else if queue.needs_interrupt() {
                active.interrupt.signal_used();
            }
        }
    }
}

/// virtio_snd_pcm_info for the playback stream.
fn pcm_info() -> [u8; PCM_INFO_BYTES] {
    let mut info = [0u8; PCM_INFO_BYTES];
    // hda_fn_nid and features are zero.
    info[8..16].copy_from_slice(&(1u64 << FMT_S16).to_le_bytes());
    let rates = RATES.iter().fold(0u64, |bits, r| bits | 1 << r.0);
    info[16..24].copy_from_slice(&rates.to_le_bytes());
    info[24] = D_OUTPUT;
    info[25] = CHANNELS_MIN;
    info[26] = CHANNELS_MAX;
    info
}

/// virtio_snd_chmap_info: front left and front right.
fn chmap_info() -> [u8; CHMAP_INFO_BYTES] {
    let mut info = [0u8; CHMAP_INFO_BYTES];
    info[4] = D_OUTPUT;
    info[5] = 2;
    info[6] = CHMAP_FL;
    info[7] = CHMAP_FR;
    info
}

/// Answers a query for `count` items from `start` of the `have` there are,
/// each `item`, in entries of the size the driver asks for.
fn query(request: &[u8], have: u32, item: &[u8]) -> Vec<u8> {
    let word = |at: usize| {
        request
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")))
    };
    let (Some(start), Some(count), Some(size)) = (word(4), word(8), word(12)) else {
        return S_BAD_MSG.to_le_bytes().to_vec();
    };
    let size = size as usize;
    if start.checked_add(count).is_none_or(|end| end > have)
        || (count > 0 && (size < item.len() || size > 256))
    {
        return S_BAD_MSG.to_le_bytes().to_vec();
    }
    let mut reply = S_OK.to_le_bytes().to_vec();
    for _ in 0..count {
        let at = reply.len();
        reply.extend_from_slice(item);
        reply.resize(at + size, 0);
    }
    reply
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    sink: Arc<dyn AudioSink>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The playback thread.
    fn play(&self) {
        let mut state = self.lock();
        while !state.quit {
            let now = Instant::now();
            let due = state.step(now, &*self.sink);
            state = match due {
                Some(due) => {
                    self.changed
                        .wait_timeout(state, due.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.changed.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}

pub struct Sound {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

fn new_shared(sink: Arc<dyn AudioSink>) -> Arc<Shared> {
    Arc::new(Shared {
        state: Mutex::new(State {
            active: None,
            phase: Phase::Idle,
            format: PcmFormat {
                rate: 48_000,
                channels: 2,
            },
            pending: VecDeque::new(),
            playing: None,
            clock: None,
            quit: false,
        }),
        changed: Condvar::new(),
        sink,
    })
}

impl Sound {
    pub fn new(sink: Arc<dyn AudioSink>) -> Self {
        let shared = new_shared(sink);
        let player = shared.clone();
        let thread = std::thread::Builder::new()
            .name("crate-snd".into())
            .spawn(move || player.play())
            .expect("spawning the sound thread");
        Sound {
            shared,
            thread: Some(thread),
        }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.shared.lock().quit = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl VirtioDevice for Sound {
    fn device_id(&self) -> u32 {
        ID_SOUND
    }

    fn features(&self) -> u64 {
        F_VERSION_1 | F_INDIRECT_DESC
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // jacks, streams, chmaps.
        let mut config = [0u8; 12];
        config[4..8].copy_from_slice(&1u32.to_le_bytes());
        config[8..12].copy_from_slice(&1u32.to_le_bytes());
        read_config_bytes(&config, offset, data);
    }

    fn activate(&mut self, activation: Activation) {
        self.shared.lock().active = Some(Active {
            queues: activation.queues,
            interrupt: activation.interrupt,
        });
    }

    fn notify(&mut self, index: u16) {
        let mut state = self.shared.lock();
        match usize::from(index) {
            CONTROL_QUEUE => state.run_control(Instant::now(), &*self.shared.sink),
            TX_QUEUE => state.take_transmit(),
            RX_QUEUE => state.refuse_receive(),
            // The driver's buffers for events, of which there are none.
            _ => {}
        }
        drop(state);
        self.shared.changed.notify_all();
    }

    fn reset(&mut self) {
        let mut state = self.shared.lock();
        if state.phase == Phase::Running {
            self.shared.sink.stop();
        }
        state.active = None;
        state.phase = Phase::Idle;
        state.pending.clear();
        state.playing = None;
        state.clock = None;
        drop(state);
        self.shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests;
