// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Where a sound device's samples go: the host's audio output, behind a
//! trait the app implements.

/// The samples of a stream: signed 16-bit little-endian, interleaved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    /// Frames a second.
    pub rate: u32,
    pub channels: u8,
}

impl PcmFormat {
    /// Bytes of one frame (a sample for every channel).
    pub fn frame_bytes(self) -> u32 {
        2 * u32::from(self.channels)
    }
}

/// The host's side of a playback stream. The device paces the guest by its
/// own clock and hands each buffer over when its time to play begins, so no
/// call may block: a sink that falls behind drops samples. None of these may
/// call back into the machine.
pub trait AudioSink: Send + Sync {
    /// The guest started (or resumed) playing in `format`.
    fn start(&self, format: PcmFormat);
    /// The next samples, whole frames in the format last started.
    fn play(&self, pcm: &[u8]);
    /// The guest stopped or paused.
    fn stop(&self);
}
