// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The process's one machine, made and driven through crate's C API.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::{Mutex, RwLock, RwLockReadGuard};

use crate_ffi::{
    CFrame, ConsoleCallbacks, DisplayCallbacks, DisplayMode, Machine, SoundCallbacks, Status,
};

use crate::hub::{AUDIO, CONSOLE, EVENTS, Event, LOG};
use crate::screen::{self, Area, Picture};
use crate::window::Window;

const BACKEND_JIT: c_int = 1;
const GPU_2D: c_int = 0;
const GPU_VIRGL: c_int = 1;
const CONSOLE_SERIAL: c_int = 0;
const STATE_STOPPED: c_int = 3;
const REASON_ERROR: c_int = 4;

/// What the app asks a machine to be.
#[derive(Clone, Debug, Default)]
pub struct Spec {
    pub kernel: String,
    pub initrd: Option<String>,
    pub cmdline: String,
    pub cpus: u32,
    pub memory_mib: u64,
    /// Memory for translated code, shared by the CPUs.
    pub jit_mib: u64,
    /// (path, `CRATE_DISK_*` flags), vda first.
    pub disks: Vec<(String, u32)>,
    /// (width, height), the preferred one first.
    pub modes: Vec<(u32, u32)>,
    pub virgl: bool,
    pub network: bool,
    pub dns: Option<String>,
    /// (0 TCP or 1 UDP, port on the phone's loopback, port in the guest).
    pub forwards: Vec<(i32, u16, u16)>,
    pub sound: bool,
}

struct Handle {
    machine: *mut Machine,
    /// The pointer's buttons, as last sent.
    buttons: Mutex<u32>,
}

// SAFETY: crate.h lets any thread call a machine's functions; `VM`'s lock
// keeps the pointer from being freed while one uses it.
unsafe impl Send for Handle {}
// SAFETY: as for Send.
unsafe impl Sync for Handle {}

static VM: RwLock<Option<Handle>> = RwLock::new(None);

fn read() -> RwLockReadGuard<'static, Option<Handle>> {
    VM.read().unwrap_or_else(|e| e.into_inner())
}

fn last_error() -> String {
    // SAFETY: a NUL-terminated string, valid until this thread's next failure.
    unsafe { CStr::from_ptr(crate_ffi::crate_last_error()) }
        .to_string_lossy()
        .into_owned()
}

fn check(status: Status) -> Result<(), String> {
    if status == Status::Ok {
        Ok(())
    } else {
        Err(last_error())
    }
}

fn c_string(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| format!("{s:?} holds a NUL character"))
}

// ------------------------------------------------ the engine's callbacks

unsafe extern "C" fn console_output(_: *mut c_void, _: u32, bytes: *const u8, length: usize) {
    if bytes.is_null() {
        return;
    }
    // SAFETY: the engine passes `length` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(bytes, length) };
    CONSOLE.extend(bytes.iter().copied());
}

unsafe extern "C" fn console_input_ready(_: *mut c_void, _: u32) {
    EVENTS.push(Event::InputReady);
}

unsafe extern "C" fn display_frame(_: *mut c_void, _: u32, frame: *const CFrame) {
    // SAFETY: the engine passes a frame that lives for the call.
    let Some(frame) = (unsafe { frame.as_ref() }) else {
        return;
    };
    let (height, stride) = (frame.height as usize, frame.stride as usize);
    if frame.pixels.is_null() || height == 0 {
        return;
    }
    let length = stride * (height - 1) + frame.width as usize * 4;
    // SAFETY: a frame's rows are `stride` bytes apart, the last at least
    // `width` pixels long.
    let pixels = unsafe { std::slice::from_raw_parts(frame.pixels, length) };
    let dirty = Area {
        left: frame.dirty_x,
        top: frame.dirty_y,
        right: frame.dirty_x.saturating_add(frame.dirty_width),
        bottom: frame.dirty_y.saturating_add(frame.dirty_height),
    };
    screen::lock().frame(frame.width, frame.height, stride, pixels, dirty);
}

unsafe extern "C" fn sound_start(_: *mut c_void, rate: u32, channels: u32) {
    AUDIO.start(rate, channels);
}

unsafe extern "C" fn sound_play(_: *mut c_void, samples: *const u8, length: usize) {
    if samples.is_null() {
        return;
    }
    // SAFETY: the engine passes `length` readable bytes.
    AUDIO.play(unsafe { std::slice::from_raw_parts(samples, length) });
}

unsafe extern "C" fn sound_stop(_: *mut c_void) {
    AUDIO.stop();
}

unsafe extern "C" fn state_changed(_: *mut c_void, state: c_int, reason: c_int) {
    // crate.h: this thread can ask why a machine stopped with an error.
    let message = if state == STATE_STOPPED && reason == REASON_ERROR {
        last_error()
    } else {
        String::new()
    };
    EVENTS.push(Event::State {
        state,
        reason,
        message,
    });
}

unsafe extern "C" fn log_line(_: *mut c_void, level: c_int, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: the engine passes a NUL-terminated string.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    system_log(level, &text);
    LOG.push(format!("{level}|{text}"));
}

#[cfg(target_os = "android")]
fn system_log(level: c_int, message: &str) {
    unsafe extern "C" {
        fn __android_log_write(priority: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
    // ANDROID_LOG_ERROR, WARN, INFO and DEBUG for crate's four levels.
    let priority = match level {
        0 => 6,
        1 => 5,
        2 => 4,
        _ => 3,
    };
    if let Ok(text) = CString::new(message) {
        // SAFETY: two NUL-terminated strings.
        unsafe { __android_log_write(priority, c"crate".as_ptr(), text.as_ptr()) };
    }
}

#[cfg(not(target_os = "android"))]
fn system_log(level: c_int, message: &str) {
    eprintln!("crate: {level}: {message}");
}

/// Sends the engine's log to the system log and the app. `level` is a
/// `crate_log_level`: 0 errors to 3 debug.
pub fn set_log_level(level: i32) {
    // SAFETY: the callback uses no context and is valid for the process.
    unsafe { crate_ffi::crate_set_log_callback(Some(log_line), std::ptr::null_mut(), level) };
}

// ------------------------------------------------------------ lifecycle

/// Frees a config when it goes out of scope.
struct ConfigGuard(*mut crate_ffi::Config);

impl Drop for ConfigGuard {
    fn drop(&mut self) {
        // SAFETY: from crate_config_new, freed once.
        unsafe { crate_ffi::crate_config_free(self.0) };
    }
}

fn configure(config: *mut crate_ffi::Config, spec: &Spec) -> Result<(), String> {
    let kernel = c_string(&spec.kernel)?;
    let cmdline = c_string(&spec.cmdline)?;
    let memory = (spec.memory_mib & !1) << 20;
    let jit = usize::try_from(spec.jit_mib << 20).map_err(|_| "too much code memory")?;
    // SAFETY: a live config and NUL-terminated strings.
    unsafe {
        check(crate_ffi::crate_config_set_cpu_backend(config, BACKEND_JIT))?;
        check(crate_ffi::crate_config_set_cpus(config, spec.cpus))?;
        check(crate_ffi::crate_config_set_memory(config, memory))?;
        check(crate_ffi::crate_config_set_jit_size(config, jit))?;
        check(crate_ffi::crate_config_set_kernel(config, kernel.as_ptr()))?;
        check(crate_ffi::crate_config_set_cmdline(
            config,
            cmdline.as_ptr(),
        ))?;
    }
    if let Some(initrd) = &spec.initrd {
        let initrd = c_string(initrd)?;
        // SAFETY: as above.
        check(unsafe { crate_ffi::crate_config_set_initrd(config, initrd.as_ptr()) })?;
    }
    for (path, flags) in &spec.disks {
        let path = c_string(path)?;
        // SAFETY: as above.
        check(unsafe { crate_ffi::crate_config_add_disk(config, path.as_ptr(), *flags) })?;
    }
    if spec.network {
        configure_network(config, spec)?;
    }
    let console = ConsoleCallbacks {
        size: std::mem::size_of::<ConsoleCallbacks>(),
        context: std::ptr::null_mut(),
        output: Some(console_output),
        input_ready: Some(console_input_ready),
    };
    // SAFETY: a live config and a complete callback struct.
    check(unsafe {
        crate_ffi::crate_config_add_console(config, CONSOLE_SERIAL, &console, std::ptr::null_mut())
    })?;
    let display = DisplayCallbacks {
        size: std::mem::size_of::<DisplayCallbacks>(),
        context: std::ptr::null_mut(),
        frame: Some(display_frame),
    };
    let gpu = if spec.virgl { GPU_VIRGL } else { GPU_2D };
    // SAFETY: as above.
    check(unsafe {
        crate_ffi::crate_config_add_display(config, gpu, &display, std::ptr::null_mut())
    })?;
    if !spec.modes.is_empty() {
        let modes = display_modes(&spec.modes);
        // SAFETY: `modes` holds that many.
        check(unsafe {
            crate_ffi::crate_config_set_display_modes(config, 0, modes.as_ptr(), modes.len())
        })?;
    }
    // A keyboard and a tablet.
    // SAFETY: a live config.
    check(unsafe { crate_ffi::crate_config_add_input(config, 3) })?;
    if spec.sound {
        let sound = SoundCallbacks {
            size: std::mem::size_of::<SoundCallbacks>(),
            context: std::ptr::null_mut(),
            start: Some(sound_start),
            play: Some(sound_play),
            stop: Some(sound_stop),
        };
        // SAFETY: a live config and a complete callback struct.
        check(unsafe { crate_ffi::crate_config_add_sound(config, &sound) })?;
    }
    // SAFETY: the callback uses no context.
    check(unsafe {
        crate_ffi::crate_config_set_state_callback(
            config,
            Some(state_changed),
            std::ptr::null_mut(),
        )
    })
}

fn configure_network(config: *mut crate_ffi::Config, spec: &Spec) -> Result<(), String> {
    let mut network = 0;
    // SAFETY: a live config and a writable index.
    check(unsafe { crate_ffi::crate_config_add_network(config, &mut network) })?;
    if let Some(dns) = &spec.dns {
        let dns = c_string(dns)?;
        // SAFETY: as above, with a NUL-terminated string.
        check(unsafe { crate_ffi::crate_config_set_network_dns(config, network, dns.as_ptr()) })?;
    }
    for &(protocol, host, guest) in &spec.forwards {
        // SAFETY: as above. Forwards listen on loopback only, so nothing on
        // the phone's networks reaches the guest through them.
        check(unsafe {
            crate_ffi::crate_config_add_port_forward(
                config,
                network,
                protocol,
                c"127.0.0.1".as_ptr(),
                host,
                guest,
            )
        })?;
    }
    Ok(())
}

fn display_modes(modes: &[(u32, u32)]) -> Vec<DisplayMode> {
    modes
        .iter()
        .map(|&(width, height)| DisplayMode { width, height })
        .collect()
}

/// Makes the machine. It does not run until [`start`].
pub fn init(spec: &Spec) -> Result<(), String> {
    let mut vm = VM.write().unwrap_or_else(|e| e.into_inner());
    if vm.is_some() {
        return Err("a machine already exists; stop it first".into());
    }
    CONSOLE.clear();
    EVENTS.clear();
    AUDIO.reset();
    screen::lock().picture = Picture::empty();
    // SAFETY: a NUL-terminated machine name.
    let config = ConfigGuard(unsafe { crate_ffi::crate_config_new(c"virt".as_ptr()) });
    if config.0.is_null() {
        return Err(last_error());
    }
    configure(config.0, spec)?;
    let mut machine = std::ptr::null_mut();
    // SAFETY: a live config and a writable pointer.
    check(unsafe { crate_ffi::crate_machine_create(config.0, &mut machine) })?;
    if screen::lock().window.is_some() {
        // SAFETY: the machine just made.
        unsafe { crate_ffi::crate_display_set_active(machine, 0, true) };
    }
    *vm = Some(Handle {
        machine,
        buttons: Mutex::new(0),
    });
    Ok(())
}

pub fn start() -> Result<(), String> {
    match &*read() {
        // SAFETY: live while the lock is held.
        Some(vm) => check(unsafe { crate_ffi::crate_machine_start(vm.machine) }),
        None => Err("no machine".into()),
    }
}

/// Stops the machine if it runs and frees it. It returns once the machine's
/// threads have finished, so it must not be called on the app's main thread.
pub fn stop() {
    if let Some(vm) = &*read() {
        // SAFETY: live while the lock is held.
        unsafe { crate_ffi::crate_machine_kill(vm.machine) };
    }
    let taken = VM.write().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(vm) = taken {
        // SAFETY: taken out of `VM`, so nothing else can reach it.
        unsafe { crate_ffi::crate_machine_free(vm.machine) };
    }
    AUDIO.reset();
}

/// Runs `body` with the machine, if there is one.
fn with(body: impl FnOnce(&Handle)) {
    if let Some(vm) = &*read() {
        body(vm);
    }
}

/// Shows the screen in `window`, or nowhere. The guest's frames are only
/// fetched while there is a window.
pub fn set_window(window: Option<Window>) {
    let shown = window.is_some();
    // Frames go to the picture, so a viewer that comes back sees the last
    // one while the whole new one is on its way.
    screen::lock().set_window(window);
    // SAFETY: live while the lock is held.
    with(|vm| unsafe { crate_ffi::crate_display_set_active(vm.machine, 0, shown) });
}

pub fn set_modes(modes: &[(u32, u32)]) {
    let modes = display_modes(modes);
    if modes.is_empty() {
        return;
    }
    with(|vm| {
        // SAFETY: live while the lock is held; `modes` holds that many.
        let status = unsafe {
            crate_ffi::crate_display_set_modes(vm.machine, 0, modes.as_ptr(), modes.len())
        };
        if status != Status::Ok {
            LOG.push(format!("1|{}", last_error()));
        }
    });
}

/// How many bytes the console took.
pub fn console_write(bytes: &[u8]) -> usize {
    let mut taken = 0;
    with(|vm| {
        // SAFETY: live while the lock is held.
        taken =
            unsafe { crate_ffi::crate_console_write(vm.machine, 0, bytes.as_ptr(), bytes.len()) };
    });
    taken
}

pub fn key(code: u16, down: bool) {
    // SAFETY: live while the lock is held.
    with(|vm| unsafe { crate_ffi::crate_input_key(vm.machine, code, down) });
}

/// Moves the pointer and sets which buttons are held (1 left, 2 right,
/// 4 middle).
pub fn pointer(x: u32, y: u32, buttons: u32) {
    with(|vm| {
        let mut held = vm.buttons.lock().unwrap_or_else(|e| e.into_inner());
        *held = buttons;
        // SAFETY: live while the lock is held.
        unsafe { crate_ffi::crate_input_pointer(vm.machine, x, y, buttons) };
    });
}

/// A touch at a fraction of the screen, pressing the left button.
pub fn touch(action: i32, x: f32, y: f32) {
    with(|vm| {
        let mut held = vm.buttons.lock().unwrap_or_else(|e| e.into_inner());
        let Some(buttons) = crate::pointer::after_touch(*held, action) else {
            return;
        };
        *held = buttons;
        let (x, y) = (crate::pointer::coordinate(x), crate::pointer::coordinate(y));
        // SAFETY: live while the lock is held.
        unsafe { crate_ffi::crate_input_pointer(vm.machine, x, y, buttons) };
    });
}

pub fn scroll(dx: i32, dy: i32) {
    // SAFETY: live while the lock is held.
    with(|vm| unsafe { crate_ffi::crate_input_scroll(vm.machine, dx, dy) });
}

pub fn set_dns(server: &str) {
    let Ok(server) = c_string(server) else {
        return;
    };
    with(|vm| {
        // SAFETY: live while the lock is held; a NUL-terminated string. A
        // machine without a network refuses, which matters to nobody.
        unsafe { crate_ffi::crate_machine_set_dns_server(vm.machine, 0, server.as_ptr()) };
    });
}

/// Whether translated code can run here: makes the two mappings the
/// translator uses, writes a function through one and calls it through the
/// other.
#[cfg(target_arch = "aarch64")]
pub fn jit_self_test() -> Result<(), String> {
    use crate_host::jit::JitRegion;
    let region = JitRegion::new_dual(64 * 1024).map_err(|e| e.to_string())?;
    // movz w0, #0x4a17; ret
    let code = [0x5289_42e0u32, 0xd65f_03c0];
    region.writer().write_words(0, &code);
    region.flush(0, 8);
    // SAFETY: the two words are a whole function under the C ABI.
    let function: extern "C" fn() -> u32 =
        unsafe { std::mem::transmute::<*const u8, extern "C" fn() -> u32>(region.exec_base()) };
    match function() {
        0x4a17 => Ok(()),
        other => Err(format!("the test function returned {other:#x}")),
    }
}

#[cfg(not(target_arch = "aarch64"))]
pub fn jit_self_test() -> Result<(), String> {
    Err("the translator needs an arm64 device".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn translated_code_runs() {
        jit_self_test().unwrap();
    }

    #[test]
    fn without_a_machine_calls_do_nothing() {
        assert!(start().is_err());
        assert_eq!(console_write(b"x"), 0);
        key(30, true);
        touch(0, 0.5, 0.5);
        scroll(0, 1);
        stop();
    }
}
