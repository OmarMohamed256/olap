use crate::{catalog::DataType, exec::registry::Kernel};
use std::sync::atomic::Ordering as AtomicOrdering;
use std::{
    borrow::Cow,
    cmp::{Ordering, min},
    collections::HashMap,
    ops::{Bound, RangeBounds},
    sync::{Arc, atomic::AtomicUsize},
};
pub const VECTOR_SIZE: usize = 2048;
// Validity of a Vector: bit i = 1 means value i is present, 0 means NULL.
#[derive(Clone, Debug, PartialEq)]
pub struct Bitmap {
    pub words: Vec<u64>, // one bit per row, 64 rows per word: 2048 rows → 32 words, 65,536 → 1024
}
impl Bitmap {
    // Words needed for `num_rows` bits. Shared by all_valid and the PAX decoder so they always agree.
    pub fn num_words(num_rows: usize) -> usize {
        (num_rows + 63) / 64 // round up: 100 rows still need 2 words
    }
    pub fn all_valid(num_rows: usize) -> Self {
        Bitmap {
            words: vec![u64::MAX; Bitmap::num_words(num_rows)],
        } // every bit = 1 → no NULLs
    }
    pub fn slice(&self, start: usize, count: usize) -> Bitmap {
        assert!(
            start % 64 == 0,
            "slice: start {start} is not a multiple of 64"
        );
        let first_word = start / 64;
        let num_words = Bitmap::num_words(count);
        assert!(
            first_word + num_words <= self.words.len(),
            "slice: {count} rows from row {start} but bitmap has only {} words",
            self.words.len()
        );

        // ALLOC: 32 words = 256 B per column per DataChunk; small
        let mut words = self.words[first_word..first_word + num_words].to_vec();
        // Padding bits past `count` are set to 1, like all_valid, so equal bitmaps
        // compare equal word for word and encode to the same bytes.
        if count & 63 > 0 {
            let mask: u64 = (1u64 << (count & 63)) - 1; // 1s on the real rows
            words[num_words - 1] |= !mask;
        }
        Bitmap { words }
    }
    pub fn is_valid(&self, i: usize) -> bool {
        // i / 64 --> i >> 6  (Shift right by 6 is identical to dividing by 2^6)
        // i % 64 --> i & 63  (Masking with 0b111111 isolates the remainder of division by 64)
        // Equivalent optimized hardware execution:
        // (self.words[i >> 6] >> (i & 63)) & 1 == 1
        (self.words[i / 64] >> (i % 64)) & 1 == 1
    }
    // NULLs among the first `num_rows` bits; padding bits past num_rows are ignored.
    pub fn null_count(&self, num_rows: usize) -> usize {
        self.null_count_range(0, num_rows)
    }
    // NULLs among rows start..start + num_rows. `start` must be a multiple of 64 so the
    // range begins on a word boundary (row groups always do: 65,536 = 1024 × 64).
    pub fn null_count_range(&self, start: usize, num_rows: usize) -> usize {
        assert!(
            start % 64 == 0,
            "null_count_range: start {start} is not a multiple of 64"
        );
        let first_word = start / 64;
        let mut num_words = Bitmap::num_words(num_rows);
        // More rows than bits is a caller bug: fail with a clear message, not an index error.
        assert!(
            first_word + num_words <= self.words.len(),
            "null_count: {num_rows} rows from row {start} but bitmap has only {} words",
            self.words.len()
        );
        let words = &self.words[first_word..first_word + num_words]; // just this range's words, no copy
        let mut total_valid = 0;

        // check if there is leftover rows
        if num_rows & 63 > 0 {
            num_words -= 1;
            let mask: u64 = (1u64 << (num_rows & 63)) - 1;
            total_valid += (words[num_words] & mask).count_ones();
        }
        for i in 0..num_words {
            total_valid += words[i].count_ones();
        }
        num_rows - total_valid as usize
    }
    pub fn set_null(&mut self, i: usize) {
        // COMPILER TRANSLATION:
        // i / 64 --> i >> 6
        // i % 64 --> i & 63
        //
        // Equivalent optimized hardware execution:
        // self.words[i >> 6] &= !(1 << (i & 63));
        self.words[i / 64] &= !(1 << (i % 64));
    }
    pub fn and(&self, other: &Bitmap) -> Bitmap {
        assert_eq!(self.words.len(), other.words.len());
        let words = self
            .words
            .iter()
            .zip(&other.words)
            .map(|(&a, &b)| a & b)
            .collect();

        Bitmap { words }
    }
}
// One value of a column, e.g. a zone map min/max or a filter bound.
// Variants mirror catalog::DataType one-to-one.
// No PartialOrd derive: it would order by variant first, so I64(1000) < F64(0.5).
#[derive(Debug, PartialEq, Clone)]
pub enum Scalar {
    I64(i64),
    F64(f64),
    Date(i32), // days since 1970-01-01, same as catalog::DataType::Date
    String(String),
    Bool(bool),
}

impl Scalar {
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Scalar::I64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Scalar::F64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_date(&self) -> Option<i32> {
        match self {
            Scalar::Date(v) => Some(*v),
            _ => None,
        }
    }
    // The catalog type of this value, like VectorData::data_type for a whole column.
    pub fn data_type(&self) -> DataType {
        match self {
            Scalar::I64(_) => DataType::Int64,
            Scalar::F64(_) => DataType::Float64,
            Scalar::Date(_) => DataType::Date,
            Scalar::String(_) => DataType::Varchar,
            Scalar::Bool(_) => DataType::Boolean,
        }
    }
    // None when the two can't be ordered: different types, or a NaN.
    pub fn compare(&self, other: &Scalar) -> Option<Ordering> {
        match (self, other) {
            (Scalar::I64(a), Scalar::I64(b)) => Some(a.cmp(b)),
            // f64 has NaN, which comes from things like
            // 0.0 / 0.0 or (-1.0).sqrt().
            // By the IEEE 754 standard, which every CPU follows,
            // NaN is not less than, equal to or greater than anything,
            // not even itself
            // So for floats, "which is bigger?" sometimes has no answer.
            // That's a partial order, and Rust expresses it with the trait PartialOrd.
            // Its method partial_cmp returns Option<Ordering>: Some(...) when there's an answer,
            // and None when NaN is involved.
            (Scalar::F64(a), Scalar::F64(b)) => a.partial_cmp(b),
            (Scalar::Date(a), Scalar::Date(b)) => Some(a.cmp(b)),
            (Scalar::String(a), Scalar::String(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnRange {
    pub column: usize,
    pub low: Bound<Scalar>,
    pub high: Bound<Scalar>,
}

// The values of one column, without validity (that lives in Vector.validity).
// NULL rows still take a slot so value i always belongs to row i.
#[derive(Debug, PartialEq, Clone)]
pub enum VectorData {
    Int64(Vec<i64>), // 8 bytes per value, packed
    Float64(Vec<f64>),
    Date(Vec<i32>), // days since 1970-01-01
    Varchar(StringVector),
    Boolean(Vec<bool>),
}
// mimic on disk strings
#[derive(Debug, PartialEq, Clone)]
pub struct StringVector {
    offsets: Vec<u32>, // n + 1 entries; value i = data[offsets[i]..offsets[i + 1]]
    data: String,      // all values back to back
}
impl StringVector {
    pub fn new() -> Self {
        StringVector {
            offsets: vec![0],
            data: String::new(),
        }
    }
    pub fn push(&mut self, value: &str) {
        self.data.push_str(value);
        let offset = u32::try_from(self.data.len()).expect("offset does not fit in u32");
        self.offsets.push(offset);
    }
    // for reading only
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }
    // for reading only
    pub fn data(&self) -> &str {
        &self.data
    }
    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }
    pub fn get(&self, i: usize) -> &str {
        let start = self.offsets[i] as usize;
        let end = self.offsets[i + 1] as usize;
        &self.data[start..end]
    }
    pub fn slice(&self, start: usize, count: usize) -> StringVector {
        assert!(
            start + count <= self.len(),
            "slice: start {start} and count {count} are out of index"
        );
        let first = self.offsets[start];
        let last = self.offsets[start + count];
        let data = (&self.data[first as usize..last as usize]).to_string();
        let offsets = self.offsets[start..=start + count]
            .iter()
            .map(|&o| o - first)
            .collect();

        StringVector { offsets, data }
    }

    // Builds from offsets and data read from a file, checking the layout rules once.
    // Takes ownership, so neither buffer is copied. data is already valid UTF-8 as a whole;
    // the boundary check catches an offset that cuts a character in half.
    pub fn from_parts(offsets: Vec<u32>, data: String) -> Result<StringVector, String> {
        let (Some(&first), Some(&last)) = (offsets.first(), offsets.last()) else {
            return Err("Corrupted data: string offsets are empty".to_string());
        };
        if first != 0 {
            return Err(format!(
                "Corrupted data: first string offset must be 0, got {first}"
            ));
        }
        for (i, pair) in offsets.windows(2).enumerate() {
            if pair[1] < pair[0] {
                return Err(format!(
                    "Corrupted data: string offset {} is smaller than the one before it",
                    i + 1
                ));
            }
        }
        if last as usize != data.len() {
            return Err(format!(
                "Corrupted data: last string offset is {last} but data has {} bytes",
                data.len()
            ));
        }
        for (i, &o) in offsets.iter().enumerate() {
            if !data.is_char_boundary(o as usize) {
                return Err(format!(
                    "Corrupted data: string offset {i} is not on a character boundary"
                ));
            }
        }
        Ok(StringVector { offsets, data })
    }
}

impl VectorData {
    pub fn new(ty: DataType) -> Self {
        match ty {
            DataType::Int64 => VectorData::Int64(Vec::new()),
            DataType::Float64 => VectorData::Float64(Vec::new()),
            DataType::Date => VectorData::Date(Vec::new()),
            DataType::Varchar => VectorData::Varchar(StringVector::new()),
            DataType::Boolean => VectorData::Boolean(Vec::new()),
        }
    }
    // The catalog type these values belong to; the reverse of `new`.
    pub fn data_type(&self) -> DataType {
        match self {
            VectorData::Int64(_) => DataType::Int64,
            VectorData::Float64(_) => DataType::Float64,
            VectorData::Date(_) => DataType::Date,
            VectorData::Varchar(_) => DataType::Varchar,
            VectorData::Boolean(_) => DataType::Boolean,
        }
    }
    pub fn len(&self) -> usize {
        match self {
            VectorData::Int64(v) => v.len(),
            VectorData::Float64(v) => v.len(),
            VectorData::Date(v) => v.len(),
            VectorData::Varchar(v) => v.len(),
            VectorData::Boolean(v) => v.len(),
        }
    }
    /// Copies rows start..start + count into a new VectorData; the source is left unchanged.
    /// Still &mut self from the per-String days; can become &self once Fix 5 is measured.
    pub fn take_range(&self, start: usize, count: usize) -> Self {
        let range = start..start + count;
        match self {
            // ALLOC: fixed width is copied, one memcpy per column per DataChunk; cheap, and the
            // rows left behind are simply never read.
            VectorData::Int64(v) => VectorData::Int64(v[range].to_vec()),
            VectorData::Float64(v) => VectorData::Float64(v[range].to_vec()),
            VectorData::Date(v) => VectorData::Date(v[range].to_vec()),
            // ALLOC: two buffers (offsets, bytes) per DataChunk, one memcpy each.
            VectorData::Varchar(v) => VectorData::Varchar(v.slice(start, count)),
            VectorData::Boolean(v) => VectorData::Boolean(v[range].to_vec()),
        }
    }
    pub fn format(&self, row: usize) -> String {
        match self {
            VectorData::Int64(v) => v[row].to_string(),
            VectorData::Float64(v) => v[row].to_string(),
            VectorData::Date(v) => format_date(v[row]),
            VectorData::Varchar(v) => v.get(row).to_string(),
            VectorData::Boolean(v) => v[row].to_string(),
        }
    }
}
// 9568 -> "1996-03-13"
fn format_date(days: i32) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}
/// 9568 -> (1996, 3, 13). From Howard Hinnant's
/// "chrono-Compatible Low-Level Date Algorithms".
pub fn civil_from_days(days: i32) -> (i32, i32, i32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}
// One column's values plus validity. In execution it holds up to VECTOR_SIZE (2048) rows;
// in storage, one Vector of num_rows rows is what a PAX column chunk encodes (see storage/pax.rs).
#[derive(Clone, Debug, PartialEq)]
pub struct Vector {
    pub data: VectorData, // values of one type
    pub validity: Bitmap, // one bit per value: which of those values are NULL
}
impl Vector {
    pub fn take_range(&self, start: usize, count: usize) -> Vector {
        Vector {
            data: self.data.take_range(start, count),
            validity: self.validity.slice(start, count),
        }
    }

    pub fn take_rows(&self, rows: &[u16]) -> Vector {
        let mut validity = Bitmap::all_valid(rows.len());
        match &self.data {
            VectorData::Float64(v) => {
                let mut taken = Vec::with_capacity(rows.len());

                for (out_idx, &r) in rows.iter().enumerate() {
                    let row_idx = r as usize;
                    taken.push(v[row_idx]);
                    if !self.validity.is_valid(row_idx) {
                        Bitmap::set_null(&mut validity, out_idx);
                    }
                }

                Vector {
                    data: VectorData::Float64(taken),
                    validity,
                }
            }
            VectorData::Date(v) => {
                let mut taken = Vec::with_capacity(rows.len());

                for (out_idx, &r) in rows.iter().enumerate() {
                    let row_idx = r as usize;
                    taken.push(v[row_idx]);
                    if !self.validity.is_valid(row_idx) {
                        Bitmap::set_null(&mut validity, out_idx);
                    }
                }

                Vector {
                    data: VectorData::Date(taken),
                    validity,
                }
            }
            VectorData::Int64(v) => {
                let mut taken = Vec::with_capacity(rows.len());

                for (out_idx, &r) in rows.iter().enumerate() {
                    let row_idx = r as usize;
                    taken.push(v[row_idx]);
                    if !self.validity.is_valid(row_idx) {
                        Bitmap::set_null(&mut validity, out_idx);
                    }
                }

                Vector {
                    data: VectorData::Int64(taken),
                    validity,
                }
            }
            VectorData::Varchar(v) => {
                let mut taken = StringVector::new();
                for (out_idx, &r) in rows.iter().enumerate() {
                    let row_idx = r as usize;
                    taken.push(v.get(r as usize));
                    if !self.validity.is_valid(row_idx) {
                        Bitmap::set_null(&mut validity, out_idx);
                    }
                }

                Vector {
                    data: VectorData::Varchar(taken),
                    validity,
                }
            }
            VectorData::Boolean(v) => {
                let mut taken = Vec::with_capacity(rows.len());

                for (out_idx, &r) in rows.iter().enumerate() {
                    let row_idx = r as usize;
                    taken.push(v[row_idx]);
                    if !self.validity.is_valid(row_idx) {
                        Bitmap::set_null(&mut validity, out_idx);
                    }
                }

                Vector {
                    data: VectorData::Boolean(taken),
                    validity,
                }
            }
        }
    }
}

// A batch of rows across several columns, the unit operators pass to each other.
// A PAX row group (65,536 rows) splits into 32 DataChunks.
pub struct DataChunk {
    pub columns: Vec<Datum>,
    pub active_count: usize, // number of active rows <= 2048
    pub selection: Option<Vec<u16>>,
}

pub trait Operator: Send {
    fn next(&mut self) -> Result<Option<DataChunk>, String>;
}

pub trait TableSource: Send {
    fn num_row_groups(&self) -> usize;
    fn row_group_num_rows(&self, rg: usize) -> usize;
    fn read_row_group(&self, rg: usize, columns: &[usize]) -> Result<Vec<Datum>, String>;
    // Could row group rg hold a row inside every range? true = must read it. The default
    // (no statistics, e.g. CSV) can never rule a group out.
    fn may_match(&self, _rg: usize, _pushed_filters: &[ColumnRange]) -> bool {
        true
    }
    fn read_rows(&self, rg: usize, column: usize, rows: &[u16]) -> Result<Vector, String> {
        Ok(self
            .read_row_group(rg, &[column])?
            .pop()
            .unwrap()
            .flatten()
            .take_rows(rows))
    }
}
pub struct Scan {
    source: Box<dyn TableSource>,
    columns: Vec<usize>, // which columns to read, e.g. vec![4, 6] for l_quantity, l_discount
    // Used only to skip row groups via the source's statistics; rows that fail can still be
    // returned, so a Filter above must check them.
    pushed_filters: Vec<ColumnRange>,
    current: Vec<Datum>, // the loaded row group: one Datum per entry of columns (up to 65,536 rows); empty before the first load
    next_rg: Arc<AtomicUsize>, // next rg to load
    position: usize,     // row in the loaded group to hand out next
    current_rows: usize, // how many rows the loaded group has
    skipped_groups: usize, // groups pushed_filters ruled out, never read

    predicates: Vec<ColumnRange>, // row-level filter; column = Scan position (like Filter)
    filter_positions: Vec<usize>, // which Scan positions the predicates read
    local_predicates: Vec<ColumnRange>, // the same predicates, renumbered for filter_vecs
    late_skipped: usize,          // groups where no row passed, so the rest was never read
}
impl Scan {
    pub fn new(
        source: Box<dyn TableSource>,
        columns: Vec<usize>,
        pushed_filters: Vec<ColumnRange>,
    ) -> Self {
        Scan {
            source,
            columns,
            pushed_filters,
            current: Vec::new(),
            next_rg: Arc::new(AtomicUsize::new(0)),
            position: 0,
            current_rows: 0,
            skipped_groups: 0,
            predicates: Vec::new(),
            filter_positions: Vec::new(),
            local_predicates: Vec::new(),
            late_skipped: 0,
        }
    }

    pub fn skipped_groups(&self) -> usize {
        self.skipped_groups
    }
    pub fn late_skipped(&self) -> usize {
        self.late_skipped
    }
    pub fn with_predicates(mut self, predicates: Vec<ColumnRange>) -> Self {
        self.filter_positions = predicates.iter().map(|p| p.column).collect::<Vec<usize>>();
        self.filter_positions.sort();
        self.filter_positions.dedup();
        for p in &predicates {
            let mut local = p.clone();
            local.column = self
                .filter_positions
                .iter()
                .position(|&f| f == p.column)
                .unwrap();
            self.local_predicates.push(local);
        }
        self.predicates = predicates;
        self
    }

    pub fn with_morsels(mut self, next_rg: Arc<AtomicUsize>) -> Self {
        self.next_rg = next_rg;
        self
    }
}
// Scan(Table) : Dataflow
// The Scan operator retrieves data vector-at-a-time from the table source
impl Operator for Scan {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        // Load the next row group until one has rows left (or none remain).

        while self.position == self.current_rows {
            let group = self.next_rg.fetch_add(1, AtomicOrdering::Relaxed);

            if group >= self.source.num_row_groups() {
                return Ok(None); // every group has been read
            }
            // A skipped group changes nothing but next_rg: position == current_rows still
            // holds, so the loop moves on instead of handing out the old group's rows again.
            let may_match = self.source.may_match(group, &self.pushed_filters);
            if may_match {
                if self.predicates.is_empty() {
                    self.current = self.source.read_row_group(group, &self.columns)?;
                    self.current_rows = self.source.row_group_num_rows(group); // same group as the read
                    // Vectors that don't match the source's own row count are a source bug: say so here,
                    // not later as a confusing take_range panic.
                    debug_assert!(
                        self.current.iter().all(|v| v.len() == self.current_rows),
                        "row group {} returned Vectors that don't have {} rows",
                        group,
                        self.current_rows
                    );
                    self.position = 0; // a new group starts at its first row
                } else {
                    let table_cols: Vec<usize> = self
                        .filter_positions
                        .iter()
                        .map(|&p| self.columns[p])
                        .collect();

                    let filter_vecs: Vec<Vector> = self
                        .source
                        .read_row_group(group, &table_cols)?
                        .into_iter()
                        .map(Datum::flatten)
                        .collect();
                    debug_assert!(self.source.row_group_num_rows(group) <= 65_536);

                    let mut sel = None;
                    apply_predicates(&filter_vecs, &self.local_predicates, &mut sel)?;
                    let rows = sel.unwrap_or_default();
                    if rows.is_empty() {
                        self.late_skipped += 1;
                        self.current.clear();
                        self.current_rows = 0;
                        self.position = 0;
                    } else {
                        let mut dense = Vec::with_capacity(self.columns.len());
                        for p in 0..self.columns.len() {
                            match self.filter_positions.iter().position(|&f| f == p) {
                                Some(i) => dense.push(filter_vecs[i].take_rows(&rows)),
                                None => {
                                    dense.push(self.source.read_rows(
                                        group,
                                        self.columns[p],
                                        &rows,
                                    )?);
                                }
                            }
                        }
                        self.current = dense.into_iter().map(Datum::Flat).collect();
                        self.current_rows = rows.len();
                        self.position = 0;
                    }
                }
            } else {
                self.skipped_groups += 1;
            }
        }
        // Hand out the next piece: up to VECTOR_SIZE rows from position.
        let count = std::cmp::min(VECTOR_SIZE, self.current_rows - self.position);
        // cuts each col into 2048 pieces and passes them up the operator tree
        let columns: Vec<Datum> = self
            .current
            .iter()
            .map(|col| col.take_range(self.position, count))
            .collect();

        self.position += count;
        Ok(Some(DataChunk {
            columns,
            active_count: count,
            selection: None,
        }))
    }
}

pub struct Sum {
    child_operator: Box<dyn Operator>,
    finished: bool,
}
impl Sum {
    pub fn new(child_operator: Box<dyn Operator>) -> Self {
        Sum {
            child_operator,
            finished: false,
        }
    }
}
impl Operator for Sum {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        if self.finished {
            return Ok(None);
        }
        let mut total = 0.0;
        let mut has_rows = false; // SUM over no rows is NULL, not 0
        while let Some(data) = self.child_operator.next()? {
            let input = data
                .columns
                .first()
                .ok_or_else(|| "sum input chunk has no columns".to_string())?
                .to_flat();
            match &input.data {
                VectorData::Float64(column) => {
                    let bitmap = &input.validity;
                    match &data.selection {
                        Some(s) => {
                            for &i in s {
                                let idx = i as usize;
                                if bitmap.is_valid(idx) {
                                    total += column[idx];
                                    has_rows = true;
                                }
                            }
                        }
                        None => {
                            for idx in 0..column.len() {
                                if bitmap.is_valid(idx) {
                                    total += column[idx];
                                    has_rows = true;
                                }
                            }
                        }
                    }
                }
                col_type => {
                    return Err(format!("cannot sum a {:?} column", col_type.data_type()));
                }
            }
        }
        self.finished = true;
        let mut validity = Bitmap::all_valid(1);
        if !has_rows {
            validity.set_null(0);
        }
        Ok(Some(DataChunk {
            columns: vec![Datum::Flat(Vector {
                data: VectorData::Float64(vec![total]),
                validity,
            })],
            active_count: 1,
            selection: None,
        }))
    }
}

pub struct Filter {
    child_operator: Box<dyn Operator>,
    predicate: Expr,
}
impl Filter {
    pub fn new(child_operator: Box<dyn Operator>, predicate: Expr) -> Self {
        Filter {
            child_operator,
            predicate,
        }
    }
}
impl Operator for Filter {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        while let Some(mut data) = self.child_operator.next()? {
            match self.predicate.eval(&data)? {
                Datum::Constant {
                    value: Scalar::Bool(true),
                    ..
                } => {}
                Datum::Constant {
                    value: Scalar::Bool(false),
                    ..
                } => continue,
                Datum::Flat(Vector {
                    data: VectorData::Boolean(keep),
                    validity,
                }) => {
                    let passes = |i: usize| validity.is_valid(i) && keep[i];
                    select(&mut data.selection, keep.len(), passes);
                }
                Datum::Dictionary(d) => {
                    let VectorData::Boolean(keep) = &d.values.data else {
                        return Err(format!(
                            "filter predicate must be Boolean, got {:?}",
                            d.values.data.data_type()
                        ));
                    };
                    let value_passes: Vec<bool> = (0..keep.len())
                        .map(|c| d.values.validity.is_valid(c) && keep[c])
                        .collect();
                    if !value_passes.contains(&true) {
                        continue; // drop the whole chunk, like the Constant false arm
                    }
                    let passes =
                        |i: usize| d.validity.is_valid(i) && value_passes[d.indices[i] as usize];
                    select(&mut data.selection, d.indices.len(), passes);
                }
                other => {
                    return Err(format!(
                        "filter predicate must be Boolean, got {:?}",
                        other.data_type()
                    ));
                }
            }
            if let Some(selection) = &data.selection {
                data.active_count = selection.len();
            }
            if data.active_count > 0 {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }
}

// Narrows `selection` to the rows where passes(row) is true.
fn select(selection: &mut Option<Vec<u16>>, num_rows: usize, passes: impl Fn(usize) -> bool) {
    match selection {
        None => {
            let mut s = Vec::with_capacity(num_rows);
            for i in 0..num_rows {
                if passes(i) {
                    s.push(i as u16);
                }
            }
            *selection = Some(s);
        }
        // An earlier operator already dropped rows: keep only those that pass.
        Some(s) => s.retain(|&i| passes(i as usize)),
    }
}
// A predicate's bounds as the column's own type, e.g. Bound<Scalar> -> Bound<i32> with
// Scalar::as_date, so apply_range compares plain values.
fn bounds_of<T>(
    predicate: &ColumnRange,
    value_of: fn(&Scalar) -> Option<T>,
) -> Result<(Bound<T>, Bound<T>), String> {
    let value = |s: &Scalar| {
        value_of(s).ok_or_else(|| format!("filter bound {s:?} does not match the column type"))
    };
    let typed = |bound: &Bound<Scalar>| match bound {
        Bound::Included(s) => value(s).map(Bound::Included),
        Bound::Excluded(s) => value(s).map(Bound::Excluded),
        Bound::Unbounded => Ok(Bound::Unbounded),
    };
    Ok((typed(&predicate.low)?, typed(&predicate.high)?))
}
fn apply_range<T: PartialOrd + Copy>(
    values: &[T],
    validity: &Bitmap,
    low: Bound<T>,
    high: Bound<T>,
    selection: &mut Option<Vec<u16>>,
) {
    let range = (low, high);
    match selection {
        None => {
            let mut s = Vec::with_capacity(values.len());
            for (idx, &value) in values.iter().enumerate() {
                if validity.is_valid(idx) && range.contains(&value) {
                    s.push(idx as u16);
                }
            }
            *selection = Some(s);
        }
        Some(s) => {
            s.retain(|&i| {
                let idx = i as usize;
                let value = values[idx];
                validity.is_valid(idx) && range.contains(&value)
            });
        }
    }
}
#[derive(Clone)]
pub struct Dictionary {
    pub indices: Vec<u16>,   // one code per row
    pub validity: Bitmap,    // per row, as on disk
    pub values: Arc<Vector>, // the distinct values, shared by a row group's 32 chunks
}
#[derive(Clone)]
pub enum Datum {
    Flat(Vector),
    Constant { value: Scalar, len: usize },
    Dictionary(Dictionary),
}
impl Datum {
    pub fn len(&self) -> usize {
        match self {
            Datum::Constant { len, .. } => *len,
            Datum::Flat(v) => v.data.len(),
            Datum::Dictionary(d) => d.indices.len(),
        }
    }
    pub fn data_type(&self) -> DataType {
        match self {
            Datum::Flat(v) => v.data.data_type(),
            Datum::Constant { value, .. } => value.data_type(),
            Datum::Dictionary(d) => d.values.data.data_type(),
        }
    }
    pub fn to_flat(&self) -> Cow<'_, Vector> {
        match self {
            Datum::Flat(v) => Cow::Borrowed(v),
            Datum::Constant { value, len } => Cow::Owned(match value {
                Scalar::Date(v) => Vector {
                    data: VectorData::Date(vec![*v; *len]),
                    validity: Bitmap::all_valid(*len),
                },
                Scalar::F64(v) => Vector {
                    data: VectorData::Float64(vec![*v; *len]),
                    validity: Bitmap::all_valid(*len),
                },
                Scalar::I64(v) => Vector {
                    data: VectorData::Int64(vec![*v; *len]),
                    validity: Bitmap::all_valid(*len),
                },
                Scalar::Bool(v) => Vector {
                    data: VectorData::Boolean(vec![*v; *len]),
                    validity: Bitmap::all_valid(*len),
                },
                Scalar::String(v) => {
                    let mut strings = StringVector::new(); // offsets = [0], data = ""
                    for _ in 0..*len {
                        strings.push(v); // data grows by v, offsets gets the new end
                    }
                    Vector {
                        data: VectorData::Varchar(strings),
                        validity: Bitmap::all_valid(*len),
                    }
                }
            }),
            Datum::Dictionary(Dictionary {
                indices,
                validity,
                values,
            }) => {
                let v = values.take_rows(indices);
                Cow::Owned(Vector {
                    data: v.data,
                    validity: Bitmap::and(&v.validity, validity),
                })
            }
        }
    }
    pub fn flatten(self) -> Vector {
        match self {
            Datum::Flat(v) => v,
            other => other.to_flat().into_owned(),
        }
    }
    pub fn take_range(&self, start: usize, count: usize) -> Datum {
        match self {
            Datum::Flat(v) => Datum::Flat(v.take_range(start, count)),
            Datum::Constant { value, .. } => Datum::Constant {
                value: value.clone(),
                len: count,
            },
            Datum::Dictionary(d) => Datum::Dictionary(Dictionary {
                indices: d.indices[start..start + count].to_vec(),
                validity: d.validity.slice(start, count),
                values: Arc::clone(&d.values),
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Expr {
    Column(usize), // pass a child column through unchanged
    Literal(Scalar),
    Call {
        kernel: Kernel,
        ret: DataType,
        args: Vec<Expr>,
    },
}
impl Expr {
    pub fn eval(&self, chunk: &DataChunk) -> Result<Datum, String> {
        match self {
            Expr::Column(i) => {
                let column = chunk
                    .columns
                    .get(*i)
                    .ok_or_else(|| format!("project column {i} not in chunk"))?;
                Ok(column.clone())
            }
            Expr::Literal(c) => {
                let n = chunk.columns[0].len();
                Ok(Datum::Constant {
                    value: c.clone(),
                    len: n,
                })
            }
            Expr::Call { kernel, args, .. } => {
                let mut values = Vec::new();
                for a in args {
                    values.push(a.eval(chunk)?);
                }
                if let Some(peeled) = peel(*kernel, &values)? {
                    return Ok(peeled);
                }
                for v in values.iter_mut() {
                    if let Datum::Dictionary(_) = v {
                        *v = Datum::Flat(v.to_flat().into_owned());
                    }
                }
                kernel(values)
            }
        }
    }
    pub fn data_type(&self, input: &[DataType]) -> DataType {
        match self {
            Expr::Literal(v) => v.data_type(),
            Expr::Column(i) => input[*i],
            Expr::Call { ret, .. } => *ret,
        }
    }
}
fn peel(kernel: Kernel, args: &[Datum]) -> Result<Option<Datum>, String> {
    let mut dict: Option<&Dictionary> = None;
    for a in args {
        match a {
            Datum::Dictionary(d) => {
                if dict.is_some() {
                    return Ok(None);
                }
                dict = Some(d);
            }
            Datum::Constant { .. } => {}
            Datum::Flat(_) => return Ok(None),
        }
    }
    let Some(d) = dict else {
        return Ok(None);
    };
    if d.values.data.len() >= d.indices.len() {
        return Ok(None);
    }
    // only deterministic functions may be peeled and every function registered today is deterministic
    let n = d.values.data.len();
    let mut peeled_args = Vec::with_capacity(args.len());
    for a in args {
        peeled_args.push(match a {
            Datum::Dictionary(d) => Datum::Flat((*d.values).clone()),
            Datum::Constant { value, .. } => Datum::Constant {
                value: value.clone(),
                len: n,
            },
            Datum::Flat(_) => unreachable!("rule 1 returned for Flat arguments"),
        });
    }
    let out = kernel(peeled_args)?;
    Ok(Some(Datum::Dictionary(Dictionary {
        indices: d.indices.clone(),
        validity: d.validity.clone(),
        values: Arc::new(out.flatten()),
    })))
}
pub struct Project {
    child_operator: Box<dyn Operator>,
    exprs: Vec<Expr>, // one per output column, in output order
}
impl Project {
    pub fn new(child_operator: Box<dyn Operator>, exprs: Vec<Expr>) -> Self {
        Project {
            child_operator,
            exprs,
        }
    }
}
impl Operator for Project {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        // One output chunk per input chunk: Project never skips one, so no loop.
        let Some(mut data) = self.child_operator.next()? else {
            return Ok(None);
        };
        let mut cols: Vec<Datum> = Vec::with_capacity(self.exprs.len());
        for expr in &self.exprs {
            cols.push(expr.eval(&data)?);
        }
        data.columns = cols;
        Ok(Some(data))
    }
}

// One aggregate of a HashAggregate: what to compute. The usize is the input column's
// position in the child's chunks, like Expr::Multiply's left and right.
pub enum AggFunc {
    Sum(usize),
    Count, // count(*)
    Avg(usize),
}

// The per-group state of one AggFunc. Each Vec is indexed by group id.
// Sum keeps counts too: a group whose values are all NULL sums to NULL, not 0.
enum Accumulator {
    Sum {
        input: usize,
        sums: Vec<f64>,
        counts: Vec<i64>,
    },
    Count {
        counts: Vec<i64>,
    },
    Avg {
        input: usize,
        sums: Vec<f64>,
        counts: Vec<i64>,
    },
}
pub struct HashAggregate {
    // configuration, set in new()
    child_operator: Box<dyn Operator>,
    group_by: Vec<usize>, // key columns' positions in the child's chunks
    // state that must survive between next() calls
    groups: HashMap<Vec<u8>, usize>, // encoded key -> group id
    accs: Vec<Accumulator>,          // one per AggFunc, in output order
    group_keys: Vec<VectorData>, // one per group_by column, value g = group g's key; created from the first chunk, when the key types are known
    key_validity: Vec<Vec<bool>>, // one per group_by column, false = group g's key is NULL
    built: bool,                 // has the child been drained yet?
    emitted: usize,              // groups already returned
}
fn encode_key(columns: &[Cow<'_, Vector>], group_by: &[usize], row: usize, out: &mut Vec<u8>) {
    out.clear();
    for &c in group_by {
        let col = &columns[c];
        if !col.validity.is_valid(row) {
            out.push(0);
            continue; // a NULL slot still holds a placeholder value; skip it
        }
        out.push(1);
        match &col.data {
            VectorData::Int64(v) => out.extend_from_slice(&v[row].to_le_bytes()),
            VectorData::Float64(v) => out.extend_from_slice(&v[row].to_le_bytes()),
            VectorData::Date(v) => out.extend_from_slice(&v[row].to_le_bytes()),
            VectorData::Varchar(v) => {
                let s = v.get(row);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            VectorData::Boolean(v) => out.push(v[row] as u8),
        }
    }
}
// Appends src's value at row to the end of dst (one group's key value).
// A NULL row copies whatever placeholder its slot holds; key_validity marks it NULL.
pub fn push_value(dst: &mut VectorData, src: &VectorData, row: usize) -> Result<(), String> {
    match (dst, src) {
        (VectorData::Int64(d), VectorData::Int64(s)) => d.push(s[row]),
        (VectorData::Float64(d), VectorData::Float64(s)) => d.push(s[row]),
        (VectorData::Date(d), VectorData::Date(s)) => d.push(s[row]),
        (VectorData::Varchar(d), VectorData::Varchar(s)) => d.push(s.get(row)),
        (VectorData::Boolean(d), VectorData::Boolean(s)) => d.push(s[row]),
        (d, s) => {
            return Err(format!(
                "group key type changed from {:?} to {:?}",
                d.data_type(),
                s.data_type()
            ));
        }
    }
    Ok(())
}
impl HashAggregate {
    pub fn new(
        child_operator: Box<dyn Operator>,
        group_by: Vec<usize>,
        aggs: Vec<AggFunc>,
    ) -> Self {
        // Every accumulator starts with zero groups; next() grows them as groups appear.
        let accs = aggs
            .into_iter()
            .map(|agg| match agg {
                AggFunc::Sum(input) => Accumulator::Sum {
                    input,
                    sums: Vec::new(),
                    counts: Vec::new(),
                },
                AggFunc::Count => Accumulator::Count { counts: Vec::new() },
                AggFunc::Avg(input) => Accumulator::Avg {
                    input,
                    sums: Vec::new(),
                    counts: Vec::new(),
                },
            })
            .collect();
        let key_validity = vec![Vec::new(); group_by.len()]; // before group_by moves into the struct
        HashAggregate {
            child_operator,
            group_by,
            groups: HashMap::new(),
            accs,
            group_keys: Vec::new(),
            key_validity,
            built: false,
            emitted: 0,
        }
    }
    pub fn build(&mut self) -> Result<(), String> {
        let mut scratch: Vec<u8> = Vec::new();
        let mut group_ids: Vec<usize> = Vec::new();

        while let Some(chunk) = self.child_operator.next()? {
            scratch.clear();
            group_ids.clear();
            let cols: Vec<Cow<'_, Vector>> = chunk.columns.iter().map(|c| c.to_flat()).collect();

            if self.group_keys.is_empty() {
                for &c in &self.group_by {
                    // intialize an empty group keys with correct data types
                    // 0(INT)     [     ,          ] (not actually allocated)
                    // 1(VARCHAR) [     ,          ] (not actually allocated)
                    let column_data_type = cols[c].data.data_type();
                    self.group_keys.push(VectorData::new(column_data_type));
                }
            }
            let rows: Vec<usize> = match &chunk.selection {
                Some(s) => s.iter().map(|&i| i as usize).collect(),
                None => (0..chunk.active_count).collect(),
            };
            // pass A
            for &row in &rows {
                encode_key(&cols, &self.group_by, row, &mut scratch);
                let g = match self.groups.get(scratch.as_slice()) {
                    Some(&g) => g,
                    None => {
                        // miss: a new group
                        let g = self.groups.len();
                        self.groups.insert(scratch.clone(), g);
                        // i = position in group_by (indexes group_keys), col = chunk column
                        for (i, &col) in self.group_by.iter().enumerate() {
                            let vector = &cols[col];
                            push_value(&mut self.group_keys[i], &vector.data, row)?;
                            self.key_validity[i].push(vector.validity.is_valid(row));
                        }
                        g
                    }
                };
                group_ids.push(g);
            }
            let n = self.groups.len();
            for acc in &mut self.accs {
                match acc {
                    Accumulator::Sum { sums, counts, .. } => {
                        sums.resize(n, 0.0);
                        counts.resize(n, 0);
                    }
                    Accumulator::Avg { sums, counts, .. } => {
                        sums.resize(n, 0.0);
                        counts.resize(n, 0);
                    }
                    Accumulator::Count { counts } => {
                        counts.resize(n, 0);
                    }
                }
            }
            // pass B: one loop per aggregate. rows[k] and group_ids[k] are the same active row,
            // so zip hands out (chunk row, its group id) pairs.
            for acc in &mut self.accs {
                match acc {
                    // Sum and Avg keep the same state, so one arm serves both
                    Accumulator::Sum {
                        input,
                        sums,
                        counts,
                    }
                    | Accumulator::Avg {
                        input,
                        sums,
                        counts,
                    } => {
                        let column = &cols[*input];
                        let VectorData::Float64(values) = &column.data else {
                            return Err(format!(
                                "cannot sum a {:?} column",
                                column.data.data_type()
                            ));
                        };
                        for (&row, &g) in rows.iter().zip(&group_ids) {
                            if column.validity.is_valid(row) {
                                sums[g] += values[row];
                                counts[g] += 1;
                            }
                        }
                    }
                    // count(*) counts every active row, NULL or not
                    Accumulator::Count { counts } => {
                        for &g in &group_ids {
                            counts[g] += 1;
                        }
                    }
                }
            }
        }
        self.built = true;
        Ok(())
    }
    pub fn merge(&mut self, other: HashAggregate) -> Result<(), String> {
        if other.groups.is_empty() {
            return Ok(());
        }
        if self.group_keys.is_empty() {
            // then we can use other group keys directly
            for col in &other.group_keys {
                self.group_keys.push(VectorData::new(col.data_type()));
            }
        }

        let mut map = vec![0; other.groups.len()];
        // Pass A
        // keys is encoded byte and og is the id
        for (key, og) in other.groups {
            map[og] = match self.groups.get(&key) {
                Some(&g) => g,
                None => {
                    let g = self.groups.len();
                    self.groups.insert(key, g);

                    for i in 0..self.group_by.len() {
                        push_value(&mut self.group_keys[i], &other.group_keys[i], og)?;
                        self.key_validity[i].push(other.key_validity[i][og]);
                    }
                    g
                }
            }
        }

        let n = self.groups.len();
        for acc in &mut self.accs {
            match acc {
                Accumulator::Sum { sums, counts, .. } => {
                    sums.resize(n, 0.0);
                    counts.resize(n, 0);
                }
                Accumulator::Avg { sums, counts, .. } => {
                    sums.resize(n, 0.0);
                    counts.resize(n, 0);
                }
                Accumulator::Count { counts } => {
                    counts.resize(n, 0);
                }
            }
        }

        // Pass B
        for (acc, other_acc) in self.accs.iter_mut().zip(&other.accs) {
            match (acc, other_acc) {
                (
                    Accumulator::Sum { sums, counts, .. },
                    Accumulator::Sum {
                        sums: other_sums,
                        counts: other_counts,
                        ..
                    },
                ) => {
                    for og in 0..map.len() {
                        counts[map[og]] += other_counts[og];
                        sums[map[og]] += other_sums[og];
                    }
                }
                (
                    Accumulator::Avg { sums, counts, .. },
                    Accumulator::Avg {
                        sums: other_sums,
                        counts: other_counts,
                        ..
                    },
                ) => {
                    for og in 0..map.len() {
                        counts[map[og]] += other_counts[og];
                        sums[map[og]] += other_sums[og];
                    }
                }
                (
                    Accumulator::Count { counts },
                    Accumulator::Count {
                        counts: other_counts,
                    },
                ) => {
                    for og in 0..map.len() {
                        counts[map[og]] += other_counts[og];
                    }
                }
                _ => return Err("accumulators don't line up".to_string()),
            }
        }

        Ok(())
    }
    pub fn emit(&mut self) -> Result<Option<DataChunk>, String> {
        if self.emitted == self.groups.len() {
            return Ok(None);
        }
        let count = min(VECTOR_SIZE, self.groups.len() - self.emitted);
        let mut columns = Vec::with_capacity(self.group_by.len() + self.accs.len());
        for i in 0..self.group_by.len() {
            let data = self.group_keys[i].take_range(self.emitted, count);
            let mut validity = Bitmap::all_valid(count);
            for j in 0..count {
                if !self.key_validity[i][self.emitted + j] {
                    validity.set_null(j);
                }
            }
            columns.push(Vector { data, validity });
        }
        for acc in &self.accs {
            match acc {
                Accumulator::Sum { sums, counts, .. } => {
                    let data =
                        VectorData::Float64(sums[self.emitted..self.emitted + count].to_vec());
                    let mut validity = Bitmap::all_valid(count);
                    for j in 0..count {
                        if counts[self.emitted + j] == 0 {
                            validity.set_null(j);
                        }
                    }
                    columns.push(Vector { data, validity });
                }
                Accumulator::Count { counts } => {
                    let data =
                        VectorData::Int64(counts[self.emitted..self.emitted + count].to_vec());
                    let validity = Bitmap::all_valid(count); // never NULL: every group has a row
                    columns.push(Vector { data, validity });
                }
                Accumulator::Avg { sums, counts, .. } => {
                    let mut avgs = Vec::with_capacity(count);
                    let mut validity = Bitmap::all_valid(count);
                    for j in 0..count {
                        let g = self.emitted + j;
                        if counts[g] == 0 {
                            avgs.push(0.0); // placeholder; the slot is NULL, and 0 / 0 would be NaN
                            validity.set_null(j);
                        } else {
                            avgs.push(sums[g] / counts[g] as f64);
                        }
                    }
                    columns.push(Vector {
                        data: VectorData::Float64(avgs),
                        validity,
                    });
                }
            }
        }
        self.emitted += count;
        Ok(Some(DataChunk {
            columns: columns.into_iter().map(Datum::Flat).collect(),
            active_count: count,
            selection: None,
        }))
    }
}
impl Operator for HashAggregate {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        if !self.built {
            self.build()?; // drain the child: pass A + pass B on every chunk
        }
        self.emit() // the next 2048 groups, or Ok(None)
    }
}

pub struct Limit {
    child_operator: Box<dyn Operator>,
    limit: usize,
    returned: usize,
}
impl Limit {
    pub fn new(child_operator: Box<dyn Operator>, limit: usize) -> Self {
        Limit {
            child_operator,
            limit,
            returned: 0,
        }
    }
}
impl Operator for Limit {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        if self.returned == self.limit {
            return Ok(None);
        }
        let Some(mut chunk) = self.child_operator.next()? else {
            return Ok(None);
        };
        let remaining = self.limit - self.returned;
        if chunk.active_count <= remaining {
            self.returned += chunk.active_count;
            return Ok(Some(chunk));
        }
        //truncate
        match &mut chunk.selection {
            Some(sel) => sel.truncate(remaining),
            None => chunk.selection = Some((0..remaining as u16).collect()),
        }
        chunk.active_count = remaining;
        self.returned = self.limit;
        return Ok(Some(chunk));
    }
}

fn apply_predicates(
    columns: &[Vector],
    predicates: &[ColumnRange],
    selection: &mut Option<Vec<u16>>,
) -> Result<(), String> {
    for predicate in predicates {
        let col = &columns[predicate.column];
        match &col.data {
            VectorData::Int64(v) => {
                let (low, high) = bounds_of(predicate, Scalar::as_i64)?;
                apply_range(v, &col.validity, low, high, selection);
            }
            VectorData::Date(v) => {
                let (low, high) = bounds_of(predicate, Scalar::as_date)?;
                apply_range(v, &col.validity, low, high, selection);
            }
            VectorData::Float64(v) => {
                let (low, high) = bounds_of(predicate, Scalar::as_f64)?;
                apply_range(v, &col.validity, low, high, selection);
            }
            _ => todo!(),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::pax::PaxFile;

    // Two Scans share one counter, so together they read every row group exactly once.
    #[test]
    #[cfg_attr(
        not(has_data),
        ignore = "needs data/sf0.1/lineitem.pax: run scripts/gen_tpch.sh 0.1, then cargo run --release -- load"
    )]
    fn shared_counter_splits_row_groups() {
        let path = "data/sf0.1/lineitem.pax";
        let total: usize = {
            let file = PaxFile::open(path).unwrap();
            (0..file.num_row_groups())
                .map(|g| file.row_group_num_rows(g))
                .sum()
        };

        let counter = Arc::new(AtomicUsize::new(0));
        let mut a = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new())
            .with_morsels(counter.clone());
        let mut b = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new())
            .with_morsels(counter.clone());

        // Take turns until both are done.
        let (mut rows_a, mut rows_b) = (0, 0);
        let (mut a_done, mut b_done) = (false, false);
        while !a_done || !b_done {
            if !a_done {
                match a.next().unwrap() {
                    Some(chunk) => rows_a += chunk.active_count,
                    None => a_done = true,
                }
            }
            if !b_done {
                match b.next().unwrap() {
                    Some(chunk) => rows_b += chunk.active_count,
                    None => b_done = true,
                }
            }
        }

        assert_eq!(rows_a + rows_b, total);
        assert!(rows_a > 0);
        assert!(rows_b > 0);
    }

    // Scan::new gives each Scan its own counter, so two Scans without with_morsels
    // each read the whole file.
    #[test]
    #[cfg_attr(
        not(has_data),
        ignore = "needs data/sf0.1/lineitem.pax: run scripts/gen_tpch.sh 0.1, then cargo run --release -- load"
    )]
    fn private_counters_read_everything() {
        let path = "data/sf0.1/lineitem.pax";
        let mut a = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let mut b = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let (mut rows_a, mut rows_b) = (0, 0);
        while let Some(chunk) = a.next().unwrap() {
            rows_a += chunk.active_count;
        }
        while let Some(chunk) = b.next().unwrap() {
            rows_b += chunk.active_count;
        }
        assert_eq!(rows_a, rows_b);
        assert!(rows_a > 0);
    }

    // b has a NULL key that a never saw: it must become a's group 1 and stay NULL.
    #[test]
    #[cfg_attr(
        not(has_data),
        ignore = "needs data/sf0.1/lineitem.pax: run scripts/gen_tpch.sh 0.1, then cargo run --release -- load"
    )]
    fn merge_adds_a_new_null_key() {
        let path = "data/sf0.1/lineitem.pax";
        let scan = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let mut a = HashAggregate::new(Box::new(scan), vec![0], Vec::new());
        a.groups = HashMap::from([(vec![1, 9], 0)]);
        a.group_keys = vec![VectorData::Int64(vec![9])];
        a.key_validity = vec![vec![true]];
        a.accs = vec![Accumulator::Count { counts: vec![4] }];

        let scan = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let mut b = HashAggregate::new(Box::new(scan), vec![0], Vec::new());
        b.groups = HashMap::from([(vec![0], 0), (vec![1, 9], 1)]);
        b.group_keys = vec![VectorData::Int64(vec![0, 9])]; // 0 is the NULL's placeholder
        b.key_validity = vec![vec![false, true]];
        b.accs = vec![Accumulator::Count { counts: vec![7, 2] }];

        a.merge(b).unwrap();

        assert_eq!(a.group_keys, vec![VectorData::Int64(vec![9, 0])]);
        assert_eq!(a.key_validity, vec![vec![true, false]]);
        let Accumulator::Count { counts } = &a.accs[0] else {
            panic!()
        };
        assert_eq!(counts, &vec![6, 7]);
    }

    // A worker that got no row groups: merging into it copies b, and merging it changes nothing.
    #[test]
    #[cfg_attr(
        not(has_data),
        ignore = "needs data/sf0.1/lineitem.pax: run scripts/gen_tpch.sh 0.1, then cargo run --release -- load"
    )]
    fn merge_with_empty_tables() {
        let path = "data/sf0.1/lineitem.pax";
        let scan = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let mut a = HashAggregate::new(Box::new(scan), vec![0], vec![AggFunc::Count]);

        let scan = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let mut b = HashAggregate::new(Box::new(scan), vec![0], vec![AggFunc::Count]);
        b.groups = HashMap::from([(vec![1, 9], 0)]);
        b.group_keys = vec![VectorData::Int64(vec![9])];
        b.key_validity = vec![vec![true]];
        b.accs = vec![Accumulator::Count { counts: vec![4] }];

        let scan = Scan::new(Box::new(PaxFile::open(path).unwrap()), vec![0], Vec::new());
        let empty = HashAggregate::new(Box::new(scan), vec![0], vec![AggFunc::Count]);

        a.merge(b).unwrap();
        a.merge(empty).unwrap();

        assert_eq!(a.group_keys, vec![VectorData::Int64(vec![9])]);
        assert_eq!(a.key_validity, vec![vec![true]]);
        let Accumulator::Count { counts } = &a.accs[0] else {
            panic!()
        };
        assert_eq!(counts, &vec![4]);
    }
}
