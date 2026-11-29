// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An `ANativeWindow`, the NDK's side of a `SurfaceView`'s surface
//! (<android/native_window.h>). The window's buffers take the guest screen's
//! size and the system scales them to the view, which the app lays out in the
//! screen's proportions.

#[cfg(target_os = "android")]
pub use android::Window;
#[cfg(not(target_os = "android"))]
pub use host::Window;

#[cfg(target_os = "android")]
mod android {
    use std::ffi::c_void;

    use jni::sys::{JNIEnv, jobject};

    use crate::screen::{Area, Picture};

    const WINDOW_FORMAT_RGBX_8888: i32 = 2;

    #[repr(C)]
    struct ANativeWindow {
        _opaque: [u8; 0],
    }

    #[allow(dead_code)] // the layout is the NDK's; not every field is read
    #[repr(C)]
    struct Buffer {
        width: i32,
        height: i32,
        /// Pixels from one row to the next.
        stride: i32,
        format: i32,
        bits: *mut c_void,
        reserved: [u32; 6],
    }

    #[repr(C)]
    struct ARect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    unsafe extern "C" {
        fn ANativeWindow_fromSurface(env: *mut JNIEnv, surface: jobject) -> *mut ANativeWindow;
        fn ANativeWindow_release(window: *mut ANativeWindow);
        fn ANativeWindow_setBuffersGeometry(
            window: *mut ANativeWindow,
            width: i32,
            height: i32,
            format: i32,
        ) -> i32;
        fn ANativeWindow_lock(
            window: *mut ANativeWindow,
            buffer: *mut Buffer,
            dirty: *mut ARect,
        ) -> i32;
        fn ANativeWindow_unlockAndPost(window: *mut ANativeWindow) -> i32;
    }

    pub struct Window {
        window: *mut ANativeWindow,
        geometry: (u32, u32),
    }

    // SAFETY: ANativeWindow is reference-counted and may be used from any
    // thread; this value is only used under the screen's lock.
    unsafe impl Send for Window {}

    impl Window {
        /// The window behind an `android.view.Surface`.
        ///
        /// # Safety
        ///
        /// `env` is the calling thread's JNI environment and `surface` a live
        /// local or global reference to a `Surface`.
        pub unsafe fn from_surface(env: *mut JNIEnv, surface: jobject) -> Option<Window> {
            // SAFETY: the caller's contract. The call takes a reference that
            // `drop` releases.
            let window = unsafe { ANativeWindow_fromSurface(env, surface) };
            (!window.is_null()).then_some(Window {
                window,
                geometry: (0, 0),
            })
        }

        pub fn present(&mut self, picture: &Picture, area: Area) {
            let (width, height) = (picture.width, picture.height);
            if self.geometry != (width, height) {
                // SAFETY: a window this value holds a reference to.
                let status = unsafe {
                    ANativeWindow_setBuffersGeometry(
                        self.window,
                        width as i32,
                        height as i32,
                        WINDOW_FORMAT_RGBX_8888,
                    )
                };
                if status != 0 {
                    return;
                }
                self.geometry = (width, height);
            }
            let mut dirty = ARect {
                left: area.left as i32,
                top: area.top as i32,
                right: area.right as i32,
                bottom: area.bottom as i32,
            };
            let mut buffer = Buffer {
                width: 0,
                height: 0,
                stride: 0,
                format: 0,
                bits: std::ptr::null_mut(),
                reserved: [0; 6],
            };
            // SAFETY: the window is live; both structures are writable.
            if unsafe { ANativeWindow_lock(self.window, &mut buffer, &mut dirty) } != 0 {
                return;
            }
            // The lock widens `dirty` to everything the buffer lacks.
            let limit_x = (buffer.width.max(0) as u32).min(width);
            let limit_y = (buffer.height.max(0) as u32).min(height);
            let left = (dirty.left.max(0) as u32).min(limit_x) as usize;
            let right = (dirty.right.max(0) as u32).min(limit_x) as usize;
            let top = (dirty.top.max(0) as u32).min(limit_y) as usize;
            let bottom = (dirty.bottom.max(0) as u32).min(limit_y) as usize;
            if buffer.format == WINDOW_FORMAT_RGBX_8888 && !buffer.bits.is_null() && left < right {
                let row = width as usize * 4;
                for y in top..bottom {
                    let source = &picture.pixels[y * row + left * 4..y * row + right * 4];
                    // SAFETY: the locked buffer holds `height` rows of
                    // `stride` 4-byte pixels, and the range is within them.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            source.as_ptr(),
                            buffer
                                .bits
                                .cast::<u8>()
                                .add((y * buffer.stride as usize + left) * 4),
                            source.len(),
                        );
                    }
                }
            }
            // SAFETY: locked above.
            unsafe { ANativeWindow_unlockAndPost(self.window) };
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: the reference from_surface took.
            unsafe { ANativeWindow_release(self.window) };
        }
    }
}

/// Off Android there are no windows; this stand-in lets the rest of the crate
/// build and be tested on a development host.
#[cfg(not(target_os = "android"))]
mod host {
    use jni::sys::{JNIEnv, jobject};

    use crate::screen::{Area, Picture};

    #[allow(dead_code)] // never made here
    pub struct Window {
        _private: (),
    }

    impl Window {
        /// Always `None` off Android.
        ///
        /// # Safety
        ///
        /// None needed here; the signature is the Android one.
        pub unsafe fn from_surface(_env: *mut JNIEnv, _surface: jobject) -> Option<Window> {
            None
        }

        pub fn present(&mut self, _picture: &Picture, _area: Area) {}
    }
}
