# fmptools-rs

A concurrent Rust port of [FMP Tools](https://github.com/evanmiller/fmptools)
by Evan Miller. It reads FileMaker `.fmp12` and `.fp7` files and exports their
tables to SQLite, JSON or CSV. The SQLite and JSON output is the same as the
output of `fmp2sqlite` and `fmp2json` 0.2.3.

## Use

    cargo build --release
    target/release/fmptools sqlite -o out.db  file.fmp12
    target/release/fmptools json   -o out.json file.fmp12   # -o - for stdout
    target/release/fmptools csv    -o outdir  file.fmp12    # one CSV per table
    target/release/fmptools sqlite -j 8 -o outdir folder/ more.fmp12

With more than one input (or a folder), `-o` is an output folder and each
input gives `<name>.db`, `<name>.json` or `<name>/`. `-j N` sets the number of
threads; the default is all cores.

## Names that collide

SQLite compares names without case, and the SQLite export writes spaces as
`_`. So `Name`, `name` and `NAME` collide, and so do `First Name` and
`First_Name`. fmp2sqlite stops with "duplicate column name" or "table already
exists" on such names. This port keeps the first name as it is and gives the
next ones the first free suffix: `name_2`, `NAME_3`. All three exports use
these names: SQLite tables and columns, CSV headers and file names, and the
JSON table names, column lists and row keys. Files without collisions export
exactly as before.

## How it works

1. The file is memory-mapped (memmap2).
2. One sequential pass reads the sector headers and finds the chain of leaf
   blocks.
3. The leaf blocks are decoded in parallel (rayon). Each block gives a short
   list of the chunks that carry table names, column names and values.
4. Each table replays its chunks through the fmptools value state machine;
   tables run in parallel.
5. The SCSU text of the values is decoded in parallel.
6. Several input files are processed at the same time.

fmptools walks the whole block chain once for the table list and twice for
each table, and fmp2sqlite commits each row on its own. This port walks the
chain once and writes each SQLite file in one transaction.

## Not supported

- FileMaker 3-6 files (`.fp3`, `.fp5`).
- Encrypted files (Encryption at Rest).
- The `fmp2excel` and `fmpdump` tools.

## License

MIT. The format logic is derived from FMP Tools, Copyright (c) 2020 Evan
Miller. See `LICENSE`.
