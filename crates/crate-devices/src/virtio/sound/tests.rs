// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The device is driven here with a clock of the test's own: no playback
//! thread, `step` called with chosen instants.

use crate_core::irq::{IrqLine, LevelRecorder};
use crate_core::memory::GuestMemory;

use super::super::queue::QueueConfig;
use super::super::queue::testing::{self, DATA, Driver};
use super::*;

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<String>>,
    samples: Mutex<Vec<u8>>,
}

impl AudioSink for Recorder {
    fn start(&self, format: PcmFormat) {
        self.events
            .lock()
            .unwrap()
            .push(format!("start {} {}", format.rate, format.channels));
    }
    fn play(&self, pcm: &[u8]) {
        self.samples.lock().unwrap().extend_from_slice(pcm);
    }
    fn stop(&self) {
        self.events.lock().unwrap().push("stop".into());
    }
}

struct Machine {
    shared: Arc<Shared>,
    sink: Arc<Recorder>,
    memory: Arc<GuestMemory>,
    control: Driver,
    tx: Driver,
    /// The next free byte of guest data.
    next: u64,
}

fn rings(index: u64) -> QueueConfig {
    let base = testing::RAM_BASE + index * 0x3000;
    QueueConfig {
        size: 16,
        ready: true,
        desc: base,
        driver: base + 0x1000,
        device: base + 0x2000,
    }
}

impl Machine {
    fn new() -> Self {
        let memory = testing::memory();
        let sink = Arc::new(Recorder::default());
        let shared = new_shared(sink.clone());
        let queues = (0..4)
            .map(|i| Queue::new(memory.clone(), rings(i)))
            .collect();
        let line = IrqLine::new(Arc::new(LevelRecorder::default()), 0);
        shared.lock().active = Some(Active {
            queues,
            interrupt: Interrupt::new(line),
        });
        Machine {
            shared,
            sink,
            control: Driver::at(memory.clone(), rings(0)),
            tx: Driver::at(memory.clone(), rings(2)),
            memory,
            next: DATA,
        }
    }

    fn buffer(&mut self, len: usize) -> u64 {
        let at = self.next;
        self.next += (len as u64 + 15) & !15;
        at
    }

    /// Sends a control request and returns the reply.
    fn request(&mut self, words: &[u32], bytes: &[u8], now: Instant) -> Vec<u8> {
        let mut request: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        request.extend_from_slice(bytes);
        let at = self.buffer(request.len());
        self.memory.write(at, &request).unwrap();
        let reply = self.buffer(128);
        self.control
            .offer(&[(at, request.len() as u32, false), (reply, 128, true)]);
        self.shared.lock().run_control(now, &*self.sink);
        let (_, len) = self.control.take_used().expect("a reply");
        let mut out = vec![0; len as usize];
        self.memory.read(reply, &mut out).unwrap();
        out
    }

    fn command(&mut self, code: u32, now: Instant) -> u32 {
        let reply = self.request(&[code, 0], &[], now);
        u32::from_le_bytes(reply[..4].try_into().unwrap())
    }

    fn set_params(&mut self, channels: u8, format: u8, rate: u8, now: Instant) -> u32 {
        let reply = self.request(
            &[R_PCM_SET_PARAMS, 0, 19_200, 4_800, 0],
            &[channels, format, rate, 0],
            now,
        );
        u32::from_le_bytes(reply[..4].try_into().unwrap())
    }

    /// Queues `frames` stereo frames; returns where the status goes.
    fn transmit(&mut self, frames: usize, fill: u8) -> u64 {
        let mut data = 0u32.to_le_bytes().to_vec();
        data.resize(4 + frames * 4, fill);
        let at = self.buffer(data.len());
        self.memory.write(at, &data).unwrap();
        let status = self.buffer(8);
        self.tx
            .offer(&[(at, data.len() as u32, false), (status, 8, true)]);
        self.shared.lock().take_transmit();
        status
    }

    fn step(&mut self, now: Instant) -> Option<Instant> {
        self.shared.lock().step(now, &*self.sink)
    }

    fn status_at(&self, at: u64) -> u32 {
        self.memory.read_u32(at).unwrap()
    }
}

#[test]
fn describes_one_playback_stream() {
    let mut m = Machine::new();
    let now = Instant::now();
    let reply = m.request(&[R_PCM_INFO, 0, 1, 32], &[], now);
    assert_eq!(reply.len(), 36);
    assert_eq!(reply[..4], S_OK.to_le_bytes());
    assert_eq!(reply[4 + 24], D_OUTPUT);
    assert_eq!(reply[4 + 26], 2);
    let reply = m.request(&[R_CHMAP_INFO, 0, 1, 24], &[], now);
    assert_eq!(reply.len(), 28);
    let reply = m.request(&[R_PCM_INFO, 1, 1, 32], &[], now);
    assert_eq!(reply, S_BAD_MSG.to_le_bytes());
    let reply = m.request(&[R_JACK_INFO, 0, 1, 24], &[], now);
    assert_eq!(reply, S_BAD_MSG.to_le_bytes());
}

#[test]
fn buffers_come_back_when_they_have_played() {
    let mut m = Machine::new();
    let start = Instant::now();
    assert_eq!(m.set_params(2, FMT_S16, 7, start), S_OK);
    assert_eq!(m.command(R_PCM_PREPARE, start), S_OK);
    // 480 frames at 48 kHz are 10 ms.
    let first = m.transmit(480, 1);
    let second = m.transmit(480, 2);
    assert_eq!(m.step(start), None, "nothing plays before START");
    assert_eq!(m.command(R_PCM_START, start), S_OK);
    let ms = Duration::from_millis;
    assert_eq!(m.step(start), Some(start + ms(10)));
    assert!(m.tx.take_used().is_none());
    assert_eq!(m.sink.samples.lock().unwrap().len(), 1920);
    // A little late: the second's time still begins where the first ended.
    assert_eq!(m.step(start + ms(12)), Some(start + ms(20)));
    assert_eq!(m.tx.take_used().map(|u| u.1), Some(8));
    assert_eq!(m.status_at(first), S_OK);
    assert_eq!(m.step(start + ms(20)), None);
    assert!(m.tx.take_used().is_some());
    assert_eq!(m.status_at(second), S_OK);
    let samples = m.sink.samples.lock().unwrap().clone();
    assert_eq!(samples.len(), 3840);
    assert_eq!((samples[0], samples[3839]), (1, 2));
    assert_eq!(*m.sink.events.lock().unwrap(), ["start 48000 2"]);
}

#[test]
fn stop_holds_buffers_and_release_returns_them() {
    let mut m = Machine::new();
    let start = Instant::now();
    let ms = Duration::from_millis;
    m.set_params(2, FMT_S16, 7, start);
    m.command(R_PCM_PREPARE, start);
    m.transmit(480, 0);
    m.transmit(480, 0);
    m.command(R_PCM_START, start);
    m.step(start);
    assert_eq!(m.command(R_PCM_STOP, start + ms(4)), S_OK);
    assert_eq!(m.step(start + ms(50)), None);
    assert!(m.tx.take_used().is_none());
    m.command(R_PCM_START, start + ms(100));
    assert_eq!(
        m.step(start + ms(100)),
        Some(start + ms(106)),
        "6 ms were left"
    );
    m.command(R_PCM_STOP, start + ms(101));
    assert_eq!(m.command(R_PCM_RELEASE, start + ms(102)), S_OK);
    assert!(m.tx.take_used().is_some());
    assert!(m.tx.take_used().is_some());
    assert!(m.tx.take_used().is_none());
}

#[test]
fn refuses_wrong_parameters_and_orders() {
    let mut m = Machine::new();
    let now = Instant::now();
    assert_eq!(m.command(R_PCM_START, now), S_BAD_MSG);
    assert_eq!(m.set_params(6, FMT_S16, 7, now), S_NOT_SUPP);
    assert_eq!(m.set_params(2, 17, 7, now), S_NOT_SUPP);
    assert_eq!(m.set_params(2, FMT_S16, 3, now), S_NOT_SUPP);
    let early = m.transmit(10, 0);
    assert_eq!(m.status_at(early), S_IO_ERR);
}
