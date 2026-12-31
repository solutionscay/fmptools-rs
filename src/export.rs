// Writers for the fmptools-rs exports. SQLite and JSON follow fmp2sqlite and
// fmp2json of FMP Tools, Copyright (c) 2020 Evan Miller. MIT License.
//! SQLite, JSON and CSV export, and the naming rule they share.

use crate::json::Gen;
use crate::Table;
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The form in which two names collide in SQLite: ASCII letters fold to lower
/// case (SQLite folds only ASCII) and a space equals '_' (the SQLite export
/// writes spaces as '_').
fn name_key(name: &[u8]) -> Vec<u8> {
    name.iter().map(|&b| if b == b' ' { b'_' } else { b.to_ascii_lowercase() }).collect()
}

/// Give each name a unique form. The first name of each collision group
/// stays as it is. The next ones get the first free suffix `_2`, `_3`, ...
/// A suffix never takes a name that is in the list already.
pub fn unique_names<'a>(names: impl IntoIterator<Item = &'a [u8]>) -> Vec<Vec<u8>> {
    let names: Vec<&[u8]> = names.into_iter().collect();
    let mut taken: HashSet<Vec<u8>> = names.iter().map(|n| name_key(n)).collect();
    let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(names.len());
    names
        .iter()
        .map(|&n| {
            if seen.insert(name_key(n)) {
                return n.to_vec();
            }
            (2u32..)
                .map(|i| {
                    let mut c = n.to_vec();
                    c.extend_from_slice(format!("_{i}").as_bytes());
                    c
                })
                .find(|c| {
                    let k = name_key(c);
                    if taken.contains(&k) {
                        false
                    } else {
                        taken.insert(k.clone());
                        seen.insert(k);
                        true
                    }
                })
                .unwrap()
        })
        .collect()
}

/// Unique table names, in table order.
pub fn table_names(tables: &[Table]) -> Vec<Vec<u8>> {
    unique_names(tables.iter().map(|t| t.name.as_slice()))
}

/// Unique column names, by value-column slot (column index - 1). Slots of
/// unnamed columns are empty; no value refers to them.
pub fn column_labels(t: &Table) -> Vec<Vec<u8>> {
    let mut labels = vec![Vec::new(); t.value_columns.len()];
    let unique = unique_names(t.columns.iter().map(|c| c.name.as_slice()));
    for (c, u) in t.columns.iter().zip(unique) {
        labels[c.index as usize - 1] = u;
    }
    labels
}

/// A name for use inside double quotes in SQL.
fn sql_ident(name: &[u8]) -> String {
    String::from_utf8_lossy(name).replace('"', "\"\"")
}

/// Same document as fmp2json, but tables and columns carry the names of
/// `unique_names`, so a row never has two keys with the same name.
pub fn write_json(tables: &[Table], out: &Path) -> Result<(), BoxError> {
    let table_names = table_names(tables);
    let mut w: Box<dyn Write> = if out == Path::new("-") {
        Box::new(std::io::stdout().lock())
    } else {
        Box::new(std::fs::File::create(out)?)
    };
    const CHUNK: usize = 1 << 20;
    let mut buf = Vec::with_capacity(CHUNK + 4096);
    let mut g = Gen::new(&mut buf);
    g.array_open();
    for (t, tname) in tables.iter().zip(&table_names) {
        let labels = column_labels(t);
        g.map_open();
        g.string(b"name");
        g.string(tname);
        g.string(b"columns");
        g.array_open();
        for c in &t.columns {
            g.map_open();
            g.string(b"name");
            g.string(&labels[c.index as usize - 1]);
            g.map_close();
        }
        g.array_close();
        g.string(b"values");
        g.array_open();
        let mut last_row = 0;
        for v in &t.values {
            if v.row != last_row {
                if last_row != 0 {
                    g.map_close();
                }
                g.map_open();
                g.drain_to(&mut w, CHUNK)?;
            }
            g.string(&labels[v.column as usize]);
            g.string(t.text_of(v));
            last_row = v.row;
        }
        if last_row != 0 {
            g.map_close();
        }
        g.array_close();
        g.map_close();
    }
    g.array_close();
    g.drain_to(&mut w, 0)?;
    w.flush()?;
    Ok(())
}

/// Same tables and rows as fmp2sqlite: every column is TEXT, spaces in
/// column names become '_'. Table and column names come from
/// `unique_names`. All inserts go in one transaction.
pub fn write_sqlite(tables: &[Table], out: &Path) -> Result<(), BoxError> {
    let table_names = table_names(tables);
    if out.exists() {
        std::fs::remove_file(out)?;
    }
    let db = rusqlite::Connection::open(out)?;
    db.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = 0; BEGIN;")?;
    for (t, tname) in tables.iter().zip(&table_names) {
        if t.columns.is_empty() {
            eprintln!("Skipping table \"{}\": no columns", t.name_str());
            continue;
        }
        let name = sql_ident(tname);
        let labels = column_labels(t);
        let cols: Vec<String> = t
            .columns
            .iter()
            .map(|c| sql_ident(&labels[c.index as usize - 1]).replace(' ', "_"))
            .collect();
        let create = format!(
            "CREATE TABLE \"{name}\" ({});",
            cols.iter().map(|c| format!("\"{c}\" TEXT")).collect::<Vec<_>>().join(", ")
        );
        let insert = format!(
            "INSERT INTO \"{name}\" ({}) VALUES ({});",
            cols.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", "),
            t.columns.iter().map(|c| format!("?{}", c.index)).collect::<Vec<_>>().join(", ")
        );
        db.execute_batch(&create)?;
        let mut stmt = db.prepare(&insert)?;
        let mut last_row = 0;
        for v in &t.values {
            if v.row != last_row && last_row > 0 {
                stmt.raw_execute()?;
                stmt.clear_bindings();
            }
            let raw = t.text_of(v);
            let text = std::str::from_utf8(raw)
                .map(std::borrow::Cow::Borrowed)
                .unwrap_or_else(|_| String::from_utf8_lossy(raw));
            stmt.raw_bind_parameter(v.column as usize + 1, text.as_ref())?;
            last_row = v.row;
        }
        if last_row > 0 {
            stmt.raw_execute()?;
        }
    }
    db.execute_batch("COMMIT;")?;
    Ok(())
}

/// One CSV file per table: a header of column names, then one line per row.
/// Column names and file names come from `unique_names`.
pub fn write_csv(tables: &[Table], out: &Path) -> Result<(), BoxError> {
    std::fs::create_dir_all(out)?;
    let safe: Vec<Vec<u8>> = table_names(tables)
        .iter()
        .map(|n| n.iter().map(|&b| if matches!(b, b'/' | b'\\' | 0) { b'_' } else { b }).collect())
        .collect();
    let file_names = unique_names(safe.iter().map(|n| n.as_slice()));
    for (t, fname) in tables.iter().zip(&file_names) {
        let fname = String::from_utf8_lossy(fname);
        let labels = column_labels(t);
        let mut buf = Vec::new();
        // map column index -> position in the header
        let mut pos = vec![usize::MAX; t.value_columns.len()];
        for (i, c) in t.columns.iter().enumerate() {
            pos[c.index as usize - 1] = i;
            if i > 0 {
                buf.push(b',');
            }
            csv_field(&mut buf, &labels[c.index as usize - 1]);
        }
        buf.extend_from_slice(b"\r\n");
        let mut row: Vec<Option<&[u8]>> = vec![None; t.columns.len()];
        let mut last_row = 0;
        let flush = |buf: &mut Vec<u8>, row: &mut Vec<Option<&[u8]>>| {
            for (i, v) in row.iter_mut().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                if let Some(v) = v.take() {
                    csv_field(buf, v);
                }
            }
            buf.extend_from_slice(b"\r\n");
        };
        for v in &t.values {
            if v.row != last_row && last_row != 0 {
                flush(&mut buf, &mut row);
            }
            let p = pos[v.column as usize];
            if p != usize::MAX {
                row[p] = Some(t.text_of(v));
            }
            last_row = v.row;
        }
        if last_row != 0 {
            flush(&mut buf, &mut row);
        }
        std::fs::write(out.join(format!("{fname}.csv")), &buf)?;
    }
    Ok(())
}

fn csv_field(buf: &mut Vec<u8>, s: &[u8]) {
    if s.iter().any(|&b| matches!(b, b',' | b'"' | b'\n' | b'\r')) {
        buf.push(b'"');
        for &b in s {
            if b == b'"' {
                buf.push(b'"');
            }
            buf.push(b);
        }
        buf.push(b'"');
    } else {
        buf.extend_from_slice(s);
    }
}

#[cfg(test)]
mod tests {
    use super::unique_names;

    fn run(names: &[&str]) -> Vec<String> {
        unique_names(names.iter().map(|n| n.as_bytes()))
            .into_iter()
            .map(|n| String::from_utf8(n).unwrap())
            .collect()
    }

    #[test]
    fn unique_names_rules() {
        // no collision: nothing changes
        assert_eq!(run(&["Name", "City", "Zip"]), ["Name", "City", "Zip"]);
        // exact and case-only duplicates
        assert_eq!(run(&["Name", "Name", "NAME", "name"]), ["Name", "Name_2", "NAME_3", "name_4"]);
        // a space collides with '_' (SQLite writes spaces as '_')
        assert_eq!(run(&["First Name", "First_Name"]), ["First Name", "First_Name_2"]);
        // a suffix never takes a name that the list holds already
        assert_eq!(run(&["Name", "Name", "Name_2"]), ["Name", "Name_3", "Name_2"]);
        assert_eq!(run(&["Name_2", "Name", "name"]), ["Name_2", "Name", "name_3"]);
        // only ASCII folds, as in SQLite
        assert_eq!(run(&["É", "é"]), ["É", "é"]);
    }
}
