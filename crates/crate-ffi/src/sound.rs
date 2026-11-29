// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! crate.h's sound device: a virtio-snd playback stream whose samples reach
//! the app's callbacks.

use std::ffi::c_void;

use crate_core::audio::{AudioSink, PcmFormat};

use crate::config::{Config, with};
use crate::{Context, Status, fail};

pub type SoundStartFn = unsafe extern "C" fn(*mut c_void, u32, u32);
pub type SoundPlayFn = unsafe extern "C" fn(*mut c_void, *const u8, usize);
pub type SoundStopFn = unsafe extern "C" fn(*mut c_void);

/// `crate_sound_callbacks`, as laid out in crate.h.
#[repr(C)]
pub struct SoundCallbacks {
    pub size: usize,
    pub context: *mut c_void,
    pub start: Option<SoundStartFn>,
    pub play: Option<SoundPlayFn>,
    pub stop: Option<SoundStopFn>,
}

/// The app's sound callbacks, copied out of its struct.
#[derive(Clone, Copy)]
pub(crate) struct AppSound {
    context: Context,
    start: Option<SoundStartFn>,
    play: SoundPlayFn,
    stop: Option<SoundStopFn>,
}

impl AudioSink for AppSound {
    fn start(&self, format: PcmFormat) {
        if let Some(start) = self.start {
            // SAFETY: the app's callback, with its own context.
            unsafe { start(self.context.get(), format.rate, u32::from(format.channels)) };
        }
    }

    fn play(&self, pcm: &[u8]) {
        // SAFETY: as above; the samples live for the call.
        unsafe { (self.play)(self.context.get(), pcm.as_ptr(), pcm.len()) };
    }

    fn stop(&self) {
        if let Some(stop) = self.stop {
            // SAFETY: as above.
            unsafe { stop(self.context.get()) };
        }
    }
}

/// `crate_config_add_sound`.
///
/// # Safety
///
/// As for `crate_config_free`; `callbacks` is NULL or a complete struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn crate_config_add_sound(
    config: *mut Config,
    callbacks: *const SoundCallbacks,
) -> Status {
    // SAFETY: the caller's contract.
    unsafe {
        with(config, |c| {
            let Some(callbacks) = callbacks.as_ref() else {
                return fail(Status::InvalidArgument, "the sound callbacks are NULL");
            };
            if callbacks.size < std::mem::size_of::<SoundCallbacks>() {
                return fail(Status::InvalidArgument, "the sound callbacks are too short");
            }
            let Some(play) = callbacks.play else {
                return fail(Status::InvalidArgument, "sound needs a play callback");
            };
            if c.sound.is_some() {
                return fail(Status::InvalidArgument, "virt takes one sound device");
            }
            c.sound = Some(AppSound {
                context: Context(callbacks.context),
                start: callbacks.start,
                play,
                stop: callbacks.stop,
            });
            Status::Ok
        })
    }
}
