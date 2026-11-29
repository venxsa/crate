// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

/// A file in the temporary directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Scratch(std::env::temp_dir().join(format!("crate-qcow2-{}-{n}-{name}", std::process::id())))
    }

    fn file(&self) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.0)
            .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn open(scratch: &Scratch) -> Qcow2 {
    Qcow2::new(scratch.file(), false, Flush::Data).unwrap()
}

/// A fixed pseudo-random sequence.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Writes at random places, keeping `model` in step.
fn scribble(disk: &Qcow2, model: &mut [u8], seed: u64, rounds: usize) {
    let mut random = Random(seed);
    for round in 0..rounds {
        let at = random.next() as usize % model.len();
        let len = (random.next() as usize % 20_000 + 1).min(model.len() - at);
        let data: Vec<u8> = (0..len).map(|i| (i + round) as u8).collect();
        disk.write_at(&data, at as u64).unwrap();
        model[at..at + len].copy_from_slice(&data);
    }
}

fn contents(disk: &Qcow2) -> Vec<u8> {
    let mut all = vec![0xaa; disk.len() as usize];
    disk.read_at(&mut all, 0).unwrap();
    all
}

/// Every cluster's count equals the number of references to it.
fn counts_are_exact(disk: &Qcow2) {
    let mut state = disk.lock();
    let cluster = disk.cluster();
    let mut expected: HashMap<u64, u64> = HashMap::new();
    let mut count = |offset: u64| *expected.entry(offset / cluster).or_insert(0) += 1;
    count(0);
    for i in 0..(state.refcount_table.len() as u64 * 8).div_ceil(cluster) {
        count(state.refcount_table_offset + i * cluster);
    }
    for &block in state.refcount_table.iter().filter(|&&b| b != 0) {
        count(block);
    }
    for i in 0..(state.l1.len() as u64 * 8).div_ceil(cluster) {
        count(disk.l1_offset + i * cluster);
    }
    for l1 in state.l1.clone() {
        let table = l1 & OFFSET_MASK;
        if table == 0 {
            continue;
        }
        count(table);
        disk.l2_table(&mut state, table).unwrap();
        for entry in state.l2_cache[&table].clone() {
            if entry & OFFSET_MASK != 0 {
                count(entry & OFFSET_MASK);
            }
        }
    }
    let end = disk.file.metadata().unwrap().len().div_ceil(cluster) + 1;
    for index in 0..end {
        assert_eq!(
            disk.refcount(&mut state, index).unwrap(),
            expected.get(&index).copied().unwrap_or(0),
            "cluster {index}"
        );
    }
}

#[test]
fn a_new_image_reads_zeros_and_keeps_writes() {
    for cluster_bits in [9, 12, 16] {
        let scratch = Scratch::new("new");
        format(&scratch.file(), 3 << 20, cluster_bits).unwrap();
        let mut model = vec![0; 3 << 20];
        {
            let disk = open(&scratch);
            assert_eq!(disk.len(), 3 << 20);
            assert_eq!(contents(&disk), model);
            scribble(&disk, &mut model, 1 + u64::from(cluster_bits), 200);
            assert_eq!(contents(&disk), model, "cluster_bits {cluster_bits}");
            counts_are_exact(&disk);
            disk.flush().unwrap();
        }
        assert_eq!(contents(&open(&scratch)), model, "after reopening");
    }
}

#[test]
fn the_refcount_table_grows() {
    // 512-byte clusters: one table cluster counts 64 * 256 clusters, 8 MiB.
    let scratch = Scratch::new("grow");
    format(&scratch.file(), 12 << 20, 9).unwrap();
    let disk = open(&scratch);
    let data: Vec<u8> = (0..12 << 20).map(|i: u32| (i / 7) as u8).collect();
    disk.write_at(&data, 0).unwrap();
    assert!(disk.lock().refcount_table.len() > 64);
    assert_eq!(contents(&disk), data);
    counts_are_exact(&disk);
    drop(disk);
    assert_eq!(contents(&open(&scratch)), data);
}

#[test]
fn refcounts_of_every_width() {
    for order in 0..=6 {
        let mut block = vec![0u8; 64];
        let max = if order == 6 {
            u64::MAX
        } else {
            (1u64 << (1 << order)) - 1
        };
        let entries = (64 * 8) >> order;
        for i in 0..entries {
            refcount_set(&mut block, order, i, if i % 2 == 0 { max } else { 1 });
        }
        for i in 0..entries {
            let want = if i % 2 == 0 { max } else { 1 };
            assert_eq!(refcount_get(&block, order, i), want, "order {order}, {i}");
        }
    }
}

#[test]
fn refuses_what_it_does_not_support() {
    let scratch = Scratch::new("refuse");
    let refused = |at: u64, bytes: &[u8], word: &str| {
        format(&scratch.file(), 1 << 20, 16).unwrap();
        scratch.file().write_all_at(bytes, at).unwrap();
        let error = Qcow2::new(scratch.file(), false, Flush::Data)
            .err()
            .unwrap_or_else(|| panic!("opened an image with {word}"));
        assert!(error.to_string().contains(word), "{error}");
    };
    refused(0, b"nope", "not a qcow2");
    refused(4, &4u32.to_be_bytes(), "version");
    refused(8, &512u64.to_be_bytes(), "backing file");
    refused(32, &1u32.to_be_bytes(), "encrypted");
    refused(60, &1u32.to_be_bytes(), "snapshots");
    refused(72, &INCOMPATIBLE_DIRTY.to_be_bytes(), "cleanly");
    refused(72, &INCOMPATIBLE_CORRUPT.to_be_bytes(), "corrupt");
    refused(72, &INCOMPATIBLE_DATA_FILE.to_be_bytes(), "another file");
    refused(72, &INCOMPATIBLE_EXTENDED_L2.to_be_bytes(), "extended");
    refused(72, &(1u64 << 40).to_be_bytes(), "does not know");
    refused(20, &30u32.to_be_bytes(), "cluster");
    refused(36, &0u32.to_be_bytes(), "L1");
}

#[test]
fn a_read_only_image_is_not_written() {
    let scratch = Scratch::new("ro");
    format(&scratch.file(), 1 << 20, 16).unwrap();
    let disk = Qcow2::new(scratch.file(), true, Flush::Data).unwrap();
    assert!(disk.read_only());
    assert!(disk.write_at(&[1], 0).is_err());
    let mut byte = [0];
    assert!(disk.read_at(&mut byte, 1 << 20).is_err(), "past the end");
}

/// qemu-img, where the host has it (CI installs it): used as a program, to
/// check that the two agree about the format.
fn qemu_img(args: &[&str]) -> Option<bool> {
    let status = Command::new("qemu-img").args(args).status().ok()?;
    Some(status.success())
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn agrees_with_qemu_img() {
    if qemu_img(&["--version"]).is_none() {
        assert!(
            std::env::var_os("CRATE_REQUIRE_QEMU_IMG").is_none(),
            "qemu-img is required but missing"
        );
        eprintln!("skipped: no qemu-img");
        return;
    }
    let size = 5usize << 20;
    // Compressible, and different from cluster to cluster.
    let original: Vec<u8> = (0..size).map(|i| ((i >> 10) ^ (i % 13)) as u8).collect();
    let raw = Scratch::new("source.raw");
    std::fs::write(&raw.0, &original).unwrap();
    for (name, extra) in [
        ("plain", &["-o", "compat=1.1"][..]),
        ("old", &["-o", "compat=0.10"][..]),
        ("packed", &["-c"][..]),
        ("small", &["-o", "cluster_size=512"][..]),
        ("packed-small", &["-c", "-o", "cluster_size=4096"][..]),
    ] {
        let image = Scratch::new(name);
        let mut args = vec!["convert", "-f", "raw", "-O", "qcow2"];
        args.extend_from_slice(extra);
        args.extend([path_str(&raw.0), path_str(&image.0)]);
        assert_eq!(qemu_img(&args), Some(true), "{name}: converting");
        let mut model = original.clone();
        {
            let disk = open(&image);
            assert!(contents(&disk) == model, "{name}: reading qemu-img's image");
            scribble(&disk, &mut model, 99, 150);
            assert!(contents(&disk) == model, "{name}: after writing");
            disk.flush().unwrap();
        }
        assert_eq!(
            qemu_img(&["check", "-q", path_str(&image.0)]),
            Some(true),
            "{name}: qemu-img check"
        );
        let back = Scratch::new("back.raw");
        assert_eq!(
            qemu_img(&[
                "convert",
                "-f",
                "qcow2",
                "-O",
                "raw",
                path_str(&image.0),
                path_str(&back.0),
            ]),
            Some(true)
        );
        assert!(
            std::fs::read(&back.0).unwrap() == model,
            "{name}: converting back"
        );
    }
}
