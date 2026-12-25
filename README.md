# olap

A small columnar OLAP engine in Rust. It is a personal learning project that follows CMU 15-721
(Advanced Database Systems), not a usable database. The only dependency is `sqlparser`.

## What works

- **Storage:** a PAX file format (`.pax`) with 65,536-row groups, zone maps, and bit-packed
  dictionary, frame-of-reference and delta encodings.
- **Execution:** a pull-based vectorized engine, 2,048 rows per chunk: scan, filter, project,
  sum, hash aggregate, limit. Operators work on flat, constant and dictionary vectors; scans
  support zone map pruning and late materialization.
- **Kernels:** arithmetic, comparisons, `LIKE`, `extract_year`, and branching, branchless,
  bitmap and AVX2 versions of a `<` filter.
- **Parallelism:** Q1 runs on N threads that claim row groups from a shared counter, then merge
  their partial aggregates.
- **Queries:** TPC-H Q1 and Q6, with plans built by hand in `src/main.rs`.

Not there yet: running SQL text, joins, and Q3, Q4, Q5 and Q17 (their SQL and expected answers
are in `queries/` and `expected/`). Only `lineitem` is converted to PAX.

## Generate data

Needs Rust and the [DuckDB CLI](https://duckdb.org) on `PATH` (tested with 1.95 and 1.5.6).

```sh
scripts/gen_tpch.sh 0.1 1       # scale factors; SF1 takes about 2 GB in data/
cargo build --release
./target/release/olap load                       # lineitem.csv -> lineitem.pax (SF0.1)
OLAP_DATA=data/sf1 ./target/release/olap load    # the same for SF1
```

The script installs DuckDB's `tpch` extension and rewrites `queries/` and `expected/`.

## Run Q1 and Q6

```sh
# SF0.1 by default; prefix with OLAP_DATA=data/sf1 for SF1
./target/release/olap q1          # one thread
./target/release/olap q1par 8     # 8 threads
./target/release/olap q6 1        # 1 timed run, then the answer
```

Sums are `f64`, so the last digits differ from DuckDB's decimals. To compare Q1 with
`expected/` at 10 significant digits (bash; no diff output means they match):

```sh
norm() { tr -d ' ' | tr ',' '|' | awk -F'|' '/^[ANR]\|/ {
  printf "%s %s", $1, $2; for (i = 3; i <= NF; i++) printf " %.10g", $i; print "" }'; }
diff <(./target/release/olap q1 | norm) <(norm < expected/sf0.1/q1.csv) && echo match
```

For Q6, compare the `Q6:` line with the number in `expected/sf0.1/q6.csv`.

`cargo test --release` runs the tests. Those that read `data/sf0.1/lineitem.pax` are reported
as ignored, with the commands to create it, when the file is missing.

## Benchmarks

For profiling with `perf`, see [docs/profiling.md](docs/profiling.md).

```sh
OLAP_DATA=data/sf1 taskset -c 2 ./target/release/olap q6 20    # Q6, pinned to one core
OLAP_DATA=data/sf1 ./target/release/olap q1scale               # Q1 on 1 to 28 threads
./target/release/olap scans && scripts/bench_parquet.sh 0.1    # CSV and PAX, then DuckDB on Parquet
./target/release/olap kernels bitmap_avx2                      # or branching, branchless, bitmap
```

Measured 2026-12-25 at SF1 (6.0 M rows): i7-14700HX laptop (8 P-cores + 12 E-cores, 28 threads),
24 GB RAM, Fedora 44, rustc 1.95.0, balanced power profile, warm page cache, desktop apps open.
Times are medians: 20 runs for Q6, 15 per thread count for Q1. Both include opening the file.

| Query | Threads | Median | Speedup |
|---|---|---|---|
| Q6 | 1 | 133 ms | |
| Q1 | 1 | 511 ms | 1.0x |
| Q1 | 8 | 75 ms | 6.8x |
| Q1 | 16 | 52 ms | 9.8x |
| Q1 | 28 | 46 ms | 11.1x |
