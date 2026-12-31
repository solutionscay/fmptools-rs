// fmptools-rs command line tool. A Rust port of the fmp2sqlite and fmp2json
// tools of FMP Tools, Copyright (c) 2020 Evan Miller. MIT License.

use fmptools::{json::Gen, map_file, read_tables, Table};
use rayon::prelude::*;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
Usage: fmptools <sqlite|json|csv> [-j N] [-o OUTPUT] INPUT...

Export the tables of FileMaker .fmp12/.fp7 files.

INPUT is a file or a folder (its .fmp12 and .fp7 files are used).

  -o, --output PATH  With one input file: the output file (sqlite, json;
                     '-' is stdout for json) or folder (csv).
                     With more inputs: the output folder (default: .).
                     Each input gives <name>.db, <name>.json or <name>/.
  -j, --jobs N       Number of threads (default: all cores).
  -h, --help         Show this help.

Output files that exist are replaced. CSV gives one <table>.csv per table.";

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Sqlite,
    Json,
    Csv,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut format = None;
    let mut output: Option<PathBuf> = None;
    let mut jobs: usize = 0;
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("fmptools-rs {}", env!("CARGO_PKG_VERSION"));
                println!("A Rust port of FMP Tools, Copyright 2020 Evan Miller");
                println!("https://github.com/evanmiller/fmptools");
                return ExitCode::SUCCESS;
            }
            "-o" | "--output" => output = it.next().map(PathBuf::from),
            "-j" | "--jobs" => match it.next().and_then(|v| v.parse().ok()) {
                Some(n) => jobs = n,
                None => return usage_error("--jobs needs a number"),
            },
            _ if a.starts_with("--jobs=") || (a.starts_with("-j") && a.len() > 2) => match a
                .trim_start_matches("--jobs=")
                .trim_start_matches("-j")
                .parse()
            {
                Ok(n) => jobs = n,
                Err(_) => return usage_error("--jobs needs a number"),
            },
            _ if format.is_none() && !a.starts_with('-') => {
                format = Some(match a.as_str() {
                    "sqlite" => Format::Sqlite,
                    "json" => Format::Json,
                    "csv" => Format::Csv,
                    _ => return usage_error("format must be sqlite, json or csv"),
                })
            }
            _ if a.starts_with('-') && a != "-" => return usage_error(&format!("unknown option {a}")),
            _ => inputs.push(PathBuf::from(a)),
        }
    }
    let Some(format) = format else { return usage_error("give a format") };

    let mut files = Vec::new();
    for p in &inputs {
        if p.is_dir() {
            match collect_dir(p) {
                Ok(mut v) => files.append(&mut v),
                Err(e) => {
                    eprintln!("{}: {e}", p.display());
                    return ExitCode::FAILURE;
                }
            }
        } else {
            files.push(p.clone());
        }
    }
    if files.is_empty() {
        return usage_error("no input files");
    }

    let single = files.len() == 1 && !inputs.iter().any(|p| p.is_dir());
    let ext = match format {
        Format::Sqlite => ".db",
        Format::Json => ".json",
        Format::Csv => "",
    };
    let targets: Vec<(PathBuf, PathBuf)> = files
        .iter()
        .map(|f| {
            let out = match (&output, single) {
                (Some(o), true) => o.clone(),
                (o, _) => {
                    let dir = o.clone().unwrap_or_else(|| PathBuf::from("."));
                    let stem = f.file_stem().unwrap_or_default().to_string_lossy();
                    dir.join(format!("{stem}{ext}"))
                }
            };
            (f.clone(), out)
        })
        .collect();
    if !single {
        if let Some(o) = &output {
            if let Err(e) = std::fs::create_dir_all(o) {
                eprintln!("{}: {e}", o.display());
                return ExitCode::FAILURE;
            }
        }
    }

    let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs).build().expect("thread pool");
    let failures: usize = pool.install(|| {
        targets
            .par_iter()
            .map(|(input, out)| match export(format, input, out) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("{}: {e}", input.display());
                    1
                }
            })
            .sum()
    });
    if failures > 0 {
        eprintln!("{failures} of {} files failed", targets.len());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("fmptools: {msg}\n\n{USAGE}");
    ExitCode::from(2)
}

fn collect_dir(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .map(|e| {
                        let e = e.to_string_lossy().to_ascii_lowercase();
                        e == "fmp12" || e == "fp7"
                    })
                    .unwrap_or(false)
        })
        .collect();
    v.sort();
    Ok(v)
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn export(format: Format, input: &Path, out: &Path) -> Result<(), BoxError> {
    let map = map_file(input)?;
    let tables = read_tables(&map)?;
    match format {
        Format::Sqlite => write_sqlite(&tables, out),
        Format::Json => write_json(&tables, out),
        Format::Csv => write_csv(&tables, out),
    }
}

/// Same document as fmp2json.
fn write_json(tables: &[Table], out: &Path) -> Result<(), BoxError> {
    let mut w: Box<dyn Write> = if out == Path::new("-") {
        Box::new(std::io::stdout().lock())
    } else {
        Box::new(std::fs::File::create(out)?)
    };
    const CHUNK: usize = 1 << 20;
    let mut buf = Vec::with_capacity(CHUNK + 4096);
    let mut g = Gen::new(&mut buf);
    g.array_open();
    for t in tables {
        g.map_open();
        g.string(b"name");
        g.string(&t.name);
        g.string(b"columns");
        g.array_open();
        for c in &t.columns {
            g.map_open();
            g.string(b"name");
            g.string(&c.name);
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
            g.string(&t.value_columns[v.column as usize].name);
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
/// column names become '_'. All inserts go in one transaction.
fn write_sqlite(tables: &[Table], out: &Path) -> Result<(), BoxError> {
    if out.exists() {
        std::fs::remove_file(out)?;
    }
    let db = rusqlite::Connection::open(out)?;
    db.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = 0; BEGIN;")?;
    for t in tables {
        if t.columns.is_empty() {
            eprintln!("Skipping table \"{}\": no columns", t.name_str());
            continue;
        }
        let name = t.name_str();
        let cols: Vec<String> = t.columns.iter().map(|c| c.name_str().replace(' ', "_")).collect();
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
fn write_csv(tables: &[Table], out: &Path) -> Result<(), BoxError> {
    std::fs::create_dir_all(out)?;
    for t in tables {
        let fname: String = t
            .name_str()
            .chars()
            .map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c })
            .collect();
        let mut buf = Vec::new();
        // map column index -> position in the header
        let mut pos = vec![usize::MAX; t.value_columns.len()];
        for (i, c) in t.columns.iter().enumerate() {
            pos[c.index as usize - 1] = i;
            if i > 0 {
                buf.push(b',');
            }
            csv_field(&mut buf, &c.name);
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
