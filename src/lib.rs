// fmptools-rs: a concurrent Rust port of FMP Tools
// (https://github.com/evanmiller/fmptools).
// FMP Tools is Copyright (c) 2020 Evan Miller. MIT License; see LICENSE.
//! Read the tables, columns and values of FileMaker .fmp12 and .fp7 files.
//!
//! Design: one sequential pass over the sector headers finds the chain of
//! leaf blocks. The blocks are then decoded in parallel into small event
//! records. Each table replays its events through the same state machine as
//! fmptools (in parallel over tables), and the text conversion of the values
//! runs in parallel at the end.

pub mod format;
pub mod json;
pub mod scsu;

use format::{Event, File, T_REF_SIMPLE, T_SEGMENT};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fmt;

const MAX_INDEX: u32 = 100_000;
const NAME_SIZE: usize = 64;
const XOR: u8 = 0x5A;
const REPETITION_SEPARATOR: u8 = 0x1D;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Read,
    BadMagic,
    Encrypted,
    BadSectorCount,
    DataExceedsSector,
    UnrecognizedCode(u8),
    Unsupported(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Read => write!(f, "file too short"),
            Error::BadMagic => write!(f, "not a FileMaker file (bad magic number)"),
            Error::Encrypted => write!(f, "encrypted file (Encryption at Rest) is not supported"),
            Error::BadSectorCount => write!(f, "bad sector count"),
            Error::DataExceedsSector => write!(f, "chunk data exceeds sector size"),
            Error::UnrecognizedCode(c) => write!(f, "unrecognized chunk code 0x{c:02x}"),
            Error::Unsupported(what) => write!(f, "{what} are not supported"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Column {
    /// 1-based column index in the file.
    pub index: u32,
    /// UTF-8 name, cut to 63 bytes as fmptools does.
    pub name: Vec<u8>,
}

impl Column {
    pub fn name_str(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }
}

/// One value as fmptools delivers it to its value handler.
#[derive(Clone, Debug)]
pub struct Value {
    /// 1-based row number (a counter, as in fmptools).
    pub row: u32,
    /// Position in `Table::value_columns` (column index - 1).
    pub column: u32,
    /// Byte range of the UTF-8 text in `Table::text`.
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub struct Table {
    pub index: u32,
    pub name: Vec<u8>,
    /// Named columns, in index order (fmptools `fmp_list_columns`).
    pub columns: Vec<Column>,
    /// Column slots as seen by the value reader; slot i has index i+1.
    pub value_columns: Vec<Column>,
    /// Values in delivery order.
    pub values: Vec<Value>,
    /// Text of all values.
    pub text: Vec<u8>,
}

impl Table {
    #[inline]
    pub fn text_of(&self, v: &Value) -> &[u8] {
        &self.text[v.start..v.end]
    }

    pub fn name_str(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }
}

/// Open a file with a memory map.
pub fn map_file(path: &std::path::Path) -> Result<memmap2::Mmap, Error> {
    let f = std::fs::File::open(path)?;
    // SAFETY: the file is opened read only; a concurrent writer could change
    // the bytes under us, which is the usual caveat for read-only maps.
    Ok(unsafe { memmap2::Mmap::map(&f)? })
}

/// Read every table of a database image.
pub fn read_tables(data: &[u8]) -> Result<Vec<Table>, Error> {
    let file = File::open(data)?;
    let blocks = file.events()?;

    // bucket the events by top path value, keeping chain order
    let mut catalog: Vec<&Event> = Vec::new();
    let mut by_table: HashMap<u32, Vec<&Event>> = HashMap::new();
    for ev in blocks.iter().flatten() {
        let p0 = ev.path[0];
        if p0 == 3 {
            catalog.push(ev);
        } else {
            by_table.entry(p0).or_default().push(ev);
        }
    }

    let tables = list_tables(data, &catalog);
    let empty = Vec::new();
    let out: Vec<Table> = tables
        .into_par_iter()
        .map(|(index, name)| {
            let evs = by_table.get(&(index + 128)).unwrap_or(&empty);
            read_table(data, index, name, evs)
        })
        .collect();
    Ok(out)
}

/// fmptools `name_chunk`: does the event carry part of an object name?
/// Returns Some(first) if it does.
#[inline]
fn name_chunk(ev: &Event, node_level: usize) -> Option<bool> {
    let level = ev.level as usize;
    if level == node_level {
        if ev.typ == T_REF_SIMPLE && ev.ref_simple == 16 {
            return Some(true);
        }
        return None;
    }
    if level == node_level + 1 && ev.p(node_level) == 16 {
        if ev.typ == T_REF_SIMPLE && ev.ref_simple >= 1 {
            return Some(ev.ref_simple == 1);
        }
        if ev.typ == T_SEGMENT && ev.segment >= 1 {
            return Some(ev.segment == 1);
        }
    }
    None
}

#[inline]
fn data_of<'a>(data: &'a [u8], ev: &Event) -> &'a [u8] {
    &data[ev.data_off..ev.data_off + ev.data_len as usize]
}

/// fmptools `append_name`.
fn append_name(name: &mut Vec<u8>, first: bool, bytes: &[u8]) {
    let used = if first { 0 } else { name.len() };
    if used + 1 >= NAME_SIZE {
        return;
    }
    name.truncate(used);
    scsu::convert(XOR, bytes, name, NAME_SIZE - used);
}

fn grow(cols: &mut Vec<Column>, index: u32) -> &mut Column {
    if index as usize > cols.len() {
        cols.resize(index as usize, Column::default());
    }
    &mut cols[index as usize - 1]
}

fn list_tables(data: &[u8], catalog: &[&Event]) -> Vec<(u32, Vec<u8>)> {
    let mut tables: Vec<Column> = Vec::new();
    for ev in catalog {
        if ev.level >= 4 && ev.p(1) == 16 && ev.p(2) == 5 && ev.p(3) >= 128 {
            if let Some(first) = name_chunk(ev, 4) {
                let index = ev.p(3) - 128;
                if index == 0 || index > MAX_INDEX {
                    continue;
                }
                let t = grow(&mut tables, index);
                append_name(&mut t.name, first, data_of(data, ev));
                t.index = index;
            }
        }
    }
    tables.into_iter().filter(|t| t.index != 0).map(|t| (t.index, t.name)).collect()
}

/// A value whose text is not converted yet: a list of repetitions, each
/// with the separators that come before it and its raw bytes.
struct RawValue {
    row: u32,
    column: u32,
    parts: std::ops::Range<usize>,
}

struct Part {
    seps: u32,
    raw: std::ops::Range<usize>,
}

struct Reader<'a> {
    data: &'a [u8],
    current_row: u32,
    last_row: u32,
    last_column: u32,
    last_repetition: u32,
    have_value: bool,
    columns: Vec<Column>,
    arena: Vec<u8>,
    parts: Vec<Part>,
    value_parts_start: usize,
    values: Vec<RawValue>,
}

impl<'a> Reader<'a> {
    fn finish_repetition(&mut self) {
        if let Some(last) = self.parts.last_mut() {
            last.raw.end = self.arena.len();
        }
    }

    fn open_part(&mut self, seps: u32) {
        let n = self.arena.len();
        self.parts.push(Part { seps, raw: n..n });
    }

    fn flush(&mut self) {
        if !self.have_value {
            return;
        }
        self.finish_repetition();
        self.have_value = false;
        self.values.push(RawValue {
            row: self.current_row,
            column: self.last_column - 1,
            parts: self.value_parts_start..self.parts.len(),
        });
        self.value_parts_start = self.parts.len();
    }

    fn decode_key(&self, key: u32, key_len: u8) -> (u32, u32) {
        let n = self.columns.len() as u32;
        if key >= 1 && key <= n {
            return (key, 1);
        }
        if key_len == 2 && key >= 0x80 {
            let cand = (key - 0x80) >> 8;
            let rep = (key - 0x80) & 0xFF;
            if cand >= 1 && cand <= n && rep >= 1 {
                return (cand, rep);
            }
        }
        (0, 1)
    }

    fn is_long_string(&self, row: u32, col: u32) -> bool {
        if self.last_column == 0 || col < self.last_column {
            row > self.last_row
        } else {
            row == self.last_row
        }
    }

    fn process_value(&mut self, ev: &Event) {
        let mut column_index = 0;
        let mut repetition = 1;
        let mut long_string = false;
        let level = ev.level;
        if level == 4 && ev.path[0] >= 128 && ev.p(1) == 5 {
            let (c, r) = self.decode_key(ev.p(3), ev.plen_at(3));
            column_index = c;
            repetition = r;
            if c == 0 || !self.is_long_string(ev.p(2), c) {
                return;
            }
            if ev.typ == T_REF_SIMPLE && ev.ref_simple == 0 {
                return; // rich-text formatting
            }
            long_string = true;
        } else if level == 3 && ev.path[0] >= 128 && ev.p(1) == 5 {
            let key_len = if ev.typ == T_SEGMENT {
                if ev.code == 0x0F { 2 } else { 1 }
            } else if (0x09..=0x0E).contains(&ev.code) {
                2
            } else {
                1
            };
            if ev.typ == T_REF_SIMPLE {
                if ev.ref_simple == 252 {
                    return;
                }
                (column_index, repetition) = self.decode_key(ev.ref_simple as u32, key_len);
            } else {
                (column_index, repetition) = self.decode_key(ev.segment as u32, key_len);
            }
        }
        if column_index == 0 || self.columns[column_index as usize - 1].index == 0 {
            return;
        }
        let row = ev.p(2);
        if self.have_value && (column_index != self.last_column || row != self.last_row) {
            self.flush();
        } else if self.have_value && repetition != self.last_repetition {
            self.finish_repetition();
            let n = if repetition > self.last_repetition { repetition - self.last_repetition } else { 1 };
            self.open_part(n);
        } else if self.have_value && !long_string {
            self.flush();
        }
        if row != self.last_row || column_index < self.last_column {
            self.current_row += 1;
        }
        if !self.have_value {
            self.open_part(repetition - 1);
            self.have_value = true;
        }
        self.arena.extend_from_slice(data_of(self.data, ev));
        self.last_row = row;
        self.last_column = column_index;
        self.last_repetition = repetition;
    }
}

fn read_table(data: &[u8], index: u32, name: Vec<u8>, evs: &[&Event]) -> Table {
    let mut r = Reader {
        data,
        current_row: 0,
        last_row: 0,
        last_column: 0,
        last_repetition: 0,
        have_value: false,
        columns: Vec::new(),
        arena: Vec::new(),
        parts: Vec::new(),
        value_parts_start: 0,
        values: Vec::new(),
    };
    for ev in evs {
        if ev.level >= 4 && ev.p(1) == 3 && ev.p(2) == 5 {
            if let Some(first) = name_chunk(ev, 4) {
                let ci = ev.p(3);
                if ci == 0 || ci > MAX_INDEX {
                    continue;
                }
                let c = grow(&mut r.columns, ci);
                append_name(&mut c.name, first, data_of(data, ev));
                c.index = ci;
                continue;
            }
        }
        if (ev.level == 4 || ev.level == 5) && ev.p(1) == 3 && ev.p(2) == 5 {
            continue; // other column metadata
        }
        r.process_value(ev);
    }
    r.flush();

    let Reader { arena, parts, values: raw, columns, .. } = r;
    // convert the text in parallel, one output buffer per batch of values
    let batches: Vec<(Vec<u8>, Vec<Value>)> = raw
        .par_chunks(4096)
        .map(|batch| {
            let mut text = Vec::new();
            let mut vals = Vec::with_capacity(batch.len());
            for v in batch {
                let start = text.len();
                for part in &parts[v.parts.clone()] {
                    text.extend(std::iter::repeat(REPETITION_SEPARATOR).take(part.seps as usize));
                    let raw = &arena[part.raw.clone()];
                    scsu::convert(XOR, raw, &mut text, 4 * raw.len() + 1);
                }
                vals.push(Value { row: v.row, column: v.column, start, end: text.len() });
            }
            (text, vals)
        })
        .collect();
    let total: usize = batches.iter().map(|b| b.0.len()).sum();
    let mut text = Vec::with_capacity(total);
    let mut values = Vec::with_capacity(raw.len());
    for (t, vals) in batches {
        let off = text.len();
        text.extend_from_slice(&t);
        values.extend(vals.into_iter().map(|v| Value { start: v.start + off, end: v.end + off, ..v }));
    }
    let named: Vec<Column> = columns.iter().filter(|c| c.index != 0).cloned().collect();
    Table { index, name, columns: named, value_columns: columns, values, text }
}
