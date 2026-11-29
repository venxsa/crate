// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Link settings of the Android library.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libcrate.so");
    // Android 15 and later may run with 16 KiB pages, which need segments
    // aligned to them (NDK r26 still defaults to 4 KiB).
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,max-page-size=16384");
    // ANativeWindow and the system log.
    println!("cargo:rustc-link-lib=dylib=android");
    println!("cargo:rustc-link-lib=dylib=log");
}
