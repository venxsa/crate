// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! qcow2 disk images, versions 2 and 3, from the format's published
//! specification (docs/PROVENANCE.md).
//!
//! The guest's disk is cut into clusters, found through two levels of tables:
//! the L1 table points at L2 tables, whose entries say where each cluster is
//! in the file, if anywhere. Every cluster of the file has a reference count
//! (a refcount table pointing at refcount blocks); a cluster is written in
//! place only while its count is one, and copied first otherwise.
//!
//! Reads cover unallocated, zero and compressed (deflate) clusters. Writes
//! allocate clusters, copy shared and compressed ones, and keep the reference
//! counts exact. A new cluster's count is written before anything points at
//! it, and an old cluster's is lowered after nothing does, so a process that
//! dies between the two leaves at worst a cluster that is counted and unused.
//!
//! Refused, with an error naming it: a backing file, an external data file,
//! encryption, zstd compression, extended L2 entries, unknown incompatible
//! features, and, for writing, internal snapshots or an image marked dirty or
//! corrupt. An image never makes crate open any other file.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;

use crate_core::block::BlockBackend;
use crate_core::{Error, Result};
use flate2::{Decompress, FlushDecompress, Status as InflateStatus};

use crate::disk::{Flush, sync};

/// "QFI\xfb".
pub const MAGIC: [u8; 4] = [0x51, 0x46, 0x49, 0xfb];

const MIN_CLUSTER_BITS: u32 = 9;
const MAX_CLUSTER_BITS: u32 = 21;
/// Bits 9 to 55 of a table entry: an offset in the file.
const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
/// The cluster pointed at has a reference count of exactly one.
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
/// Version 3: the cluster reads as zeros.
const ZERO: u64 = 1;

const INCOMPATIBLE_DIRTY: u64 = 1 << 0;
const INCOMPATIBLE_CORRUPT: u64 = 1 << 1;
const INCOMPATIBLE_DATA_FILE: u64 = 1 << 2;
const INCOMPATIBLE_COMPRESSION: u64 = 1 << 3;
const INCOMPATIBLE_EXTENDED_L2: u64 = 1 << 4;

/// Limits on what an image's header may make crate allocate.
const MAX_L1_ENTRIES: u64 = 4 << 20;
const MAX_REFCOUNT_TABLE_BYTES: u64 = 8 << 20;
/// L2 tables and refcount blocks kept in memory.
const CACHED_TABLES: usize = 128;

fn bad(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from(be32(b, at)) << 32 | u64::from(be32(b, at + 4))
}

/// Reads at `offset`, with zeros for whatever lies past the file's end.
fn read_or_zero(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                buf.fill(0);
                break;
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_entries(file: &File, offset: u64, count: usize) -> io::Result<Vec<u64>> {
    let mut bytes = vec![0; count * 8];
    file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes.chunks_exact(8).map(|c| be64(c, 0)).collect())
}

fn entry_bytes(entries: &[u64]) -> Vec<u8> {
    entries.iter().flat_map(|e| e.to_be_bytes()).collect()
}

/// Entry `index` of a refcount block whose entries are `1 << order` bits.
fn refcount_get(block: &[u8], order: u32, index: usize) -> u64 {
    if order >= 3 {
        let width = 1 << (order - 3);
        block[index * width..(index + 1) * width]
            .iter()
            .fold(0, |value, &byte| value << 8 | u64::from(byte))
    } else {
        // Narrower than a byte: the first entry in the lowest bits.
        let bits = 1 << order;
        let per_byte = 8 / bits;
        let shift = (index % per_byte) * bits;
        u64::from(block[index / per_byte] >> shift) & ((1 << bits) - 1)
    }
}

/// Sets an entry and returns the bytes of the block that changed.
fn refcount_set(block: &mut [u8], order: u32, index: usize, value: u64) -> (usize, usize) {
    if order >= 3 {
        let width = 1 << (order - 3);
        let bytes = value.to_be_bytes();
        block[index * width..(index + 1) * width].copy_from_slice(&bytes[8 - width..]);
        (index * width, width)
    } else {
        let bits = 1 << order;
        let per_byte = 8 / bits;
        let shift = (index % per_byte) * bits;
        let mask = (((1u16 << bits) - 1) as u8) << shift;
        let byte = &mut block[index / per_byte];
        *byte = (*byte & !mask) | (((value as u8) << shift) & mask);
        (index / per_byte, 1)
    }
}

struct State {
    l1: Vec<u64>,
    refcount_table: Vec<u64>,
    refcount_table_offset: u64,
    l2_cache: HashMap<u64, Vec<u64>>,
    refcount_cache: HashMap<u64, Vec<u8>>,
    /// Every cluster below this one is in use.
    first_free: u64,
    /// The last compressed cluster read, by its L2 entry.
    inflated: Option<(u64, Vec<u8>)>,
}

/// Where a guest cluster's contents are.
enum Mapping {
    Zero,
    /// In the file, at this offset.
    Data(u64),
    /// Deflated; the L2 entry.
    Compressed(u64),
}

pub struct Qcow2 {
    file: File,
    version: u32,
    cluster_bits: u32,
    size: u64,
    refcount_order: u32,
    l1_offset: u64,
    read_only: bool,
    flush: Flush,
    state: Mutex<State>,
}

impl Qcow2 {
    /// Opens the image in `file`, which must be open for writing unless
    /// `read_only`.
    pub fn new(file: File, read_only: bool, flush: Flush) -> Result<Self> {
        Self::parse(file, read_only, flush).map_err(|e| Error::io("opening the qcow2 image", e))
    }

    fn parse(file: File, read_only: bool, flush: Flush) -> io::Result<Self> {
        let mut header = [0u8; 112];
        read_or_zero(&file, &mut header, 0)?;
        if header[..4] != MAGIC {
            return Err(bad("not a qcow2 image"));
        }
        let version = be32(&header, 4);
        if !(2..=3).contains(&version) {
            return Err(bad(format!("qcow2 version {version} is not 2 or 3")));
        }
        if be64(&header, 8) != 0 {
            return Err(bad("the image has a backing file, which is not supported"));
        }
        let cluster_bits = be32(&header, 20);
        if !(MIN_CLUSTER_BITS..=MAX_CLUSTER_BITS).contains(&cluster_bits) {
            return Err(bad(format!("a cluster of 2^{cluster_bits} bytes")));
        }
        let cluster = 1u64 << cluster_bits;
        let size = be64(&header, 24);
        if size % 512 != 0 || size > 1 << 56 {
            return Err(bad(format!("a virtual size of {size} bytes")));
        }
        if be32(&header, 32) != 0 {
            return Err(bad("the image is encrypted, which is not supported"));
        }
        let l1_size = u64::from(be32(&header, 36));
        let l1_offset = be64(&header, 40);
        let refcount_table_offset = be64(&header, 48);
        let refcount_table_bytes = u64::from(be32(&header, 56)) << cluster_bits;
        let snapshots = be32(&header, 60);
        let (mut incompatible, mut autoclear, mut refcount_order) = (0, 0, 4);
        if version == 3 {
            incompatible = be64(&header, 72);
            autoclear = be64(&header, 88);
            refcount_order = be32(&header, 96);
            let length = be32(&header, 100);
            if incompatible & INCOMPATIBLE_COMPRESSION != 0 && length > 104 && header[104] != 0 {
                return Err(bad(
                    "the image uses zstd compression, which is not supported",
                ));
            }
        }
        if incompatible & INCOMPATIBLE_DATA_FILE != 0 {
            return Err(bad(
                "the image keeps its data in another file, which is not supported",
            ));
        }
        if incompatible & INCOMPATIBLE_EXTENDED_L2 != 0 {
            return Err(bad(
                "the image has extended L2 entries, which are not supported",
            ));
        }
        let known = INCOMPATIBLE_DIRTY | INCOMPATIBLE_CORRUPT | INCOMPATIBLE_COMPRESSION;
        if incompatible & !known != 0 {
            return Err(bad(format!(
                "the image needs features crate does not know ({incompatible:#x})"
            )));
        }
        if !read_only {
            if incompatible & INCOMPATIBLE_CORRUPT != 0 {
                return Err(bad("the image is marked corrupt; open it read-only"));
            }
            if incompatible & INCOMPATIBLE_DIRTY != 0 {
                return Err(bad(
                    "the image was not closed cleanly and its reference counts may be \
                     wrong; repair it (qemu-img check -r all) or open it read-only",
                ));
            }
            if snapshots != 0 {
                return Err(bad(
                    "the image has internal snapshots; crate only reads such images",
                ));
            }
        }
        if refcount_order > 6 {
            return Err(bad(format!("reference counts of 2^{refcount_order} bits")));
        }
        let per_l2 = cluster / 8;
        let needed = size.div_ceil(cluster).div_ceil(per_l2);
        if l1_size < needed || l1_size > MAX_L1_ENTRIES {
            return Err(bad(format!(
                "an L1 table of {l1_size} entries for a disk that needs {needed}"
            )));
        }
        if refcount_table_bytes == 0 || refcount_table_bytes > MAX_REFCOUNT_TABLE_BYTES {
            return Err(bad(format!(
                "a refcount table of {refcount_table_bytes} bytes"
            )));
        }
        for (what, offset) in [("L1", l1_offset), ("refcount", refcount_table_offset)] {
            if offset % cluster != 0 || offset > OFFSET_MASK || (offset == 0 && l1_size != 0) {
                return Err(bad(format!("the {what} table is at {offset:#x}")));
            }
        }
        let l1 = read_entries(&file, l1_offset, l1_size as usize)?;
        let refcount_table = read_entries(
            &file,
            refcount_table_offset,
            (refcount_table_bytes / 8) as usize,
        )?;
        if !read_only && autoclear != 0 {
            // Features that stop being true once a program that does not
            // know them writes (such as dirty bitmaps) are cleared first.
            file.write_all_at(&0u64.to_be_bytes(), 88)?;
        }
        Ok(Qcow2 {
            file,
            version,
            cluster_bits,
            size,
            refcount_order,
            l1_offset,
            read_only,
            flush,
            state: Mutex::new(State {
                l1,
                refcount_table,
                refcount_table_offset,
                l2_cache: HashMap::new(),
                refcount_cache: HashMap::new(),
                first_free: 0,
                inflated: None,
            }),
        })
    }

    fn cluster(&self) -> u64 {
        1 << self.cluster_bits
    }

    /// Entries in an L2 table.
    fn per_l2(&self) -> u64 {
        self.cluster() / 8
    }

    /// Entries in a refcount block.
    fn per_refblock(&self) -> u64 {
        (self.cluster() * 8) >> self.refcount_order
    }

    fn checked_offset(&self, offset: u64, what: &str) -> io::Result<u64> {
        if offset == 0 || offset % self.cluster() != 0 {
            return Err(bad(format!("{what} at {offset:#x}")));
        }
        Ok(offset)
    }

    // ------------------------------------------------------ reference counts

    fn refblock<'a>(&self, state: &'a mut State, offset: u64) -> io::Result<&'a mut Vec<u8>> {
        if !state.refcount_cache.contains_key(&offset) {
            let mut block = vec![0; self.cluster() as usize];
            read_or_zero(&self.file, &mut block, offset)?;
            if state.refcount_cache.len() >= CACHED_TABLES {
                state.refcount_cache.clear();
            }
            state.refcount_cache.insert(offset, block);
        }
        Ok(state
            .refcount_cache
            .get_mut(&offset)
            .expect("just inserted"))
    }

    /// The offset of the refcount block for cluster `index`, or 0.
    fn refblock_offset(&self, state: &State, index: u64) -> u64 {
        state
            .refcount_table
            .get((index / self.per_refblock()) as usize)
            .map_or(0, |e| e & !0x1ff)
    }

    fn refcount(&self, state: &mut State, index: u64) -> io::Result<u64> {
        let offset = self.refblock_offset(state, index);
        if offset == 0 {
            return Ok(0);
        }
        self.checked_offset(offset, "a refcount block")?;
        let order = self.refcount_order;
        let at = (index % self.per_refblock()) as usize;
        Ok(refcount_get(self.refblock(state, offset)?, order, at))
    }

    /// Sets the count of a cluster whose refcount block exists.
    fn set_refcount(&self, state: &mut State, index: u64, value: u64) -> io::Result<()> {
        let offset = self.refblock_offset(state, index);
        self.checked_offset(offset, "a refcount block")?;
        let order = self.refcount_order;
        let at = (index % self.per_refblock()) as usize;
        let block = self.refblock(state, offset)?;
        let (from, len) = refcount_set(block, order, at, value);
        let changed = block[from..from + len].to_vec();
        self.file.write_all_at(&changed, offset + from as u64)
    }

    /// Lowers the count of the cluster at `offset` by one.
    fn release(&self, state: &mut State, offset: u64) -> io::Result<()> {
        let index = offset >> self.cluster_bits;
        let count = self.refcount(state, index)?;
        if count == 0 {
            return Err(bad(format!("the cluster at {offset:#x} is not counted")));
        }
        self.set_refcount(state, index, count - 1)?;
        if count == 1 {
            state.first_free = state.first_free.min(index);
        }
        Ok(())
    }

    /// Writes a new refcount block as the cluster `first`, counting itself
    /// and the `also` clusters that follow it.
    fn write_new_refblock(&self, state: &mut State, first: u64, also: u64) -> io::Result<()> {
        let mut block = vec![0; self.cluster() as usize];
        let base = first % self.per_refblock();
        for i in 0..=also {
            refcount_set(&mut block, self.refcount_order, (base + i) as usize, 1);
        }
        let offset = first << self.cluster_bits;
        self.file.write_all_at(&block, offset)?;
        state.refcount_cache.insert(offset, block);
        Ok(())
    }

    /// Makes a bigger refcount table, in the first clusters the old one
    /// cannot count (all of which are therefore free).
    fn grow_refcount_table(&self, state: &mut State) -> io::Result<()> {
        let old_len = state.refcount_table.len() as u64;
        let per_cluster = self.cluster() / 8;
        let new_clusters = (old_len / per_cluster) * 2;
        let new_len = new_clusters * per_cluster;
        if new_len * 8 > MAX_REFCOUNT_TABLE_BYTES || new_clusters >= self.per_refblock() {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "the qcow2 refcount table cannot grow any further",
            ));
        }
        let block = old_len * self.per_refblock();
        let table = block + 1;
        self.write_new_refblock(state, block, new_clusters)?;
        let mut entries = state.refcount_table.clone();
        entries.resize(new_len as usize, 0);
        entries[old_len as usize] = block << self.cluster_bits;
        let table_offset = table << self.cluster_bits;
        self.file
            .write_all_at(&entry_bytes(&entries), table_offset)?;
        self.file.sync_data()?;
        // The offset and the length are adjacent: one write moves both.
        let mut header = [0u8; 12];
        header[..8].copy_from_slice(&table_offset.to_be_bytes());
        header[8..].copy_from_slice(&(new_clusters as u32).to_be_bytes());
        self.file.write_all_at(&header, 48)?;
        let old_offset = state.refcount_table_offset;
        state.refcount_table = entries;
        state.refcount_table_offset = table_offset;
        for i in 0..old_len / per_cluster {
            self.release(state, old_offset + (i << self.cluster_bits))?;
        }
        Ok(())
    }

    /// Takes a free cluster, counted once, and returns its offset. Its
    /// contents are whatever the file holds there.
    fn allocate(&self, state: &mut State) -> io::Result<u64> {
        let mut index = state.first_free.max(1);
        loop {
            if index << self.cluster_bits > OFFSET_MASK {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "qcow2 image full",
                ));
            }
            let slot = (index / self.per_refblock()) as usize;
            if slot >= state.refcount_table.len() {
                self.grow_refcount_table(state)?;
                continue;
            }
            if state.refcount_table[slot] & !0x1ff == 0 {
                // No block, so every cluster it would count is free: the
                // first of them becomes the block.
                let first = slot as u64 * self.per_refblock();
                if first == 0 {
                    // Those include the header.
                    return Err(bad("the image's first clusters are not counted"));
                }
                self.write_new_refblock(state, first, 0)?;
                let offset = first << self.cluster_bits;
                state.refcount_table[slot] = offset;
                self.file.write_all_at(
                    &offset.to_be_bytes(),
                    state.refcount_table_offset + slot as u64 * 8,
                )?;
                continue;
            }
            if self.refcount(state, index)? == 0 {
                self.set_refcount(state, index, 1)?;
                state.first_free = index + 1;
                return Ok(index << self.cluster_bits);
            }
            index += 1;
        }
    }

    // ------------------------------------------------------ guest clusters

    fn l2_table(&self, state: &mut State, offset: u64) -> io::Result<()> {
        if !state.l2_cache.contains_key(&offset) {
            let table = read_entries(&self.file, offset, self.per_l2() as usize)?;
            if state.l2_cache.len() >= CACHED_TABLES {
                state.l2_cache.clear();
            }
            state.l2_cache.insert(offset, table);
        }
        Ok(())
    }

    /// The L2 entry of guest cluster `guest`, 0 when it has no table.
    fn l2_entry(&self, state: &mut State, guest: u64) -> io::Result<u64> {
        let l1_entry = state.l1[(guest / self.per_l2()) as usize];
        let offset = l1_entry & OFFSET_MASK;
        if offset == 0 {
            return Ok(0);
        }
        self.checked_offset(offset, "an L2 table")?;
        self.l2_table(state, offset)?;
        Ok(state.l2_cache[&offset][(guest % self.per_l2()) as usize])
    }

    fn mapping(&self, entry: u64) -> io::Result<Mapping> {
        if entry & COMPRESSED != 0 {
            return Ok(Mapping::Compressed(entry));
        }
        if self.version >= 3 && entry & ZERO != 0 {
            return Ok(Mapping::Zero);
        }
        match entry & OFFSET_MASK {
            0 => Ok(Mapping::Zero),
            offset => Ok(Mapping::Data(
                self.checked_offset(offset, "a data cluster")?,
            )),
        }
    }

    /// Where a compressed cluster's bytes are: (offset, length). The length
    /// runs to the end of the last 512-byte sector it uses.
    fn compressed_extent(&self, entry: u64) -> (u64, u64) {
        let split = 62 - (self.cluster_bits - 8);
        let offset = entry & ((1 << split) - 1);
        let sectors = ((entry >> split) & ((1 << (self.cluster_bits - 8)) - 1)) + 1;
        (offset, sectors * 512 - (offset & 511))
    }

    fn inflate<'a>(&self, state: &'a mut State, entry: u64) -> io::Result<&'a [u8]> {
        if state.inflated.as_ref().is_none_or(|(e, _)| *e != entry) {
            let (offset, length) = self.compressed_extent(entry);
            let mut packed = vec![0; length as usize];
            read_or_zero(&self.file, &mut packed, offset)?;
            let mut plain = vec![0; self.cluster() as usize];
            let mut inflater = Decompress::new(false);
            let status = inflater
                .decompress(&packed, &mut plain, FlushDecompress::Finish)
                .map_err(|e| bad(format!("a compressed cluster at {offset:#x}: {e}")))?;
            // The packed bytes may be followed by padding, and a full
            // cluster of output is complete whether or not the end of the
            // stream was seen.
            let full = inflater.total_out() == self.cluster();
            if !full {
                return Err(bad(format!(
                    "a compressed cluster at {offset:#x} inflates to {} bytes ({})",
                    inflater.total_out(),
                    if status == InflateStatus::StreamEnd {
                        "too short"
                    } else {
                        "truncated"
                    }
                )));
            }
            state.inflated = Some((entry, plain));
        }
        Ok(&state.inflated.as_ref().expect("just made").1)
    }

    /// The L2 table for guest cluster `guest`, made or copied so that it
    /// belongs to this L1 entry alone.
    fn writable_l2(&self, state: &mut State, guest: u64) -> io::Result<u64> {
        let slot = (guest / self.per_l2()) as usize;
        let entry = state.l1[slot];
        let old = entry & OFFSET_MASK;
        if old != 0 && entry & COPIED != 0 {
            self.checked_offset(old, "an L2 table")?;
            self.l2_table(state, old)?;
            return Ok(old);
        }
        let table = if old == 0 {
            vec![0; self.per_l2() as usize]
        } else {
            self.checked_offset(old, "an L2 table")?;
            self.l2_table(state, old)?;
            state.l2_cache[&old].clone()
        };
        let new = self.allocate(state)?;
        self.file.write_all_at(&entry_bytes(&table), new)?;
        if state.l2_cache.len() >= CACHED_TABLES {
            state.l2_cache.clear();
        }
        state.l2_cache.insert(new, table);
        state.l1[slot] = new | COPIED;
        self.file.write_all_at(
            &(new | COPIED).to_be_bytes(),
            self.l1_offset + slot as u64 * 8,
        )?;
        if old != 0 {
            self.release(state, old)?;
        }
        Ok(new)
    }

    fn set_l2_entry(
        &self,
        state: &mut State,
        table: u64,
        guest: u64,
        entry: u64,
    ) -> io::Result<()> {
        let index = (guest % self.per_l2()) as usize;
        self.l2_table(state, table)?;
        self.file
            .write_all_at(&entry.to_be_bytes(), table + index as u64 * 8)?;
        state.l2_cache.get_mut(&table).expect("just loaded")[index] = entry;
        Ok(())
    }

    /// Writes `data` at `within` of guest cluster `guest`.
    fn write_cluster(
        &self,
        state: &mut State,
        guest: u64,
        within: usize,
        data: &[u8],
    ) -> io::Result<()> {
        let table = self.writable_l2(state, guest)?;
        let entry = self.l2_entry(state, guest)?;
        let mapping = self.mapping(entry)?;
        if let Mapping::Data(offset) = mapping {
            if entry & COPIED != 0 {
                return self.file.write_all_at(data, offset + within as u64);
            }
        }
        // The whole new contents of the cluster.
        let mut contents = vec![0; self.cluster() as usize];
        if data.len() != contents.len() {
            match mapping {
                Mapping::Zero => {}
                Mapping::Data(offset) => read_or_zero(&self.file, &mut contents, offset)?,
                Mapping::Compressed(e) => contents.copy_from_slice(self.inflate(state, e)?),
            }
        }
        contents[within..within + data.len()].copy_from_slice(data);
        let old_offset = entry & OFFSET_MASK;
        // A zero cluster may keep room of its own to be written into.
        let reuse = entry & COMPRESSED == 0 && entry & COPIED != 0 && old_offset != 0;
        let new = if reuse {
            self.checked_offset(old_offset, "a data cluster")?
        } else {
            self.allocate(state)?
        };
        self.file.write_all_at(&contents, new)?;
        self.set_l2_entry(state, table, guest, new | COPIED)?;
        if reuse {
            return Ok(());
        }
        if entry & COMPRESSED != 0 {
            // Every cluster the compressed bytes touch was counted for them.
            let (offset, length) = self.compressed_extent(entry);
            let first = offset >> self.cluster_bits;
            let last = (offset + length - 1) >> self.cluster_bits;
            for index in first..=last {
                self.release(state, index << self.cluster_bits)?;
            }
            state.inflated = None;
        } else if old_offset != 0 {
            self.release(state, old_offset)?;
        }
        Ok(())
    }

    /// Cuts `offset..offset + len` at cluster boundaries, checking it lies on
    /// the disk.
    fn pieces(
        &self,
        offset: u64,
        len: usize,
    ) -> io::Result<impl Iterator<Item = (u64, usize, std::ops::Range<usize>)> + use<>> {
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let (bits, cluster) = (self.cluster_bits, self.cluster() as usize);
        let mut done = 0;
        Ok(std::iter::from_fn(move || {
            if done == len {
                return None;
            }
            let at = offset + done as u64;
            let within = (at & (cluster as u64 - 1)) as usize;
            let n = (cluster - within).min(len - done);
            let range = done..done + n;
            done += n;
            Some((at >> bits, within, range))
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl BlockBackend for Qcow2 {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let pieces = self.pieces(offset, buf.len())?;
        let mut state = self.lock();
        for (guest, within, range) in pieces {
            let out = &mut buf[range];
            let entry = self.l2_entry(&mut state, guest)?;
            match self.mapping(entry)? {
                Mapping::Zero => out.fill(0),
                Mapping::Data(at) => read_or_zero(&self.file, out, at + within as u64)?,
                Mapping::Compressed(e) => {
                    let plain = self.inflate(&mut state, e)?;
                    out.copy_from_slice(&plain[within..within + out.len()]);
                }
            }
        }
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let pieces = self.pieces(offset, buf.len())?;
        let mut state = self.lock();
        for (guest, within, range) in pieces {
            self.write_cluster(&mut state, guest, within, &buf[range])?;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        sync(&self.file, self.flush)
    }
}

/// Writes an empty version 3 image of `size` bytes into `file`, with 16-bit
/// reference counts: the header, the refcount table, one refcount block and
/// the L1 table.
pub fn format(file: &File, size: u64, cluster_bits: u32) -> io::Result<()> {
    if !(MIN_CLUSTER_BITS..=MAX_CLUSTER_BITS).contains(&cluster_bits) || size % 512 != 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let cluster = 1u64 << cluster_bits;
    let l1_size = size.div_ceil(cluster).div_ceil(cluster / 8).max(1);
    let l1_clusters = (l1_size * 8).div_ceil(cluster);
    let used = 3 + l1_clusters;
    if l1_size > MAX_L1_ENTRIES || used > cluster / 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the disk is too large for clusters of this size",
        ));
    }
    let mut header = vec![0u8; cluster as usize];
    header[..4].copy_from_slice(&MAGIC);
    header[4..8].copy_from_slice(&3u32.to_be_bytes());
    header[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
    header[24..32].copy_from_slice(&size.to_be_bytes());
    header[36..40].copy_from_slice(&(l1_size as u32).to_be_bytes());
    header[40..48].copy_from_slice(&(3 * cluster).to_be_bytes());
    header[48..56].copy_from_slice(&cluster.to_be_bytes());
    header[56..60].copy_from_slice(&1u32.to_be_bytes());
    header[96..100].copy_from_slice(&4u32.to_be_bytes());
    header[100..104].copy_from_slice(&104u32.to_be_bytes());
    file.set_len(0)?;
    file.write_all_at(&header, 0)?;
    let mut table = vec![0u8; cluster as usize];
    table[..8].copy_from_slice(&(2 * cluster).to_be_bytes());
    file.write_all_at(&table, cluster)?;
    let mut block = vec![0u8; cluster as usize];
    for index in 0..used as usize {
        refcount_set(&mut block, 4, index, 1);
    }
    file.write_all_at(&block, 2 * cluster)?;
    file.write_all_at(&vec![0u8; (l1_clusters * cluster) as usize], 3 * cluster)
}

#[cfg(test)]
mod tests;
