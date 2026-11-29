// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Android app's side of the engine, built as `libcrate.so`.
//!
//! The functions Java sees are in [`api`] (class
//! `dev.venxsa.crate.engine.NativeBridge`). They wrap the C API of
//! `include/crate.h`. The engine's threads never call into Java: what they
//! produce (console output, state changes, log lines, sound) waits in the
//! queues of [`hub`] until a thread of the app's asks for it, so no vCPU
//! thread is ever attached to the Java runtime. Frames go straight to the
//! `ANativeWindow` of the app's `SurfaceView` ([`screen`], [`window`]).

pub mod api;
pub mod hub;
pub mod keymap;
pub mod pointer;
pub mod screen;
pub mod vm;
pub mod window;
