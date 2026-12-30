mod bench;
mod catalog;
mod exec;
mod storage;

use std::collections::HashMap;
use std::fs;
use std::hint::black_box;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use sqlparser::ast::{LimitClause, SelectItem, SetExpr, Statement, TableFactor};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

use crate::catalog::{Catalog, DataType, TableSchema};
use crate::exec::exec::{
    AggFunc, Bitmap, ColumnRange, Expr, Filter, HashAggregate, Limit, Operator, Project, Scalar,
    Scan, Sum, TableSource, Vector, VectorData,
};
use crate::exec::join::HashJoin;
use crate::exec::kernels::{
    select_lt_bitmap, select_lt_bitmap_avx2, select_lt_branching, select_lt_branchless,
};
use crate::exec::registry::Registry;
use crate::storage::csv::{CsvTable, load_csv, parse_date};
use crate::storage::pax::{self, PaxFile};

// Where the tables are. SF1: `OLAP_DATA=data/sf1 olap q1`.
fn data_dir() -> String {
    std::env::var("OLAP_DATA").unwrap_or("data/sf0.1".to_string())
}

// l_quantity, l_extendedprice, l_discount, l_shipdate
const Q6_COLUMNS: [usize; 4] = [4, 5, 6, 10];

// Scan position -> column: 0 l_quantity, 1 l_extendedprice, 2 l_discount, 3 l_tax,
// 4 l_returnflag, 5 l_linestatus, 6 l_shipdate
const Q1_COLUMNS: [usize; 7] = [4, 5, 6, 7, 8, 9, 10];

// `olap`                  load, then the scan benchmarks, then Q6
// `olap load [table]`     CSV -> PAX, compare file sizes (default lineitem)
// `olap join`             customer JOIN orders, prints the row count
// `olap scans`            CSV vs PAX scan benchmarks
// `olap q6 [runs]`        time TPC-H Q6 and print its answer
// `olap q1`               run TPC-H Q1 once and print its 4 rows
// `olap q1par [threads]`  the same on that many threads (default 1)
// `olap q1scale`          time Q1 on 1 to 28 threads and print the speedups
// `olap q3`               run TPC-H Q3 once and print its 10 rows
// `olap limit <n>`        Scan -> Limit(n) over all of lineitem; prints rows when n <= 20
// `olap like <col> <pat>` count lineitem rows WHERE <col> LIKE <pat>, e.g. l_shipmode '%AIR'
// `olap years`            SELECT extract_year(l_shipdate), count(*) FROM lineitem GROUP BY 1
// `olap pushdown`         how many row groups a filter on l_orderkey skips
// `olap kernels <k> [pct]` time filter kernel k (branching, branchless, bitmap, bitmap_avx2) at 1%..99%
//                         selectivity, or only at pct (what perf stat should measure)
// `olap pax 8,9 [runs]`   only scan those columns, so perf measures one workload
//                         instead of the whole program (see docs/profiling.md)
// Everything except `olap` and `olap load` needs the PAX file to exist already.
fn main() {
    let catalog = Catalog::tpch();
    let registry = Registry::new();
    let schema = catalog.get("lineitem").unwrap();
    let csv_path = format!("{}/lineitem.csv", data_dir());
    let pax_path = format!("{}/lineitem.pax", data_dir());

    let args: Vec<String> = std::env::args().collect();
    let command = args.get(1).map(String::as_str).unwrap_or("all");
    let result = match command {
        "all" => load(&csv_path, &pax_path, schema)
            .and_then(|_| scan_benchmarks(&csv_path, &pax_path, schema))
            .and_then(|_| q6_benchmark(&pax_path, None, schema, &registry)),
        "load" => load_table(&catalog, args.get(2)),
        "join" => join_demo(),
        "q3" => q3(&catalog, &registry),
        "scans" => scan_benchmarks(&csv_path, &pax_path, schema),
        "q6" => q6_benchmark(&pax_path, args.get(2), schema, &registry),
        "q1" => q1(&pax_path, schema, &registry),
        "q1par" => q1par(&pax_path, schema, &registry, args.get(2)),
        "q1scale" => q1scale(&pax_path, schema, &registry),
        "limit" => match args.get(2) {
            Some(n) => limit_demo(&pax_path, schema, n),
            None => Err("usage: olap limit <n>".to_string()),
        },
        "like" => match (args.get(2), args.get(3)) {
            (Some(column), Some(pattern)) => {
                like_demo(&pax_path, schema, &registry, column, pattern)
            }
            _ => Err("usage: olap like <column> <pattern>".to_string()),
        },
        "years" => years_demo(&pax_path, &registry),
        "pushdown" => pushdown_demo(&pax_path),
        "kernels" => match args.get(2) {
            Some(kernel) => kernels_benchmark(kernel, args.get(3)),
            None => Err(
                "usage: olap kernels <branching|branchless|bitmap|bitmap_avx2> [pct]".to_string(),
            ),
        },
        "pax" => match args.get(2) {
            Some(columns) => pax_only(&pax_path, schema.columns.len(), columns, args.get(3)),
            None => Err("usage: olap pax 8,9 [runs]".to_string()),
        },
        other => Err(format!("unknown command: {other}")),
    };
    if let Err(e) = result {
        println!("error: {e}");
    }
}

// `olap load [table]`: finds the table's schema and files, then loads it.
fn load_table(catalog: &Catalog, table: Option<&String>) -> Result<(), String> {
    let table = table.map(String::as_str).unwrap_or("lineitem");
    let schema = catalog
        .get(table)
        .ok_or_else(|| format!("unknown table: {table}"))?;
    let csv_path = format!("{}/{table}.csv", data_dir());
    let pax_path = format!("{}/{table}.pax", data_dir());
    load(&csv_path, &pax_path, schema)
}

// customer JOIN orders ON c_custkey = o_custkey, counting the joined rows.
fn join_demo() -> Result<(), String> {
    let customer = PaxFile::open(&format!("{}/customer.pax", data_dir()))?;
    let orders = PaxFile::open(&format!("{}/orders.pax", data_dir()))?;
    let build = Scan::new(Box::new(customer), vec![0], Vec::new()); // c_custkey
    let probe = Scan::new(Box::new(orders), vec![1, 0], Vec::new()); // o_custkey, o_orderkey

    let start = Instant::now();
    let mut join = HashJoin::new(Box::new(build), 0, Box::new(probe), 0);
    let mut rows = 0;
    while let Some(chunk) = join.next()? {
        rows += chunk.active_count;
    }
    println!("{rows} rows in {:?}", start.elapsed());
    Ok(())
}

// A scan of the named columns of a table, plus their types (registry.call needs them).
// Position in `columns` = position in the scan's chunks.
fn scan_table(
    catalog: &Catalog,
    table: &str,
    columns: &[&str],
) -> Result<(Scan, Vec<DataType>), String> {
    let schema = catalog
        .get(table)
        .ok_or_else(|| format!("unknown table: {table}"))?;
    let mut positions = Vec::new();
    let mut types = Vec::new();
    for name in columns {
        let position = schema
            .columns
            .iter()
            .position(|c| c.name == *name)
            .ok_or_else(|| format!("no column {name} in {table}"))?;
        positions.push(position);
        types.push(schema.columns[position].ty);
    }
    let file = PaxFile::open(&format!("{}/{table}.pax", data_dir()))?;
    Ok((Scan::new(Box::new(file), positions, Vec::new()), types))
}

// Q3's first join: BUILDING customers (build) with orders before 1995-03-15 (probe).
fn q3_customer_orders(catalog: &Catalog, registry: &Registry) -> Result<HashJoin, String> {
    let (scan, types) = scan_table(catalog, "customer", &["c_custkey", "c_mktsegment"])?;
    let building = Expr::Literal(Scalar::String("BUILDING".to_string()));
    let predicate = registry.call("like", vec![Expr::Column(1), building], &types)?;
    let customer = Filter::new(Box::new(scan), predicate);

    let (scan, types) = scan_table(
        catalog,
        "orders",
        &["o_custkey", "o_orderkey", "o_orderdate", "o_shippriority"],
    )?;
    let date = Expr::Literal(Scalar::Date(parse_date("1995-03-15")));
    let predicate = registry.call("lt", vec![Expr::Column(2), date], &types)?;
    let orders = Filter::new(Box::new(scan), predicate);

    // ON c_custkey = o_custkey: column 0 on both sides.
    Ok(HashJoin::new(Box::new(customer), 0, Box::new(orders), 0))
}

// SELECT l_orderkey, sum(l_extendedprice * (1 - l_discount)), o_orderdate, o_shippriority
// Output: 0 l_orderkey, 1 o_orderdate, 2 o_shippriority, 3 revenue
fn q3_plan(catalog: &Catalog, registry: &Registry) -> Result<HashAggregate, String> {
    let customer_orders = q3_customer_orders(catalog, registry)?;

    let (scan, types) = scan_table(
        catalog,
        "lineitem",
        &["l_orderkey", "l_extendedprice", "l_discount", "l_shipdate"],
    )?;
    let date = Expr::Literal(Scalar::Date(parse_date("1995-03-15")));
    let predicate = registry.call("gt", vec![Expr::Column(3), date], &types)?;
    let lineitem = Filter::new(Box::new(scan), predicate);

    // ON o_orderkey = l_orderkey. Output:
    // 0 l_orderkey, 1 l_extendedprice, 2 l_discount, 3 l_shipdate,
    // 4 o_custkey, 5 o_orderkey, 6 o_orderdate, 7 o_shippriority, 8 c_custkey, 9 c_mktsegment
    let join = HashJoin::new(Box::new(customer_orders), 1, Box::new(lineitem), 0);

    // `types` covers columns 0 to 3 of the join, which is all revenue uses.
    let one = Expr::Literal(Scalar::F64(1.0));
    let one_minus_discount = registry.call("subtract", vec![one, Expr::Column(2)], &types)?;
    let revenue = registry.call(
        "multiply",
        vec![Expr::Column(1), one_minus_discount],
        &types,
    )?;
    let exprs = vec![Expr::Column(0), Expr::Column(6), Expr::Column(7), revenue];
    let project = Project::new(Box::new(join), exprs);

    // GROUP BY l_orderkey, o_orderdate, o_shippriority
    Ok(HashAggregate::new(
        Box::new(project),
        vec![0, 1, 2],
        vec![AggFunc::Sum(3)],
    ))
}

// Runs Q3 and prints its 10 rows. There is no Sort operator yet, so it sorts here.
fn q3(catalog: &Catalog, registry: &Registry) -> Result<(), String> {
    let start = Instant::now();
    let mut plan = q3_plan(catalog, registry)?;
    let mut rows: Vec<(f64, i32, String)> = Vec::new(); // revenue, o_orderdate, printed line
    while let Some(chunk) = plan.next()? {
        let columns: Vec<_> = chunk.columns.iter().map(|c| c.to_flat()).collect();
        let (VectorData::Date(dates), VectorData::Float64(revenues)) =
            (&columns[1].data, &columns[3].data)
        else {
            return Err("q3: expected a Date and a Float64 column".to_string());
        };
        for row in 0..chunk.active_count {
            let line = format!(
                "{} | {:.4} | {} | {}",
                columns[0].data.format(row),
                revenues[row],
                columns[1].data.format(row),
                columns[2].data.format(row),
            );
            rows.push((revenues[row], dates[row], line));
        }
    }
    // ORDER BY revenue DESC, o_orderdate
    rows.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let elapsed = start.elapsed();

    println!("l_orderkey | revenue | o_orderdate | o_shippriority");
    for (_, _, line) in rows.iter().take(10) {
        println!("{line}");
    }
    println!("{} groups in {:.3}s", rows.len(), elapsed.as_secs_f64());
    Ok(())
}

// CSV -> PAX: load a table, write it with our own writer, compare sizes.
fn load(csv_path: &str, pax_path: &str, schema: &TableSchema) -> Result<(), String> {
    let start = Instant::now();
    // load_csv gives values only; CSV has no NULLs, so every bitmap is all-valid.
    let columns: Vec<Vector> = load_csv(csv_path, schema)
        .into_iter()
        .map(|data| {
            let validity = Bitmap::all_valid(data.len());
            Vector { data, validity }
        })
        .collect();
    println!(
        "load csv:  {:?} ({} rows)",
        start.elapsed(),
        columns[0].data.len()
    );

    let start = Instant::now();
    pax::write(pax_path, schema, &columns).map_err(|e| format!("write failed: {e}"))?;
    println!("write pax: {:?}", start.elapsed());

    let parquet_path = csv_path.replace(".csv", ".parquet");
    for path in [csv_path, parquet_path.as_str(), pax_path] {
        let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        println!("{path}: {:.1} MB", bytes as f64 / 1e6);
    }
    Ok(())
}

// Times scanning the same columns from CSV and PAX, from disk. Correctness of the data is
// checked by tests (pax.rs scan_projects_columns); here only the row counts must agree.
// CSV has to be parsed on every query, so its time includes load_csv; PAX includes open.
fn scan_benchmarks(csv_path: &str, pax_path: &str, schema: &TableSchema) -> Result<(), String> {
    let pax_file = PaxFile::open(pax_path)?;
    let rows = total_rows(&pax_file);
    let csv_bytes = fs::metadata(csv_path).map(|m| m.len()).unwrap_or(0);
    let all: Vec<usize> = (0..schema.columns.len()).collect();

    for (label, scan_columns) in [
        ("Q6 columns", &Q6_COLUMNS.to_vec()),
        ("fixed only", &vec![7, 10, 11, 12]),
        ("varchar only", &vec![8, 9, 13]),
        ("all columns", &all),
    ] {
        let pax_bytes = pax_file.columns_bytes(scan_columns);

        let csv = bench::measure(&format!("csv {label}"), 3, rows, csv_bytes, || {
            let source = CsvTable::load(csv_path, schema);
            drain(Scan::new(
                Box::new(source),
                scan_columns.clone(),
                Vec::new(),
            ))
            .unwrap()
        });
        let pax = bench::measure(&format!("pax {label}"), 10, rows, pax_bytes, || {
            let source = PaxFile::open(pax_path).unwrap();
            drain(Scan::new(
                Box::new(source),
                scan_columns.clone(),
                Vec::new(),
            ))
            .unwrap()
        });
        assert_eq!(
            csv, pax,
            "{label}: CSV and PAX scanned different row counts"
        );
    }
    Ok(())
}

// Getting a feel of skipped groups for filter push down.
fn pushdown_demo(pax_path: &str) -> Result<(), String> {
    let filter = vec![ColumnRange {
        column: 0,
        low: Bound::Included(Scalar::I64(1)),
        high: Bound::Included(Scalar::I64(3)),
    }];
    let mut scan = Scan::new(Box::new(PaxFile::open(pax_path)?), vec![0], filter);
    let mut rows = 0;
    while let Some(chunk) = scan.next()? {
        rows += chunk.active_count;
    }
    println!(
        "pushdown l_orderkey 1..=3: {rows} rows read, {} groups skipped",
        scan.skipped_groups()
    );
    Ok(())
}

// TPC-H Q6 by hand: Scan -> Filter -> Project -> Sum. The numbers in `column` and
// Expr::Column are positions in Q6_COLUMNS, not table columns; Sum adds up Project's
// only output column.
fn q6_plan(pax_path: &str, schema: &TableSchema, registry: &Registry) -> Result<Sum, String> {
    let predicates = vec![
        ColumnRange {
            column: 0,
            low: Bound::Unbounded,
            high: Bound::Excluded(Scalar::F64(24.0)),
        },
        ColumnRange {
            column: 2,
            low: Bound::Included(Scalar::F64(0.05)),
            high: Bound::Included(Scalar::F64(0.07)),
        },
        ColumnRange {
            column: 3,
            low: Bound::Included(Scalar::Date(8766)),
            high: Bound::Excluded(Scalar::Date(9131)),
        },
    ];
    let scan = Scan::new(
        Box::new(PaxFile::open(pax_path)?),
        Q6_COLUMNS.to_vec(),
        Vec::new(),
    )
    .with_predicates(predicates);

    // Types of Project's input columns, in Q6_COLUMNS order, for registry.call.
    let types: Vec<DataType> = Q6_COLUMNS.iter().map(|&c| schema.columns[c].ty).collect();
    let exprs = vec![registry.call("multiply", vec![Expr::Column(1), Expr::Column(2)], &types)?];
    let project = Project::new(Box::new(scan), exprs);
    Ok(Sum::new(Box::new(project)))
}

// Times the whole Q6 plan `runs` times (default 20) and prints its answer. Like the PAX scan
// benchmarks, each run includes opening the file.
fn q6_benchmark(
    pax_path: &str,
    runs: Option<&String>,
    schema: &TableSchema,
    registry: &Registry,
) -> Result<(), String> {
    let runs = parse_runs(runs)?;
    let file = PaxFile::open(pax_path)?;
    let rows = total_rows(&file);
    let bytes = file.columns_bytes(&Q6_COLUMNS);

    let chunk = bench::measure("q6", runs, rows, bytes, || {
        q6_plan(pax_path, schema, registry)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
    });
    println!("Q6: {}", chunk.columns[0].to_flat().data.format(0));
    Ok(())
}

// TPC-H Q1 by hand: Scan -> Filter -> Project -> HashAggregate. Filter and Project use
// positions in Q1_COLUMNS; HashAggregate uses positions in Project's output. ORDER BY is
// left to the caller.
fn q1_plan(
    pax_path: &str,
    schema: &TableSchema,
    registry: &Registry,
    next_rg: Arc<AtomicUsize>,
) -> Result<HashAggregate, String> {
    let scan = Scan::new(
        Box::new(PaxFile::open(pax_path)?),
        Q1_COLUMNS.to_vec(),
        Vec::new(),
    )
    .with_morsels(next_rg);

    // Types of Project's input columns, in Q1_COLUMNS order, for registry.call.
    let types: Vec<DataType> = Q1_COLUMNS.iter().map(|&c| schema.columns[c].ty).collect();

    // WHERE l_shipdate <= date '1998-12-01' - interval '90' day
    let bound = registry.call(
        "subtract",
        vec![
            Expr::Literal(Scalar::Date(parse_date("1998-12-01"))),
            Expr::Literal(Scalar::I64(90)),
        ],
        &types,
    )?;
    let predicate = registry.call("le", vec![Expr::Column(6), bound], &types)?;
    let filter = Filter::new(Box::new(scan), predicate);

    // Project's outputs:
    // 0 l_returnflag, 1 l_linestatus, 2 l_quantity, 3 l_extendedprice, 4 l_discount,
    // 5 disc_price = l_extendedprice * (1 - l_discount),
    // 6 charge     = l_extendedprice * (1 - l_discount) * (1 + l_tax)
    let one_minus_discount = registry.call(
        "subtract",
        vec![Expr::Literal(Scalar::F64(1.0)), Expr::Column(2)],
        &types,
    )?;
    let disc_price = registry.call(
        "multiply",
        vec![Expr::Column(1), one_minus_discount],
        &types,
    )?;
    let one_plus_tax = registry.call(
        "add",
        vec![Expr::Literal(Scalar::F64(1.0)), Expr::Column(3)],
        &types,
    )?;
    let charge = registry.call("multiply", vec![disc_price.clone(), one_plus_tax], &types)?;
    let exprs: Vec<Expr> = vec![
        Expr::Column(4),
        Expr::Column(5),
        Expr::Column(0),
        Expr::Column(1),
        Expr::Column(2),
        disc_price,
        charge,
    ];
    let project = Project::new(Box::new(filter), exprs);

    // GROUP BY l_returnflag, l_linestatus
    let group_by: Vec<usize> = vec![0, 1];
    // In Q1's SELECT order: sum_qty, sum_base_price, sum_disc_price, sum_charge,
    // avg_qty, avg_price, avg_disc, count_order
    let aggs: Vec<AggFunc> = vec![
        AggFunc::Sum(2),
        AggFunc::Sum(3),
        AggFunc::Sum(5),
        AggFunc::Sum(6),
        AggFunc::Avg(2),
        AggFunc::Avg(3),
        AggFunc::Avg(4),
        AggFunc::Count,
    ];
    Ok(HashAggregate::new(Box::new(project), group_by, aggs))
}

// Runs Q1 once and prints its rows in ORDER BY l_returnflag, l_linestatus.
fn q1(pax_path: &str, schema: &TableSchema, registry: &Registry) -> Result<(), String> {
    let start = Instant::now();
    let mut plan = q1_plan(pax_path, schema, registry, Arc::new(AtomicUsize::new(0)))?;
    print_q1(&mut plan, start)
}
// Pulls every row out of a Q1 aggregate, sorts them and prints them with the time since `start`.
fn print_q1(plan: &mut HashAggregate, start: Instant) -> Result<(), String> {
    let mut lines = Vec::new();
    while let Some(chunk) = plan.next()? {
        // HashAggregate's chunks have no selection, so rows 0..active_count are all live.
        for row in 0..chunk.active_count {
            let cells: Vec<String> = chunk
                .columns
                .iter()
                .map(|c| {
                    let c = c.to_flat();
                    match c.validity.is_valid(row) {
                        true => c.data.format(row),
                        false => "NULL".to_string(),
                    }
                })
                .collect();
            lines.push(cells.join(" | "));
        }
    }
    // ORDER BY: both keys are one letter and start each line, so sorting the text sorts by them.
    lines.sort();
    let elapsed = start.elapsed();

    println!(
        "returnflag | linestatus | sum_qty | sum_base_price | sum_disc_price | sum_charge | avg_qty | avg_price | avg_disc | count_order"
    );
    for line in &lines {
        println!("{line}");
    }
    println!("{} rows in {:.3}s", lines.len(), elapsed.as_secs_f64());
    Ok(())
}
fn q1par(
    pax_path: &str,
    schema: &TableSchema,
    registry: &Registry,
    threads: Option<&String>,
) -> Result<(), String> {
    let threads: usize = match threads {
        Some(n) => n
            .parse()
            .map_err(|_| format!("threads must be a number, got {n}"))?,
        None => 1,
    };
    let start = Instant::now();
    let mut merged = q1_parallel(&pax_path, schema, &registry, threads)?;
    print_q1(&mut merged, start)
}

fn q1_parallel(
    pax_path: &str,
    schema: &TableSchema,
    registry: &Registry,
    threads: usize,
) -> Result<HashAggregate, String> {
    let next_rg = Arc::new(AtomicUsize::new(0));

    let partials: Vec<HashAggregate> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let next_rg = next_rg.clone(); // each worker gets its own pointer to the one counter
                s.spawn(move || -> Result<HashAggregate, String> {
                    let mut aggregate = q1_plan(pax_path, schema, registry, next_rg)?;
                    aggregate.build()?;
                    Ok(aggregate)
                })
            })
            .collect(); // start ALL workers before waiting on any
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Result<_, _>>()
    })?;

    // Pipeline 2, on this thread: fold every partial table into the first one, then print it.
    let mut partials = partials.into_iter();
    let mut merged = partials.next().ok_or("need at least 1 thread")?;
    for partial in partials {
        merged.merge(partial)?;
    }
    Ok(merged)
}

// Times Q1 on 1 to 28 threads (this CPU has 28). Speedup = 1-thread median / this median.
fn q1scale(pax_path: &str, schema: &TableSchema, registry: &Registry) -> Result<(), String> {
    println!("threads | median ms | speedup");
    let mut base = 0.0;
    for threads in 1..=28 {
        q1_parallel(pax_path, schema, registry, threads)?; // warm-up, not timed

        let mut times = Vec::new();
        for _ in 0..15 {
            let start = Instant::now();
            q1_parallel(pax_path, schema, registry, threads)?;
            times.push(start.elapsed());
        }
        times.sort();
        let median = times[times.len() / 2].as_secs_f64() * 1000.0;

        if threads == 1 {
            base = median;
        }
        println!("{threads} | {median:.1} | {:.2}x", base / median);
    }
    Ok(())
}

// SELECT * FROM lineitem LIMIT n, as a plan: Scan over every column -> Limit(n).
// Prints the rows only when n <= 20; always prints how many came out and how long it took.
// Scan(column) -> Filter(column LIKE pattern), then counts the rows that pass.
fn like_demo(
    pax_path: &str,
    schema: &TableSchema,
    registry: &Registry,
    column: &str,
    pattern: &str,
) -> Result<(), String> {
    let start = Instant::now();
    let c = schema
        .columns
        .iter()
        .position(|col| col.name == column)
        .ok_or_else(|| format!("no column {column} in lineitem"))?;
    let scan = Scan::new(Box::new(PaxFile::open(pax_path)?), vec![c], Vec::new());
    let predicate = registry.call(
        "like",
        vec![
            Expr::Column(0),
            Expr::Literal(Scalar::String(pattern.to_string())),
        ],
        &[schema.columns[c].ty],
    )?;
    let mut plan = Filter::new(Box::new(scan), predicate);
    let mut rows = 0;
    while let Some(chunk) = plan.next()? {
        rows += chunk.active_count;
    }
    println!(
        "{rows} rows where {column} LIKE '{pattern}' in {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

// Scan(l_shipdate) -> Project(extract_year) -> HashAggregate(group by year, count(*)).
fn years_demo(pax_path: &str, registry: &Registry) -> Result<(), String> {
    let start = Instant::now();
    let scan = Scan::new(Box::new(PaxFile::open(pax_path)?), vec![10], Vec::new());
    let year = registry.call("extract_year", vec![Expr::Column(0)], &[DataType::Date])?;
    let project = Project::new(Box::new(scan), vec![year]);
    let mut plan = HashAggregate::new(Box::new(project), vec![0], vec![AggFunc::Count]);
    let mut lines = Vec::new();
    while let Some(chunk) = plan.next()? {
        // HashAggregate's chunks have no selection, so rows 0..active_count are all live.
        let (year, count) = (chunk.columns[0].to_flat(), chunk.columns[1].to_flat());
        for row in 0..chunk.active_count {
            lines.push(format!(
                "{} | {}",
                year.data.format(row),
                count.data.format(row)
            ));
        }
    }
    lines.sort();
    println!("year | count");
    for line in &lines {
        println!("{line}");
    }
    println!(
        "{} rows in {:.3}s",
        lines.len(),
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn limit_demo(pax_path: &str, schema: &TableSchema, n: &str) -> Result<(), String> {
    let n: usize = n.parse().map_err(|_| format!("bad limit: {n}"))?;
    let start = Instant::now();

    // Every column, in table order, with no pushed filters.
    let scan = Scan::new(
        Box::new(PaxFile::open(pax_path)?),
        (0..schema.columns.len()).collect(),
        Vec::new(),
    );
    let mut plan = Limit::new(Box::new(scan), n);

    let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
    println!("{}", names.join(" | "));

    let mut rows = 0;
    while let Some(chunk) = plan.next()? {
        // Live rows: the selection's entries, or 0..active_count when there is none
        // (same as HashAggregate's build).
        let live: Vec<usize> = match &chunk.selection {
            Some(sel) => sel.iter().map(|&r| r as usize).collect(),
            None => (0..chunk.active_count).collect(),
        };
        if n <= 20 {
            for row in live {
                let cells: Vec<String> = chunk
                    .columns
                    .iter()
                    .map(|c| {
                        let c = c.to_flat();
                        match c.validity.is_valid(row) {
                            true => c.data.format(row),
                            false => "NULL".to_string(),
                        }
                    })
                    .collect();
                println!("{}", cells.join(" | "));
            }
        }
        rows += chunk.active_count;
    }
    println!("{rows} rows in {:.3}s", start.elapsed().as_secs_f64());
    Ok(())
}

// Times one select_lt kernel on one row group of random values in 0..100, so bound = pct
// keeps about pct% of the rows. No file is read: this measures the kernel alone.
fn kernels_benchmark(name: &str, pct: Option<&String>) -> Result<(), String> {
    let pcts: Vec<i32> = match pct {
        Some(p) => vec![
            p.parse()
                .map_err(|_| format!("pct must be a number, got {p}"))?,
        ],
        None => vec![1, 5, 10, 25, 50, 75, 90, 95, 99],
    };
    let n = 65_536; // one row group: what apply_range sees, and every index fits in a u16
    let values = bench::random_values(n, 42);

    // The bitmap kernels write Vec<u64> words, not Vec<u16> indices, so they have their own loop.
    if name == "bitmap" || name == "bitmap_avx2" {
        let avx2 = name == "bitmap_avx2";
        if avx2 && !is_x86_feature_detected!("avx2") {
            return Err("this CPU has no AVX2".to_string());
        }
        let mut words = Vec::with_capacity(n / 64);
        for pct in pcts {
            bench::measure(&format!("{name} {pct}%"), 2000, n, (n * 4) as u64, || {
                words.clear();
                if avx2 {
                    // SAFETY: AVX2 support was checked above.
                    unsafe { select_lt_bitmap_avx2(&values, pct, &mut words) }
                } else {
                    select_lt_bitmap(&values, pct, &mut words);
                }
                black_box(&words); // counts as a read, so the compiler can't delete the work
            });
            // Counted after timing: words still holds the last run's bitmap.
            let kept: u32 = words.iter().map(|w| w.count_ones()).sum();
            println!("  kept {:.1}% of rows", kept as f64 * 100.0 / n as f64);
        }
        return Ok(());
    }

    // A function pointer: either kernel fits, since both have this signature.
    let kernel: fn(&[i32], i32, &mut Vec<u16>) = match name {
        "branching" => select_lt_branching,
        "branchless" => select_lt_branchless,
        other => return Err(format!("unknown kernel {other}")),
    };
    let mut out = Vec::with_capacity(n); // reused, so runs time the kernel and not malloc
    for pct in pcts {
        // 2000 runs: each pct runs for 50+ ms, long enough for a steady clock speed
        let kept = bench::measure(&format!("{name} {pct}%"), 2000, n, (n * 4) as u64, || {
            out.clear(); // keeps the capacity
            kernel(&values, pct, &mut out);
            out.len()
        });
        println!("  kept {:.1}% of rows", kept as f64 * 100.0 / n as f64);
    }
    Ok(())
}

fn total_rows(file: &PaxFile) -> usize {
    (0..file.num_row_groups())
        .map(|g| file.row_group_num_rows(g))
        .sum()
}

fn parse_runs(runs: Option<&String>) -> Result<usize, String> {
    match runs {
        Some(r) => r.parse().map_err(|_| format!("bad runs: {r}")),
        None => Ok(20),
    }
}

// Scans `columns` (e.g. "8,9") of the PAX file `runs` times (default 20) and prints the timing.
// Run `olap` without arguments first, so the PAX file exists.
fn pax_only(
    path: &str,
    num_columns: usize,
    columns: &str,
    runs: Option<&String>,
) -> Result<(), String> {
    let columns: Vec<usize> = columns
        .split(',')
        .map(|c| c.trim().parse().map_err(|_| format!("bad column: {c}")))
        .collect::<Result<_, _>>()?;
    let runs = parse_runs(runs)?;
    if let Some(c) = columns.iter().find(|&&c| c >= num_columns) {
        return Err(format!(
            "column {c} out of range: the table has {num_columns}"
        ));
    }

    let file = PaxFile::open(path)?;
    let rows = total_rows(&file);
    let bytes = file.columns_bytes(&columns);

    let scanned = bench::measure(&format!("pax {columns:?}"), runs, rows, bytes, || {
        let source = PaxFile::open(path).unwrap();
        drain(Scan::new(Box::new(source), columns.clone(), Vec::new())).unwrap()
    });
    println!(
        "  {scanned} rows, {:.1} MB scanned per run",
        bytes as f64 / 1e6
    );
    Ok(())
}

// Pulls every chunk out of a Scan and returns the row count. black_box stops the compiler
// from skipping work whose result is unused.
fn drain(mut scan: Scan) -> Result<usize, String> {
    let mut rows = 0;
    // FREE: each chunk is dropped at the end of the loop body: its Vecs (Varchar: two buffers
    // per column, offsets and bytes).
    while let Some(chunk) = scan.next()? {
        rows += black_box(&chunk).active_count;
    }
    Ok(rows)
}

/// Runs `SELECT * FROM <table> [LIMIT n]` and prints the result.
fn run(
    sql: &str,
    catalog: &Catalog,
    tables: &mut HashMap<String, Vec<VectorData>>,
) -> Result<(), String> {
    let (table_name, limit) = parse_select(sql)?;
    let schema = catalog
        .get(&table_name)
        .ok_or(format!("table not found: {table_name}"))?;

    let columns = tables
        .entry(table_name.clone())
        .or_insert_with(|| load_csv(&format!("{}/{table_name}.csv", data_dir()), schema));

    let num_rows = columns[0].len();
    let limit = limit.unwrap_or(num_rows).min(num_rows);

    let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
    println!("{}", names.join(" | "));
    for row in 0..limit {
        let values: Vec<String> = columns.iter().map(|c| c.format(row)).collect();
        println!("{}", values.join(" | "));
    }
    println!("({limit} rows)");
    Ok(())
}

/// Extracts the table name and optional LIMIT from `SELECT * FROM <table> [LIMIT n]`.
fn parse_select(sql: &str) -> Result<(String, Option<usize>), String> {
    let statements = Parser::parse_sql(&GenericDialect {}, sql).map_err(|e| e.to_string())?;

    let [Statement::Query(query)] = statements.as_slice() else {
        return Err("expected a single SELECT statement".into());
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err("expected a SELECT".into());
    };
    let [SelectItem::Wildcard(_)] = select.projection.as_slice() else {
        return Err("only SELECT * is supported".into());
    };
    let [from] = select.from.as_slice() else {
        return Err("expected exactly one table in FROM".into());
    };
    let TableFactor::Table { name, .. } = &from.relation else {
        return Err("expected a table name in FROM".into());
    };

    let limit = match &query.limit_clause {
        Some(LimitClause::LimitOffset {
            limit: Some(expr), ..
        }) => Some(
            expr.to_string()
                .parse()
                .map_err(|_| format!("bad LIMIT: {expr}"))?,
        ),
        _ => None,
    };

    Ok((name.to_string().to_lowercase(), limit))
}
