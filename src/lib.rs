// fmptools-rs: a concurrent Rust port of FMP Tools
// (https://github.com/evanmiller/fmptools).
// FMP Tools is Copyright (c) 2020 Evan Miller. MIT License; see LICENSE.
//! Read the tables, columns and values of FileMaker .fmp12 and .fp7 files.
//!
//! Export indexes leaf runs once, then decodes each table in chain order.
//! Block parsing and SCSU conversion run in parallel.

pub mod export;
pub mod format;
pub mod json;
pub mod scsu;

use format::{Event, File, T_REF_SIMPLE, T_SEGMENT};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};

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

/// A run follows leaf links. Adjacent leaves need not be adjacent on disk.
struct Run {
    first: usize,
    len: usize,
}

#[derive(Default)]
struct Blocks {
    runs: Vec<Run>,
    last: Option<usize>,
}

impl Blocks {
    fn record(&mut self, position: usize, block: usize) {
        if self.last.is_some_and(|last| last + 1 == position) {
            self.runs.last_mut().unwrap().len += 1;
        } else {
            self.runs.push(Run { first: block, len: 1 });
        }
        self.last = Some(position);
    }
}

enum Image<'a> {
    Borrowed(&'a [u8]),
    Mapped(memmap2::Mmap),
}

impl Image<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(data) => data,
            Self::Mapped(map) => map,
        }
    }

    fn release_pages(&mut self) {
        #[cfg(unix)]
        if let Self::Mapped(map) = self {
            // SAFETY: exclusive access, no slices into the map survive this
            // call. The read-only file is unchanged, so faults reload its bytes.
            unsafe {
                let _ = map.unchecked_advise(memmap2::UncheckedAdvice::DontNeed);
            }
        }
    }
}

struct TableIndex<'a> {
    image: Image<'a>,
    tables: Vec<(u32, Vec<u8>, Blocks)>,
}

impl<'a> TableIndex<'a> {
    fn scan(mut image: Image<'a>) -> Result<Self, Error> {
        let mut chain = File::open(image.bytes())?.leaves();
        let mut catalog = Vec::new();
        let mut blocks = HashMap::<u32, Blocks>::new();
        let mut position = 0;
        // Release mapped pages every 64 MiB of leaves, even if the host
        // has enough free RAM to keep the entire input resident.
        'scan: loop {
            let file = File::open(image.bytes())?;
            for _ in 0..16_384 {
                let Some(block) = chain.next(&file) else {
                    break 'scan;
                };
                // Visible top keys are nondecreasing within each block.
                let mut previous = None;
                file.visit_block(block, |ev| {
                    let key = ev.path[0];
                    if key == 3 {
                        catalog.push(ev);
                    } else if previous != Some(key) {
                        blocks.entry(key).or_default().record(position, block);
                        previous = Some(key);
                    }
                })?;
                position += 1;
            }
            image.release_pages();
        }
        let tables = list_tables(image.bytes(), &catalog)
            .into_iter()
            .map(|(index, name)| {
                let leaves = blocks.remove(&(index + 128)).unwrap_or_default();
                (index, name, leaves)
            })
            .collect();
        image.release_pages();
        Ok(Self { image, tables })
    }

    fn decode(&mut self, i: usize, rows: &AtomicU32) -> Result<Table, Error> {
        let (index, name, blocks) = &self.tables[i];
        let file = File::open(self.image.bytes())?;
        let mut reader = Reader::new(file.data);
        // Bound temporary events even for a single large table. Restore chain
        // order before replay so values can span blocks and batches.
        let mut leaves = blocks.runs.iter().flat_map(|run| {
            std::iter::successors(Some(run.first), |&b| file.next_block(b).checked_sub(1))
                .take(run.len)
        });
        loop {
            let batch: Vec<_> = leaves.by_ref().take(256).collect();
            if batch.is_empty() {
                break;
            }
            let events: Result<Vec<_>, Error> = batch
                .par_iter()
                .map(|&block| {
                    let mut events = Vec::new();
                    file.visit_block(block, |ev| {
                        if ev.path[0] == index + 128 {
                            events.push(ev);
                        }
                    })?;
                    Ok(events)
                })
                .collect();
            for ev in events?.into_iter().flatten() {
                reader.process(&ev);
            }
            rows.store(reader.current_row, Ordering::Relaxed);
        }
        let table = reader.finish(*index, name.clone());
        self.image.release_pages();
        Ok(table)
    }
}

/// Collect all tables for callers that need the complete database image.
pub fn read_tables(data: &[u8]) -> Result<Vec<Table>, Error> {
    let mut index = TableIndex::scan(Image::Borrowed(data))?;
    let rows = AtomicU32::new(0);
    (0..index.tables.len()).map(|i| index.decode(i, &rows)).collect()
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

fn list_tables(data: &[u8], catalog: &[Event]) -> Vec<(u32, Vec<u8>)> {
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
    // Until conversion, start and end index parts instead of UTF-8 bytes.
    values: Vec<Value>,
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
        self.values.push(Value {
            row: self.current_row,
            column: self.last_column - 1,
            start: self.value_parts_start,
            end: self.parts.len(),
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

    fn new(data: &'a [u8]) -> Self {
        Self {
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
        }
    }

    fn process(&mut self, ev: &Event) {
        if ev.level >= 4 && ev.p(1) == 3 && ev.p(2) == 5 {
            if let Some(first) = name_chunk(ev, 4) {
                let ci = ev.p(3);
                if ci == 0 || ci > MAX_INDEX {
                    return;
                }
                let c = grow(&mut self.columns, ci);
                append_name(&mut c.name, first, data_of(self.data, ev));
                c.index = ci;
                return;
            }
        }
        if (ev.level == 4 || ev.level == 5) && ev.p(1) == 3 && ev.p(2) == 5 {
            return; // other column metadata
        }
        self.process_value(ev);
    }

    fn finish(mut self, index: u32, name: Vec<u8>) -> Table {
        self.flush();

        let Reader { arena, parts, mut values, columns, .. } = self;
        const BATCH: usize = 4096;
        let batches: Vec<Vec<u8>> = values
            .par_chunks_mut(BATCH)
            .map(|batch| {
                let mut text = Vec::new();
                for v in batch {
                    let start = text.len();
                    for part in &parts[v.start..v.end] {
                        text.extend(std::iter::repeat(REPETITION_SEPARATOR).take(part.seps as usize));
                        let raw = &arena[part.raw.clone()];
                        scsu::convert(XOR, raw, &mut text, 4 * raw.len() + 1);
                    }
                    v.start = start;
                    v.end = text.len();
                }
                text
            })
            .collect();
        drop((arena, parts));
        let mut batches = batches.into_iter();
        let mut text = batches.next().unwrap_or_default();
        text.reserve_exact(batches.as_slice().iter().map(Vec::len).sum());
        for (bytes, batch) in batches.zip(values.chunks_mut(BATCH).skip(1)) {
            for v in batch {
                v.start += text.len();
                v.end += text.len();
            }
            text.extend_from_slice(&bytes);
        }
        let named: Vec<Column> = columns.iter().filter(|c| c.index != 0).cloned().collect();
        Table { index, name, columns: named, value_columns: columns, values, text }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use format::Event;

    struct Builder {
        data: Vec<u8>,
        events: Vec<Event>,
    }

    impl Builder {
        /// Add a REF_SIMPLE chunk at `path` whose data is `text` as stored on disk.
        fn chunk(&mut self, path: &[u32], key: u16, text: &str) {
            let off = self.data.len();
            self.data.extend(text.bytes().map(|b| b ^ XOR));
            let mut ev = Event {
                path: [0; 5],
                plen: [1; 5],
                level: path.len() as u8,
                typ: T_REF_SIMPLE,
                code: 0x06,
                ref_simple: key,
                segment: 0,
                data_off: off,
                data_len: text.len() as u32,
            };
            ev.path[..path.len()].copy_from_slice(path);
            self.events.push(ev);
        }
    }

    /// Two tables whose names differ only by case; the first has columns
    /// that collide exactly, by case, and by space vs '_'.
    fn tables() -> Vec<Table> {
        let mut b = Builder { data: Vec::new(), events: Vec::new() };
        b.chunk(&[3, 16, 5, 129], 16, "People");
        b.chunk(&[3, 16, 5, 130], 16, "people");
        for (i, n) in ["Name", "name", "First Name", "First_Name"].iter().enumerate() {
            b.chunk(&[129, 3, 5, i as u32 + 1], 16, n);
        }
        for row in 1..=2u32 {
            for col in 1..=4u16 {
                b.chunk(&[129, 5, row], col, &format!("r{row}c{col}"));
            }
        }
        b.chunk(&[130, 3, 5, 1], 16, "A");
        b.chunk(&[130, 5, 1], 1, "x");

        let catalog: Vec<_> = b.events.iter().copied().filter(|e| e.path[0] == 3).collect();
        list_tables(&b.data, &catalog)
            .into_iter()
            .map(|(index, name)| {
                let mut reader = Reader::new(&b.data);
                for ev in b.events.iter().filter(|e| e.path[0] == index + 128) {
                    reader.process(ev);
                }
                reader.finish(index, name)
            })
            .collect()
    }

    #[test]
    fn duplicate_names_end_to_end() {
        let tables = tables();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].columns.len(), 4);
        assert_eq!(tables[0].values.len(), 8);

        let dir = std::env::temp_dir().join(format!("fmptools-rs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // SQLite: unique table and column names, no value lost
        let db_path = dir.join("t.db");
        export::write_sqlite(&tables, &db_path).unwrap();
        let db = rusqlite::Connection::open(&db_path).unwrap();
        let names: Vec<String> = db
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(names, ["People", "people_2"]);
        let cols: Vec<String> = db
            .prepare("SELECT name FROM pragma_table_info('People')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(cols, ["Name", "name_2", "First_Name", "First_Name_2"]);
        let row2: (String, String, String, String) = db
            .query_row("SELECT * FROM People WHERE rowid = 2", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!(row2, ("r2c1".into(), "r2c2".into(), "r2c3".into(), "r2c4".into()));
        let x: String = db.query_row("SELECT A FROM people_2", [], |r| r.get(0)).unwrap();
        assert_eq!(x, "x");
        drop(db);

        // JSON: one key per field in each row, names as in the column list
        let json_path = dir.join("t.json");
        export::write_json(&tables, &json_path).unwrap();
        let json = std::fs::read_to_string(&json_path).unwrap();
        for key in ["\"Name\": \"r1c1\"", "\"name_2\": \"r1c2\"", "\"First Name\": \"r1c3\"", "\"First_Name_2\": \"r1c4\""] {
            assert!(json.contains(key), "missing {key}");
        }
        assert!(json.contains("\"name\": \"people_2\""));
        assert!(!json.contains("\"name\": \"r1c2\""));

        // CSV: same names in the header, one file per table
        let csv_dir = dir.join("csv");
        export::write_csv(&tables, &csv_dir).unwrap();
        let csv = std::fs::read_to_string(csv_dir.join("People.csv")).unwrap();
        assert_eq!(csv, "Name,name_2,First Name,First_Name_2\r\nr1c1,r1c2,r1c3,r1c4\r\nr2c1,r2c2,r2c3,r2c4\r\n");
        assert!(csv_dir.join("people_2.csv").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
