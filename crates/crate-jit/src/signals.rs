// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Signal discipline for a thread that runs translated code.
//!
//! While a block runs, SP is not a stack: it points into the CPU's state
//! (`offsets::ANCHOR`), and the memory just below it is a software TLB. A
//! signal delivered on the current stack would have the kernel push its frame
//! right over those entries, which the guest would then translate through.
//!
//! So a vCPU thread does two things before it runs any guest code:
//!
//! - it makes sure it has an alternate signal stack, which every handler
//!   installed with `SA_ONSTACK` uses (the crash handlers of Rust's runtime,
//!   Android's runtime and Android's crash reporter are);
//! - it blocks every signal that does not report a fault of the thread's own,
//!   so that signals sent to the process (or by libraries that install their
//!   handlers without `SA_ONSTACK`) are taken by another thread.

/// The size of the alternate stack made for a thread that has none.
const STACK_SIZE: usize = 128 * 1024;

/// The signals a thread raises by what it executes. Blocking one of these does
/// not postpone it: the kernel kills the process instead.
const SYNCHRONOUS: [libc::c_int; 7] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGTRAP,
    libc::SIGABRT,
    libc::SIGSYS,
];

/// The dump request, whose handler this crate installs with `SA_ONSTACK`.
#[cfg(not(target_os = "android"))]
const OWN: Option<libc::c_int> = Some(libc::SIGUSR1);
#[cfg(target_os = "android")]
const OWN: Option<libc::c_int> = None;

/// The calling thread's signal setup for running translated code; dropping it
/// restores what the thread had. It belongs to the thread that made it.
pub(crate) struct VcpuSignals {
    old_mask: Option<libc::sigset_t>,
    /// The alternate stack made here, if the thread had none.
    stack: Option<*mut libc::c_void>,
}

impl VcpuSignals {
    pub(crate) fn enter() -> Self {
        VcpuSignals {
            stack: add_stack_if_missing(),
            old_mask: block_asynchronous(),
        }
    }
}

fn add_stack_if_missing() -> Option<*mut libc::c_void> {
    // SAFETY: a zeroed stack_t is a valid value for the kernel to overwrite.
    let mut current: libc::stack_t = unsafe { std::mem::zeroed() };
    // SAFETY: only queries the calling thread's alternate stack.
    if unsafe { libc::sigaltstack(std::ptr::null(), &mut current) } != 0 {
        return None;
    }
    if current.ss_flags & libc::SS_DISABLE == 0 {
        return None;
    }
    // SAFETY: a fresh anonymous mapping aliases nothing.
    let memory = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            STACK_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if memory == libc::MAP_FAILED {
        crate_core::debug!("no memory for an alternate signal stack");
        return None;
    }
    let stack = libc::stack_t {
        ss_sp: memory,
        ss_flags: 0,
        ss_size: STACK_SIZE,
    };
    // SAFETY: the memory is ours until the guard disables the stack again.
    if unsafe { libc::sigaltstack(&stack, std::ptr::null_mut()) } != 0 {
        // SAFETY: mapped above and not installed.
        unsafe { libc::munmap(memory, STACK_SIZE) };
        return None;
    }
    Some(memory)
}

fn block_asynchronous() -> Option<libc::sigset_t> {
    // SAFETY: zeroed sets are then initialized by the libc calls below.
    let (mut blocked, mut old): (libc::sigset_t, libc::sigset_t) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    // SAFETY: operates on our own signal sets.
    unsafe {
        libc::sigfillset(&mut blocked);
        for signal in SYNCHRONOUS.into_iter().chain(OWN) {
            libc::sigdelset(&mut blocked, signal);
        }
    }
    // SAFETY: changes only the calling thread's mask.
    let result = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut old) };
    (result == 0).then_some(old)
}

impl Drop for VcpuSignals {
    fn drop(&mut self) {
        if let Some(old) = &self.old_mask {
            // SAFETY: restores the mask `enter` saved for this thread.
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, old, std::ptr::null_mut()) };
        }
        if let Some(memory) = self.stack {
            let disable = libc::stack_t {
                ss_sp: std::ptr::null_mut(),
                ss_flags: libc::SS_DISABLE,
                ss_size: STACK_SIZE,
            };
            // SAFETY: the thread is not running on the stack here, so it can
            // be disabled and then unmapped.
            unsafe {
                if libc::sigaltstack(&disable, std::ptr::null_mut()) == 0 {
                    libc::munmap(memory, STACK_SIZE);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(signal: libc::c_int) -> bool {
        // SAFETY: a zeroed set is then filled by the query.
        let mut now: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: only queries the calling thread's mask.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut now) };
        // SAFETY: the set was filled above.
        unsafe { libc::sigismember(&now, signal) == 1 }
    }

    #[test]
    fn blocks_what_another_thread_can_take_and_restores_it() {
        std::thread::spawn(|| {
            let before = blocked(libc::SIGTERM);
            {
                let _guard = VcpuSignals::enter();
                assert!(blocked(libc::SIGTERM));
                assert!(blocked(libc::SIGPIPE));
                assert!(!blocked(libc::SIGSEGV));
                assert!(!blocked(libc::SIGBUS));
            }
            assert_eq!(blocked(libc::SIGTERM), before);
        })
        .join()
        .unwrap();
    }
}
