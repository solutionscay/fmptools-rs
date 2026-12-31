// File format logic ported from fmp.c and block.c of FMP Tools,
// Copyright (c) 2020 Evan Miller. MIT License.
//! Header, block chain and chunk decoding for .fmp12 / .fp7 files.

use crate::Error;
use rayon::prelude::*;

const MAGIC: &[u8] = b"\x00\x01\x00\x00\x00\x02\x00\x01\x00\x05\x00\x02\x00\x02\xC0";
const SECTOR: usize = 4096;
const HEAD: usize = 20;

pub const T_PUSH: u8 = 0;
pub const T_POP: u8 = 1;
pub const T_SIMPLE: u8 = 2;
pub const T_REF_SIMPLE: u8 = 3;
pub const T_REF_LONG: u8 = 4;
pub const T_SEGMENT: u8 = 5;

/// A chunk that a reader of tables, columns or values can use, with the
/// path it was found at. Only levels 3 to 5 matter, so 5 entries are kept.
#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub path: [u32; 5],
    pub plen: [u8; 5],
    pub level: u8,
    pub typ: u8,
    pub code: u8,
    pub ref_simple: u16,
    pub segment: u16,
    /// Data range as an offset into the mapped file.
    pub data_off: usize,
    pub data_len: u32,
}

impl Event {
    #[inline]
    pub fn p(&self, i: usize) -> u32 {
        if i < self.level as usize { self.path[i] } else { 0 }
    }
    #[inline]
    pub fn plen_at(&self, i: usize) -> u8 {
        if i < self.level as usize { self.plen[i] } else { 0 }
    }
}

pub struct File<'a> {
    pub data: &'a [u8],
    pub version_num: u8,
    pub num_blocks: usize,
}

#[inline]
fn be16(b: &[u8], o: usize) -> u32 {
    ((b[o] as u32) << 8) | b[o + 1] as u32
}
#[inline]
fn be32(b: &[u8], o: usize) -> u32 {
    (be16(b, o) << 16) | be16(b, o + 2)
}

#[inline]
fn path_value(bytes: &[u8]) -> u32 {
    match bytes.len() {
        1 => bytes[0] as u32,
        2 => 0x80 + (((bytes[0] & 0x7F) as u32) << 8) + bytes[1] as u32,
        3 => 0x80 + ((bytes[1] as u32) << 8) + bytes[2] as u32,
        _ => 0,
    }
}

impl<'a> File<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self, Error> {
        if data.len() < 1024 {
            return Err(Error::Read);
        }
        if &data[..MAGIC.len()] != MAGIC {
            return Err(Error::BadMagic);
        }
        if &data[15..20] == b"HBAMe" {
            return Err(Error::Encrypted);
        }
        if &data[15..20] != b"HBAM7" {
            return Err(Error::Unsupported("FileMaker 3-6 (.fp3/.fp5) files"));
        }
        let version_num = if data[521] == 0x1E { 12 } else { 7 };
        if data.len() < 2 * SECTOR {
            return Err(Error::Read);
        }
        let first = &data[SECTOR..2 * SECTOR];
        let num_blocks = be32(first, 8) as usize;
        if num_blocks == 0 || (num_blocks + 1) * SECTOR != data.len() {
            return Err(Error::BadSectorCount);
        }
        Ok(File { data, version_num, num_blocks })
    }

    #[inline]
    fn sector(&self, idx: usize) -> &'a [u8] {
        let o = (idx + 1) * SECTOR;
        &self.data[o..o + SECTOR]
    }

    /// Sequential pass over the sector headers: the leaf blocks in chain order
    /// (0-based block indexes).
    pub fn leaf_chain(&self) -> Vec<usize> {
        let mut chain = self.leaves();
        std::iter::from_fn(|| chain.next(self)).collect()
    }

    pub(crate) fn leaves(&self) -> LeafChain {
        let mut next = 2usize;
        for i in 1..self.num_blocks {
            let s = self.sector(i);
            if be16(s, 12) == 0 && be32(s, 4) == 0 {
                next = i + 1;
                break;
            }
        }
        LeafChain { next, visited: vec![0u64; self.num_blocks.div_ceil(64)] }
    }

    pub(crate) fn next_block(&self, block: usize) -> usize {
        be32(self.sector(block), 8) as usize
    }

    pub(crate) fn visit_block(&self, block: usize, emit: impl FnMut(Event)) -> Result<(), Error> {
        parse_block(self.data, (block + 1) * SECTOR + HEAD, SECTOR - HEAD, emit)
    }

    /// Parse every leaf block in parallel and return the useful events of
    /// each block, in chain order.
    pub fn events(&self) -> Result<Vec<Vec<Event>>, Error> {
        let chain = self.leaf_chain();
        chain
            .par_iter()
            .with_min_len(16)
            .map(|&b| {
                let mut events = Vec::new();
                self.visit_block(b, |ev| events.push(ev))?;
                Ok(events)
            })
            .collect()
    }
}

// The cursor holds no mapped slices between batches.
pub(crate) struct LeafChain {
    next: usize,
    visited: Vec<u64>,
}

impl LeafChain {
    pub(crate) fn next(&mut self, file: &File<'_>) -> Option<usize> {
        let block = self.next.checked_sub(1)?;
        if block >= file.num_blocks {
            return None;
        }
        let bit = 1 << (block % 64);
        let word = &mut self.visited[block / 64];
        if *word & bit != 0 {
            return None;
        }
        *word |= bit;
        self.next = file.next_block(block);
        Some(block)
    }
}

/// Decode the chunks of one leaf block (fmptools `process_block_v7`) and
/// keep the chunks that a table, column or value reader would see.
///
/// fmptools resets the path at each block and stops a reader's walk of a
/// block at the first chunk whose top path value is past the one it wants.
/// A chunk is visible to its reader only when no earlier chunk in the block
/// had a larger top path value; that is checked here.
fn parse_block(file: &[u8], base: usize, len: usize, mut out: impl FnMut(Event)) -> Result<(), Error> {
    let pl = &file[base..base + len];
    let end = len;
    let at = |i: usize| -> u8 { if i < end { pl[i] } else { 0 } };
    let mut path: Vec<(u32, u8)> = Vec::with_capacity(16);
    let mut running_max: u32 = 0;
    let mut p = 0usize;
    let mut delayed_pops = 0u32;

    macro_rules! need {
        ($cond:expr) => {
            if $cond {
                return Err(Error::DataExceedsSector);
            }
        };
    }

    while p < end {
        let mut c = pl[p];
        if c & 0xC0 == 0xC0 {
            c &= 0x3F;
            delayed_pops += 1;
        }
        let typ;
        let mut ref_simple: u16 = 0;
        let mut segment: u16 = 0;
        let data_start;
        let data_len;
        match c {
            0x00 => {
                p += 1;
                if p >= end || pl[p] == 0 {
                    break;
                }
                typ = T_SIMPLE;
                data_start = p;
                data_len = 1;
            }
            0x01..=0x05 => {
                typ = T_REF_SIMPLE;
                p += 1;
                need!(p >= end);
                ref_simple = pl[p] as u16;
                p += 1;
                data_start = p;
                data_len = (c == 0x01) as usize + 2 * (c as usize - 1);
            }
            0x06 => {
                typ = T_REF_SIMPLE;
                p += 1;
                need!(p + 2 > end);
                ref_simple = pl[p] as u16;
                data_len = pl[p + 1] as usize;
                p += 2;
                data_start = p;
            }
            0x07 => {
                typ = T_SEGMENT;
                p += 1;
                need!(p + 3 > end);
                segment = pl[p] as u16;
                data_len = be16(pl, p + 1) as usize;
                p += 3;
                data_start = p;
            }
            0x08 => {
                typ = T_SIMPLE;
                p += 1;
                data_start = p;
                data_len = 2;
            }
            0x0E if at(p + 1) == 0xFF => {
                typ = T_SIMPLE;
                p += 1;
                data_start = p;
                data_len = 6;
            }
            0x09..=0x0D => {
                typ = T_REF_SIMPLE;
                p += 1;
                need!(p + 2 > end);
                ref_simple = path_value(&pl[p..p + 2]) as u16;
                p += 2;
                data_start = p;
                data_len = (c == 0x09) as usize + 2 * (c as usize - 0x09);
            }
            0x0E => {
                typ = T_REF_SIMPLE;
                p += 1;
                need!(p + 3 > end);
                ref_simple = path_value(&pl[p..p + 2]) as u16;
                data_len = pl[p + 2] as usize;
                p += 3;
                data_start = p;
            }
            0x0F => {
                typ = T_SEGMENT;
                p += 1;
                need!(p + 4 > end);
                segment = path_value(&pl[p..p + 2]) as u16;
                data_len = be16(pl, p + 2) as usize;
                p += 4;
                data_start = p;
            }
            0x10 => {
                typ = T_SIMPLE;
                p += 1;
                data_start = p;
                data_len = 3;
            }
            0x11..=0x15 => {
                typ = T_SIMPLE;
                p += 1;
                data_start = p;
                data_len = 3 + (c == 0x11) as usize + 2 * (c as usize - 0x11);
            }
            0x16 => {
                typ = T_REF_LONG;
                p += 4;
                need!(p >= end);
                data_len = pl[p] as usize;
                p += 1;
                data_start = p;
            }
            0x17 => {
                typ = T_REF_LONG;
                p += 4;
                need!(p + 2 > end);
                data_len = be16(pl, p) as usize;
                p += 2;
                data_start = p;
            }
            0x18 => {
                typ = T_SIMPLE;
                p += 1;
                need!(p >= end);
                data_len = pl[p] as usize;
                p += 1;
                data_start = p;
            }
            0x1B if at(p + 1) == 0 => {
                typ = T_REF_SIMPLE;
                p += 2;
                need!(p >= end);
                ref_simple = pl[p] as u16;
                p += 1;
                data_start = p;
                data_len = 4;
            }
            0x19..=0x1D => {
                typ = T_SIMPLE;
                p += 1;
                need!(p >= end);
                data_len = pl[p] as usize;
                p += 1;
                data_start = p;
            }
            0x1E => {
                typ = T_REF_LONG;
                p += 1;
                need!(p >= end);
                let rl = pl[p] as usize;
                p += 1 + rl;
                need!(p >= end);
                data_len = pl[p] as usize;
                p += 1;
                data_start = p;
            }
            0x1F => {
                typ = T_REF_LONG;
                p += 1;
                need!(p >= end);
                let rl = pl[p] as usize;
                p += 1 + rl;
                need!(p + 2 > end);
                data_len = be16(pl, p) as usize;
                p += 2;
                data_start = p;
            }
            0x20 => {
                typ = T_PUSH;
                p += 1;
                need!(p >= end);
                if pl[p] == 0xFE {
                    p += 1;
                    data_len = 8;
                } else {
                    data_len = 1;
                }
                data_start = p;
            }
            0x23 => {
                typ = T_SIMPLE;
                p += 1;
                need!(p >= end);
                data_len = pl[p] as usize;
                p += 1;
                data_start = p;
            }
            0x28 => {
                typ = T_PUSH;
                p += 1;
                data_start = p;
                data_len = 2;
            }
            0x30 => {
                typ = T_PUSH;
                p += 1;
                data_start = p;
                data_len = 3;
            }
            0x38 => {
                typ = T_PUSH;
                p += 1;
                need!(p >= end);
                data_len = pl[p] as usize;
                p += 1;
                data_start = p;
            }
            0x3D | 0x40 => {
                typ = T_POP;
                p += 1;
                data_start = p;
                data_len = 0;
            }
            0x80 | 0x88 => {
                p += 1;
                continue;
            }
            _ => return Err(Error::UnrecognizedCode(c)),
        }
        // 0x19-0x1D carry trailing bytes that are skipped, not part of the data
        let extra = if matches!(c, 0x19..=0x1D) && !(c == 0x1B && typ == T_REF_SIMPLE) {
            (c == 0x19) as usize + 2 * (c as usize - 0x19)
        } else {
            0
        };
        p = data_start + data_len + extra;
        if p > end {
            // fmptools reports this as an error, which stops every export
            return Err(Error::DataExceedsSector);
        }

        // apply the chunk to the path, then decide whether it is visible
        let mut emit = |typ: u8, path: &mut Vec<(u32, u8)>, running_max: &mut u32| {
            if typ == T_POP {
                path.pop();
            } else if typ == T_PUSH {
                let d = &pl[data_start..data_start + data_len];
                path.push((path_value(d), data_len.min(255) as u8));
            }
            let p0 = path.first().map(|e| e.0).unwrap_or(0);
            let visible = p0 >= *running_max;
            if p0 > *running_max {
                *running_max = p0;
            }
            let level = path.len();
            if visible
                && (typ == T_REF_SIMPLE || typ == T_SEGMENT)
                && (3..=5).contains(&level)
                && (p0 == 3 || p0 >= 129)
            {
                let mut ev = Event {
                    path: [0; 5],
                    plen: [0; 5],
                    level: level as u8,
                    typ,
                    code: c,
                    ref_simple,
                    segment,
                    data_off: base + data_start,
                    data_len: data_len as u32,
                };
                for (i, e) in path.iter().enumerate() {
                    ev.path[i] = e.0;
                    ev.plen[i] = e.1;
                }
                out(ev);
            }
        };
        emit(typ, &mut path, &mut running_max);
        while delayed_pops > 0 {
            emit(T_POP, &mut path, &mut running_max);
            delayed_pops -= 1;
        }
    }
    Ok(())
}
