# fmptools-rs

This is a concurrent Rust port of
[FMP Tools](https://github.com/evanmiller/fmptools) by Evan Miller. It reads
FileMaker `.fmp12` and `.fp7` files. It exports their tables to SQLite, JSON
or CSV. The SQLite and JSON output is the same as the output of `fmp2sqlite`
and `fmp2json` 0.2.3. The tool streams the data, one table at a time, so it
can convert files that are larger than the available RAM.

## Use

    cargo build --release
    target/release/fmptools sqlite -o out.db  file.fmp12
    target/release/fmptools json   -o out.json file.fmp12   # -o - for stdout
    target/release/fmptools csv    -o outdir  file.fmp12    # one CSV per table
    target/release/fmptools sqlite -j 8 -o outdir folder/ more.fmp12

If you give more than one input, or a folder, `-o` is an output folder. Each
input gives `<name>.db`, `<name>.json` or `<name>/`. The default output folder
is the current folder. Existing output files are replaced. Use `-j N` to set
the number of threads. The default is all cores.

Progress goes to stderr, including when you redirect it to a file or pipe.
Each line names the input file. The first line marks the start of the scan.
The next shows the table count and scan time. Every 30 seconds during a
long decode or write, the tool reports the table name, rows processed in
that step and elapsed time. Each completed table shows its position
`[i/n]`, name, row count and elapsed time.

Use `-q` or `--quiet` to hide progress. Errors still go to stderr.
With `json -o -`, stdout contains only JSON.

## Names that collide

SQLite compares names without case. The SQLite export also writes spaces as
`_`. So `Name`, `name` and `NAME` collide. `First Name` and `First_Name`
also collide. fmp2sqlite stops with "duplicate column name" or "table already
exists" on such names.

This port keeps the first name as it is. It gives each next name the first
free suffix, for example `name_2` and `NAME_3`. All three exports use these
names:

- SQLite tables and columns
- CSV headers and file names
- JSON table names, column lists and row keys

Files without collisions export as before.

## How it works

The tool streams each file. It holds one decoded table in memory at a time,
plus the table that the writer exports.

1. The tool memory-maps the file (memmap2).
2. One pass over the leaf chain reads the catalog. It records the runs of
   blocks for each table. A block can belong to more than one table.
3. The tool decodes one table at a time. It reads the blocks of the table in
   batches of 256, decodes each batch in parallel, and replays the events in
   chain order. It converts the SCSU text in parallel.
4. The writer exports one table while the reader decodes the next table.
   At most two decoded tables exist at the same time. Each SQLite file uses
   one transaction.
5. On Unix, the tool releases the mapped pages of the file after every 64 MiB
   of leaves during the scan. It releases them again after each table. The
   operating system reloads a page from the file if the tool needs it again.

The scan is the largest memory user. During the scan, the resident memory
grows with the size of the file (see Performance). Page release then lowers
it before the first table is written.

Several input files can run at the same time. The two-table limit applies to
each file. The library function `read_tables` still returns all tables.

## Performance

A user measured these results with a release build. The machine was a Mac
with an Apple Silicon processor, 12 cores and 18 GB of RAM.
The comparison tool is fmp2sqlite 0.2.3.

| Input | Time | Peak resident memory | Result |
|---|---|---|---|
| 3 MB, 17 tables | 0.2 s | small | Content identical to fmp2sqlite 0.2.3. |
| 2.7 GB, 68 tables, 1.5M rows | 9.9 s | 5.2 GB | Content identical to fmp2sqlite 0.2.3. All 1.5M rows were compared by SHA-256. |
| 39 GB, 186 tables | 5 min 20 s | About 9.4 GB during the scan, about 2 GB while the tables were written | Completed. fmp2sqlite 0.2.3 reached 27% in 6 hours and was then stopped. |

On the 2.7 GB file, this tool is about two orders of magnitude faster than
fmp2sqlite 0.2.3.

The scan phase uses the most memory. On the 39 GB file, it peaked at about
9.4 GB. Memory use then fell to about 2 GB while the tables were written.
Use a machine with enough RAM for this peak when you convert a very large
file.

A table with 488 columns and two case-only name collisions converted with all
columns intact.

## Not supported

- FileMaker 3-6 files (`.fp3`, `.fp5`).
- Encrypted files (Encryption at Rest).
- The `fmp2excel` and `fmpdump` tools.
- Page release on non-Unix systems. The tool still streams tables there, but
  it does not release the mapped pages.

## License

This project uses the MIT license. The format logic comes from FMP Tools,
Copyright (c) 2020 Evan Miller. See `LICENSE`.
