use crate::exec::exec::{
    Bitmap, DataChunk, Datum, Operator, VECTOR_SIZE, Vector, VectorData, push_value,
};
use std::borrow::Cow;

const EMPTY: u32 = u32::MAX; // marks a free slot; a real key can be any i64
#[derive(Clone, Copy)]

struct Slot {
    key: i64,
    row: u32, // row number on the build side, or EMPTY
}

pub struct JoinTable {
    slots: Vec<Slot>, // length is a power of two
    shift: u32,       // 64 - log2(slots.len())
}

impl JoinTable {
    pub fn new(num_rows: usize) -> Self {
        let capacity = (num_rows * 2).next_power_of_two().max(2);
        JoinTable {
            slots: vec![Slot { key: 0, row: EMPTY }; capacity],
            shift: 64 - capacity.trailing_zeros(),
        }
    }

    // Multiply to mix the bits, then keep the top log2(capacity) bits.
    fn home(&self, key: i64) -> usize {
        ((key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> self.shift) as usize
    }

    pub fn insert(&mut self, key: i64, row: u32) {
        let mut i = self.home(key);
        while self.slots[i].row != EMPTY {
            i = (i + 1) & (self.slots.len() - 1);
        }
        self.slots[i] = Slot { key, row };
    }

    // Appends the build row of every match to `out`.
    pub fn probe(&self, key: i64, out: &mut Vec<u32>) {
        let mut i = self.home(key);
        while self.slots[i].row != EMPTY {
            if self.slots[i].key == key {
                out.push(self.slots[i].row);
            }
            i = (i + 1) & (self.slots.len() - 1);
        }
    }
}

pub struct HashJoin {
    build_child: Box<dyn Operator>,
    build_key: usize, // position of the key column in the build child's chunks
    table: JoinTable, // key -> build row number
    build_columns: Vec<VectorData>, // one per column, all build rows
    build_validity: Vec<Vec<bool>>, // one per column, false = NULL

    probe_child: Box<dyn Operator>,
    probe_key: usize,
    built: bool,

    probe_columns: Vec<Datum>, // columns of the current probe chunk
    probe_rows: Vec<u16>,      // its matches
    build_rows: Vec<u32>,
    emitted: usize, // how many matches were handed out
}

impl HashJoin {
    pub fn new(
        build_child: Box<dyn Operator>,
        build_key: usize,
        probe_child: Box<dyn Operator>,
        probe_key: usize,
    ) -> Self {
        HashJoin {
            build_child,
            build_key,
            build_columns: Vec::new(),
            build_validity: Vec::new(),
            table: JoinTable::new(0),
            probe_child,
            probe_key,
            built: false,
            probe_columns: Vec::new(),
            probe_rows: Vec::new(),
            build_rows: Vec::new(),
            emitted: 0,
        }
    }

    // Reads the build child to the end and keeps its selected rows.
    fn collect_build(&mut self) -> Result<(), String> {
        while let Some(chunk) = self.build_child.next()? {
            let cols: Vec<Cow<'_, Vector>> = chunk.columns.iter().map(|c| c.to_flat()).collect();
            // if first chunk
            if self.build_columns.is_empty() {
                for c in &cols {
                    // intialize an empty vector data with empty validity Vec per col.
                    let column_data_type = c.data.data_type();
                    self.build_columns.push(VectorData::new(column_data_type));
                    self.build_validity.push(Vec::new());
                }
            }
            let rows: Vec<usize> = match &chunk.selection {
                Some(s) => s.iter().map(|&i| i as usize).collect(),
                None => (0..chunk.active_count).collect(),
            };
            for (c, col) in cols.iter().enumerate() {
                for &row in &rows {
                    push_value(&mut self.build_columns[c], &col.data, row)?;
                    self.build_validity[c].push(col.validity.is_valid(row));
                }
            }
        }

        Ok(())
    }
    fn build(&mut self) -> Result<(), String> {
        self.collect_build()?;
        if self.build_columns.is_empty() {
            return Ok(());
        }
        // casting goes here
        let VectorData::Int64(keys) = &self.build_columns[self.build_key] else {
            return Err("join key must be Int64".to_string());
        };
        self.table = JoinTable::new(keys.len());
        for (row, &key) in keys.iter().enumerate() {
            if !self.build_validity[self.build_key][row] {
                continue;
            }
            self.table.insert(key, row as u32);
        }
        Ok(())
    }

    fn find_matches(&self, chunk: &DataChunk) -> Result<(Vec<u16>, Vec<u32>), String> {
        let mut probe_rows: Vec<u16> = Vec::new();
        let mut build_rows: Vec<u32> = Vec::new();
        let col = chunk.columns[self.probe_key].to_flat();

        let VectorData::Int64(keys) = &col.data else {
            return Err("probe key should be Int64".to_string());
        };
        let rows: Vec<usize> = match &chunk.selection {
            Some(s) => s.iter().map(|&i| i as usize).collect(),
            None => (0..chunk.active_count).collect(),
        };

        for row in rows {
            if !col.validity.is_valid(row) {
                continue;
            }
            self.table.probe(keys[row], &mut build_rows);
            probe_rows.resize(build_rows.len(), row as u16);
        }
        Ok((probe_rows, build_rows))
    }

    fn take_build(&self, c: usize, rows: &[u32]) -> Result<Vector, String> {
        let mut data = VectorData::new(self.build_columns[c].data_type());
        let mut validity = Bitmap::all_valid(rows.len());

        for (i, &row) in rows.iter().enumerate() {
            push_value(&mut data, &self.build_columns[c], row as usize)?;
            if !self.build_validity[c][row as usize] {
                validity.set_null(i);
            }
        }
        Ok(Vector { data, validity })
    }

    fn emit(&mut self) -> Result<Option<DataChunk>, String> {
        let count = std::cmp::min(VECTOR_SIZE, self.probe_rows.len() - self.emitted);
        let end = self.emitted + count;
        let probe_rows = &self.probe_rows[self.emitted..end];
        let build_rows = &self.build_rows[self.emitted..end];

        let mut columns: Vec<Datum> = Vec::new();
        for col in &self.probe_columns {
            columns.push(Datum::Flat(col.to_flat().take_rows(probe_rows)));
        }
        for c in 0..self.build_columns.len() {
            columns.push(Datum::Flat(self.take_build(c, &build_rows)?));
        }
        self.emitted = end;
        return Ok(Some(DataChunk {
            columns,
            active_count: count,
            selection: None,
        }));
    }
}

impl Operator for HashJoin {
    fn next(&mut self) -> Result<Option<DataChunk>, String> {
        if !self.built {
            self.build()?;
            self.built = true;
        }
        while self.emitted == self.probe_rows.len() {
            if let Some(chunk) = self.probe_child.next()? {
                (self.probe_rows, self.build_rows) = self.find_matches(&chunk)?;
                self.probe_columns = chunk.columns;
                self.emitted = 0;
            } else {
                return Ok(None);
            }
        }
        self.emit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_walks_to_next_slot() {
        let mut t = JoinTable::new(3); // 3 rows -> 8 slots
        t.insert(3, 0); // Ana: home 6
        t.insert(1, 1); // Ben: home 4
        t.insert(9, 2); // Cem: home 4 is taken -> 5
        assert_eq!(t.slots[6].row, 0);
        assert_eq!(t.slots[4].row, 1);
        assert_eq!(t.slots[5].row, 2);
        assert_eq!(t.slots[7].row, EMPTY);
    }

    #[test]
    fn probe_finds_all_matches() {
        let mut t = JoinTable::new(4); // 8 slots
        t.insert(3, 0); // Ana
        t.insert(1, 1); // Ben
        t.insert(9, 2); // Cem
        t.insert(3, 3); // a second row with key 3

        let mut out = Vec::new();
        t.probe(9, &mut out); // walks past key 1 first
        assert_eq!(out, vec![2]);

        out.clear();
        t.probe(3, &mut out); // two matches
        assert_eq!(out, vec![0, 3]);

        out.clear();
        t.probe(4, &mut out); // not in the table
        assert!(out.is_empty());
    }
    use crate::exec::exec::{Bitmap, DataChunk, Datum, Vector};

    // A fake child operator that hands out prepared chunks, last one first.
    struct Chunks(Vec<DataChunk>);
    impl Operator for Chunks {
        fn next(&mut self) -> Result<Option<DataChunk>, String> {
            Ok(self.0.pop())
        }
    }

    // A chunk with one Int64 column.
    fn int_chunk(values: Vec<i64>, selection: Option<Vec<u16>>) -> DataChunk {
        let n = values.len();
        DataChunk {
            columns: vec![Datum::Flat(Vector {
                data: VectorData::Int64(values),
                validity: Bitmap::all_valid(n),
            })],
            active_count: selection.as_ref().map_or(n, |s| s.len()),
            selection,
        }
    }

    #[test]
    fn collect_build_keeps_selected_rows() {
        let first = int_chunk(vec![3, 7, 1], Some(vec![0, 2])); // key 7 is dropped
        let second = int_chunk(vec![9], None);
        let mut join = HashJoin::new(
            Box::new(Chunks(vec![second, first])),
            0,
            Box::new(Chunks(vec![])),
            0,
        );
        join.collect_build().unwrap();
        assert_eq!(join.build_columns, vec![VectorData::Int64(vec![3, 1, 9])]);
        assert_eq!(join.build_validity, vec![vec![true, true, true]]);
    }
    #[test]
    fn build_inserts_every_key() {
        let first = int_chunk(vec![3, 7, 1], Some(vec![0, 2])); // key 7 is dropped
        let second = int_chunk(vec![9], None);
        let mut join = HashJoin::new(
            Box::new(Chunks(vec![second, first])),
            0,
            Box::new(Chunks(vec![])),
            0,
        );
        join.build().unwrap();

        let mut out = Vec::new();
        join.table.probe(9, &mut out);
        assert_eq!(out, vec![2]); // from chunk 2, but build row 2

        out.clear();
        join.table.probe(7, &mut out); // dropped by the filter
        assert!(out.is_empty());
    }
    #[test]
    fn find_matches_pairs_rows() {
        let build = int_chunk(vec![3, 1, 9, 3], None);
        let mut join = HashJoin::new(
            Box::new(Chunks(vec![build])),
            0,
            Box::new(Chunks(vec![])),
            0,
        );
        join.build().unwrap();

        let orders = int_chunk(vec![3, 9, 3, 4], Some(vec![0, 1, 3])); // row 2 is dropped
        let (probe_rows, build_rows) = join.find_matches(&orders).unwrap();
        assert_eq!(probe_rows, vec![0, 0, 1]);
        assert_eq!(build_rows, vec![0, 3, 2]);
    }

    #[test]
    fn take_build_gathers_rows() {
        let build = int_chunk(vec![3, 1, 9, 5], None);
        let mut join = HashJoin::new(
            Box::new(Chunks(vec![build])),
            0,
            Box::new(Chunks(vec![])),
            0,
        );
        join.build().unwrap();
        join.build_validity[0][3] = false; // pretend build row 3 is NULL

        let out = join.take_build(0, &[0, 3, 2, 0]).unwrap();
        assert_eq!(out.data, VectorData::Int64(vec![3, 5, 9, 3]));
        assert_eq!(out.validity.null_count(4), 1);
        assert!(!out.validity.is_valid(1)); // output row 1 came from build row 3
    }
    #[test]
    fn next_joins_both_sides() {
        // customers: key, balance
        let mut customers = int_chunk(vec![3, 1, 9], None);
        customers
            .columns
            .extend(int_chunk(vec![30, 10, 90], None).columns);
        // orders: key, order number
        let no_match = int_chunk(vec![4], None);
        let mut orders = int_chunk(vec![3, 9, 3, 4], None);
        orders
            .columns
            .extend(int_chunk(vec![100, 101, 102, 103], None).columns);

        let mut join = HashJoin::new(
            Box::new(Chunks(vec![customers])),
            0,
            Box::new(Chunks(vec![orders, no_match])), // no_match comes out first
            0,
        );

        let out = join.next().unwrap().unwrap();
        assert_eq!(out.active_count, 3);
        let expected = [
            vec![3, 9, 3],       // order key
            vec![100, 101, 102], // order number
            vec![3, 9, 3],       // customer key
            vec![30, 90, 30],    // customer balance
        ];
        assert_eq!(out.columns.len(), expected.len());
        for (col, want) in out.columns.iter().zip(expected) {
            assert_eq!(col.to_flat().data, VectorData::Int64(want));
        }
        assert!(join.next().unwrap().is_none());
    }
    #[test]
    fn next_splits_big_results() {
        // 3000 build rows, all with key 7; the second column is 0, 1, 2, ...
        let mut first = int_chunk(vec![7; 1500], None);
        first
            .columns
            .extend(int_chunk((0..1500).collect(), None).columns);
        let mut second = int_chunk(vec![7; 1500], None);
        second
            .columns
            .extend(int_chunk((1500..3000).collect(), None).columns);

        let mut join = HashJoin::new(
            Box::new(Chunks(vec![second, first])),
            0,
            Box::new(Chunks(vec![int_chunk(vec![7], None)])), // one order
            0,
        );

        let a = join.next().unwrap().unwrap();
        assert_eq!(a.active_count, 2048);
        assert_eq!(
            a.columns[2].to_flat().data,
            VectorData::Int64((0..2048).collect())
        );

        let b = join.next().unwrap().unwrap();
        assert_eq!(b.active_count, 952);
        assert_eq!(
            b.columns[2].to_flat().data,
            VectorData::Int64((2048..3000).collect())
        );

        assert!(join.next().unwrap().is_none());
    }
}
