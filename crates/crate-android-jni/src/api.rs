// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The functions of the Java class `dev.venxsa.crate.engine.NativeBridge`
//! (the Java Native Interface Specification's names and calling convention).
//!
//! Calls that can fail return `null` for success or a message saying what
//! went wrong. No panic crosses into Java.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use jni::JNIEnv;
use jni::objects::{JByteArray, JIntArray, JObject, JObjectArray, JString};
use jni::sys::{JNI_FALSE, jboolean, jbyteArray, jfloat, jint, jstring};

use crate::hub::{AUDIO, CONSOLE, EVENTS, LOG};
use crate::vm::{self, Spec};
use crate::window::Window;
use crate::{screen, window};

/// Runs `body`, turning a panic into `fallback`.
fn guarded<T>(fallback: T, body: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or(fallback)
}

/// A new Java string, or null if the runtime cannot make one.
fn java_string(env: &JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(JString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// `null` for success, else the message.
fn outcome(env: &JNIEnv, result: Result<(), String>) -> jstring {
    match result {
        Ok(()) => std::ptr::null_mut(),
        Err(message) => java_string(env, &message),
    }
}

fn text(env: &mut JNIEnv, s: &JString) -> Result<String, String> {
    if s.is_null() {
        return Err("a string is null".into());
    }
    env.get_string(s).map(Into::into).map_err(|e| e.to_string())
}

fn optional_text(env: &mut JNIEnv, s: &JString) -> Result<Option<String>, String> {
    if s.is_null() {
        return Ok(None);
    }
    Ok(Some(text(env, s)?).filter(|s| !s.is_empty()))
}

fn ints(env: &mut JNIEnv, array: &JIntArray) -> Result<Vec<jint>, String> {
    if array.is_null() {
        return Ok(Vec::new());
    }
    let length = env.get_array_length(array).map_err(|e| e.to_string())?;
    let mut out = vec![0; length.max(0) as usize];
    env.get_int_array_region(array, 0, &mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn modes(values: &[jint]) -> Vec<(u32, u32)> {
    values
        .chunks_exact(2)
        .filter(|m| m[0] > 0 && m[1] > 0)
        .map(|m| (m[0] as u32, m[1] as u32))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn read_spec(
    env: &mut JNIEnv,
    kernel: &JString,
    initrd: &JString,
    cmdline: &JString,
    cpus: jint,
    memory_mib: jint,
    jit_mib: jint,
    disk_paths: &JObjectArray,
    disk_flags: &JIntArray,
    display_modes: &JIntArray,
    virgl: jboolean,
    network: jboolean,
    dns: &JString,
    forwards: &JIntArray,
    sound: jboolean,
) -> Result<Spec, String> {
    let flags = ints(env, disk_flags)?;
    let count = if disk_paths.is_null() {
        0
    } else {
        env.get_array_length(disk_paths)
            .map_err(|e| e.to_string())?
    };
    if count as usize != flags.len() {
        return Err("every disk needs its flags".into());
    }
    let mut disks = Vec::new();
    for (index, &flags) in (0..count).zip(&flags) {
        let element = env
            .get_object_array_element(disk_paths, index)
            .map_err(|e| e.to_string())?;
        let path = text(env, &JString::from(element))?;
        disks.push((path, flags as u32));
    }
    let forwards = ints(env, forwards)?
        .chunks_exact(3)
        .map(|f| {
            let port = |v: jint| u16::try_from(v).map_err(|_| format!("no port {v}"));
            Ok((f[0], port(f[1])?, port(f[2])?))
        })
        .collect::<Result<_, String>>()?;
    let positive = |v: jint, what: &str| u32::try_from(v).map_err(|_| format!("{v} {what}"));
    Ok(Spec {
        kernel: text(env, kernel)?,
        initrd: optional_text(env, initrd)?,
        cmdline: text(env, cmdline)?,
        cpus: positive(cpus, "CPUs")?,
        memory_mib: u64::from(positive(memory_mib, "MiB of memory")?),
        jit_mib: u64::from(positive(jit_mib, "MiB of code")?),
        disks,
        modes: modes(&ints(env, display_modes)?),
        virgl: virgl != JNI_FALSE,
        network: network != JNI_FALSE,
        dns: optional_text(env, dns)?,
        forwards,
        sound: sound != JNI_FALSE,
    })
}

/// `initVm`: makes the machine the arguments describe.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_initVm<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    kernel: JString<'l>,
    initrd: JString<'l>,
    cmdline: JString<'l>,
    cpus: jint,
    memory_mib: jint,
    jit_mib: jint,
    disk_paths: JObjectArray<'l>,
    disk_flags: JIntArray<'l>,
    display_modes: JIntArray<'l>,
    virgl: jboolean,
    network: jboolean,
    dns: JString<'l>,
    forwards: JIntArray<'l>,
    sound: jboolean,
) -> jstring {
    let result = guarded(Err("the engine failed while starting".into()), || {
        let spec = read_spec(
            &mut env,
            &kernel,
            &initrd,
            &cmdline,
            cpus,
            memory_mib,
            jit_mib,
            &disk_paths,
            &disk_flags,
            &display_modes,
            virgl,
            network,
            &dns,
            &forwards,
            sound,
        )?;
        vm::init(&spec)
    });
    outcome(&env, result)
}

/// `startVm`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_startVm<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
) -> jstring {
    let result = guarded(Err("the engine failed while starting".into()), vm::start);
    outcome(&env, result)
}

/// `stopVm`: blocks until the machine is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_stopVm<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
) {
    guarded((), vm::stop);
}

/// `setSurface`: the screen shows in the surface, or nowhere for `null`. When
/// it returns, the surface used before is no longer touched.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_setSurface<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    surface: JObject<'l>,
) {
    guarded((), || {
        let window: Option<window::Window> = if surface.as_raw().is_null() {
            None
        } else {
            // SAFETY: this thread's environment, and the Surface argument of
            // this call.
            unsafe { Window::from_surface(env.get_raw(), surface.as_raw()) }
        };
        vm::set_window(window);
    });
}

/// `sendTouchEvent`: a `MotionEvent` action at a fraction (0 to 1) of the
/// screen in each direction, the finger holding the left button.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_sendTouchEvent<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    action: jint,
    x: jfloat,
    y: jfloat,
) {
    guarded((), || vm::touch(action, x, y));
}

/// `sendKeyEvent`: an Android key code. Returns whether the guest got it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_sendKeyEvent<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    keycode: jint,
    pressed: jboolean,
) -> jboolean {
    guarded(JNI_FALSE, || match crate::keymap::linux_code(keycode) {
        Some(code) => {
            vm::key(code, pressed != JNI_FALSE);
            1
        }
        None => JNI_FALSE,
    })
}

/// `sendLinuxKey`: a Linux input event code.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_sendLinuxKey<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    code: jint,
    pressed: jboolean,
) {
    guarded((), || {
        if let Ok(code) = u16::try_from(code) {
            vm::key(code, pressed != JNI_FALSE);
        }
    });
}

/// `sendPointer`: a position (fractions of the screen) and the buttons held
/// (1 left, 2 right, 4 middle).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_sendPointer<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    x: jfloat,
    y: jfloat,
    buttons: jint,
) {
    guarded((), || {
        vm::pointer(
            crate::pointer::coordinate(x),
            crate::pointer::coordinate(y),
            (buttons & 7) as u32,
        )
    });
}

/// `sendScroll`: wheel notches, positive down and right.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_sendScroll<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    dx: jint,
    dy: jint,
) {
    guarded((), || vm::scroll(dx, dy));
}

/// `setDisplayModes`: (width, height) pairs, the preferred one first.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_setDisplayModes<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    values: JIntArray<'l>,
) {
    guarded((), || {
        if let Ok(values) = ints(&mut env, &values) {
            vm::set_modes(&modes(&values));
        }
    });
}

/// `screenInfo`: width, height and the count of frames so far; all zero
/// before the first.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_screenInfo<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
) -> jni::sys::jintArray {
    guarded(std::ptr::null_mut(), || {
        let info = {
            let screen = screen::lock();
            [
                screen.picture.width as jint,
                screen.picture.height as jint,
                screen.picture.sequence.min(jint::MAX as u64) as jint,
            ]
        };
        let Ok(array) = env.new_int_array(3) else {
            return std::ptr::null_mut();
        };
        if env.set_int_array_region(&array, 0, &info).is_err() {
            return std::ptr::null_mut();
        }
        array.into_raw()
    })
}

/// `screenPixels`: the latest frame, RGBX rows without padding, with its
/// width and height (little-endian) in the eight bytes before it, so that the
/// three cannot disagree. `null` before the first frame.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_screenPixels<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
) -> jbyteArray {
    guarded(std::ptr::null_mut(), || {
        let bytes = {
            let screen = screen::lock();
            if screen.picture.sequence == 0 {
                return std::ptr::null_mut();
            }
            let mut bytes = Vec::with_capacity(8 + screen.picture.pixels.len());
            bytes.extend_from_slice(&screen.picture.width.to_le_bytes());
            bytes.extend_from_slice(&screen.picture.height.to_le_bytes());
            bytes.extend_from_slice(&screen.picture.pixels);
            bytes
        };
        env.byte_array_from_slice(&bytes)
            .map(JByteArray::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

fn timeout(ms: jint) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

/// `readConsole`: waits up to `timeoutMs` for console output and returns at
/// most 64 KiB of it; empty when there is none.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_readConsole<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    timeout_ms: jint,
) -> jbyteArray {
    guarded(std::ptr::null_mut(), || {
        let bytes = CONSOLE.drain(64 * 1024, timeout(timeout_ms));
        env.byte_array_from_slice(&bytes)
            .map(JByteArray::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

/// `writeConsole`: how many bytes the console took.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_writeConsole<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    bytes: JByteArray<'l>,
) -> jint {
    guarded(0, || {
        env.convert_byte_array(&bytes)
            .map(|b| vm::console_write(&b) as jint)
            .unwrap_or(0)
    })
}

/// `waitEvent`: the next event within `timeoutMs`, or `null`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_waitEvent<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    timeout_ms: jint,
) -> jstring {
    guarded(std::ptr::null_mut(), || {
        match EVENTS.pop(timeout(timeout_ms)) {
            Some(event) => java_string(&env, &event.encode()),
            None => std::ptr::null_mut(),
        }
    })
}

/// `readLog`: the engine's waiting log lines, one per line as
/// "level|message", or `null`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_readLog<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    timeout_ms: jint,
) -> jstring {
    guarded(std::ptr::null_mut(), || {
        let lines = LOG.drain(256, timeout(timeout_ms));
        if lines.is_empty() {
            return std::ptr::null_mut();
        }
        let lines: Vec<String> = lines.iter().map(|l| l.replace('\n', " ")).collect();
        java_string(&env, &lines.join("\n"))
    })
}

/// `readAudio`: fills `buffer` with samples, waiting up to `timeoutMs`.
/// Returns `[bytes, rate, channels, playing]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_readAudio<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    buffer: JByteArray<'l>,
    timeout_ms: jint,
) -> jni::sys::jintArray {
    guarded(std::ptr::null_mut(), || {
        let Ok(length) = env.get_array_length(&buffer) else {
            return std::ptr::null_mut();
        };
        let mut samples = vec![0u8; length.max(0) as usize];
        let chunk = AUDIO.read(&mut samples, timeout(timeout_ms));
        // Java's bytes are signed; the bits are the same.
        let signed: Vec<i8> = samples[..chunk.bytes].iter().map(|&b| b as i8).collect();
        if env.set_byte_array_region(&buffer, 0, &signed).is_err() {
            return std::ptr::null_mut();
        }
        let info = [
            chunk.bytes as jint,
            chunk.rate as jint,
            chunk.channels as jint,
            jint::from(AUDIO.is_playing()),
        ];
        let Ok(array) = env.new_int_array(4) else {
            return std::ptr::null_mut();
        };
        if env.set_int_array_region(&array, 0, &info).is_err() {
            return std::ptr::null_mut();
        }
        array.into_raw()
    })
}

/// `setDnsServer`: for when the phone moves to another network.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_setDnsServer<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    server: JString<'l>,
) {
    guarded((), || {
        if let Ok(server) = text(&mut env, &server) {
            vm::set_dns(&server);
        }
    });
}

/// `setLogLevel`: 0 errors, 1 warnings, 2 information, 3 debugging.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_setLogLevel<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    level: jint,
) {
    guarded((), || vm::set_log_level(level));
}

/// `jitSelfTest`: `null` if translated code can run in this process.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_venxsa_crate_engine_NativeBridge_jitSelfTest<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
) -> jstring {
    let result = guarded(Err("the test failed".into()), vm::jit_self_test);
    outcome(&env, result)
}
