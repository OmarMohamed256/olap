const MAGIC: [u8; 4] = *b"PAX1";
// Rows per row group: 32 DataChunks of 2048. A multiple of 64, so each group's bitmap starts on a word boundary.
const ROW_GROUP_SIZE: usize = 65_536;

use crate::{
    catalog::{Column, DataType, TableSchema},
    exec::exec::{Bitmap, ColumnRange, Scalar, StringVector, TableSource, Vector, VectorData},
};
use std::cmp::Ordering;
use std::collections::{HashMap, hash_map::Entry};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write}; // traits that add read_exact, seek and write_all to File
use std::ops::Bound;
use std::os::unix::fs::FileExt; // adds read_exact_at: read at an offset without moving the cursor

impl Column {
    // A helper to make creating columns less verbose
    pub fn new(name: &str, ty: DataType) -> Self {
        Self {
            name: name.to_string(),
            ty,
        }
    }
}
impl TableSchema {
    pub fn new(name: &str, columns: Vec<Column>) -> Self {
        Self {
            name: name.to_string(),
            columns,
        }
    }

    // takes a buffer and encodes the table scheme into bytes and appends them to the buffer
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        // storing the name of table can be ommited as table already is the filename but we keep for practice
        buffer.extend_from_slice(&(self.name.len() as u32).to_le_bytes());
        buffer.extend_from_slice(self.name.as_bytes());

        buffer.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        self.columns.iter().for_each(|col| {
            buffer.extend_from_slice(&(col.name.len() as u32).to_le_bytes());
            buffer.extend_from_slice(col.name.as_bytes());
            buffer.push(col.ty as u8);
        });
    }
    // take the buffer and consume bytes as you go
    pub fn decode(buffer: &mut &[u8]) -> Result<Self, String> {
        // 1. Table name length
        let len_bytes = take_bytes(buffer, 4, "Unexpected end reading table name length")?;
        let table_name_length = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;

        // 2. Table name string
        let name_bytes = take_bytes(
            buffer,
            table_name_length,
            "Unexpected end reading table name",
        )?;
        let table_name = std::str::from_utf8(name_bytes)
            .map_err(|_| "Invalid UTF-8 in table name".to_string())?
            .to_string();

        // 3. Column count
        let columns_size = take_bytes(buffer, 2, "Unexpected end reading columns count")?;
        let parsed_column_count = u16::from_le_bytes(columns_size.try_into().unwrap()) as usize;

        let mut columns: Vec<Column> = Vec::with_capacity(parsed_column_count);

        // 4. Parse columns
        for _ in 0..parsed_column_count {
            // Column name length
            let col_name_len_bytes =
                take_bytes(buffer, 4, "Unexpected end reading column name length")?;
            let col_name_len = u32::from_le_bytes(col_name_len_bytes.try_into().unwrap()) as usize;

            // Column name string
            let column_name_bytes =
                take_bytes(buffer, col_name_len, "Unexpected end reading column name")?;
            let column_name = std::str::from_utf8(column_name_bytes)
                .map_err(|_| "Invalid UTF-8 in column name".to_string())?
                .to_string();

            // Column type
            let column_type_bytes = take_bytes(buffer, 1, "Unexpected end reading column type")?;
            let type_byte = column_type_bytes[0];

            let col_type = match type_byte {
                1 => DataType::Int64,
                2 => DataType::Float64,
                3 => DataType::Date,
                4 => DataType::Varchar,
                _ => {
                    return Err(format!(
                        "Corrupted data: unknown DataType byte {}",
                        type_byte
                    ));
                }
            };

            columns.push(Column {
                name: column_name,
                ty: col_type,
            });
        }

        Ok(Self {
            name: table_name,
            columns,
        })
    }
}

// Scalar's PAX byte format; the type itself lives in exec.
impl Scalar {
    // No type tag is written: the decoder learns the type from the schema column.
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        match self {
            Scalar::I64(v) => buffer.extend_from_slice(&v.to_le_bytes()),
            Scalar::F64(v) => buffer.extend_from_slice(&v.to_le_bytes()),
            Scalar::Date(v) => buffer.extend_from_slice(&v.to_le_bytes()),
            Scalar::String(v) => {
                buffer.extend_from_slice(&(v.len() as u32).to_le_bytes());
                buffer.extend_from_slice(v.as_bytes());
            }
            Scalar::Bool(_) => unreachable!("PAX does not store Boolean columns"),
        }
    }

    // `ty` comes from the schema column, since no type tag is stored.
    pub fn decode(buffer: &mut &[u8], ty: DataType) -> Result<Self, String> {
        match ty {
            DataType::Int64 => {
                let bytes = take_bytes(buffer, 8, "Unexpected end reading i64 value")?;
                Ok(Scalar::I64(i64::from_le_bytes(bytes.try_into().unwrap())))
            }
            DataType::Float64 => {
                let bytes = take_bytes(buffer, 8, "Unexpected end reading f64 value")?;
                Ok(Scalar::F64(f64::from_le_bytes(bytes.try_into().unwrap())))
            }
            DataType::Date => {
                let bytes = take_bytes(buffer, 4, "Unexpected end reading date value")?;
                Ok(Scalar::Date(i32::from_le_bytes(bytes.try_into().unwrap())))
            }
            DataType::Varchar => {
                // 1. String length
                let len_bytes = take_bytes(buffer, 4, "Unexpected end reading string length")?;
                let len = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;

                // 2. String bytes
                let str_bytes = take_bytes(buffer, len, "Unexpected end reading string value")?;
                let value = std::str::from_utf8(str_bytes)
                    .map_err(|_| "Invalid UTF-8 in string value".to_string())?
                    .to_string();
                Ok(Scalar::String(value))
            }
            DataType::Boolean => Err("PAX does not store Boolean columns".to_string()),
        }
    }

    // Since there is no tag on disk, a Scalar of the wrong type would decode as garbage.
    fn matches(&self, ty: DataType) -> bool {
        matches!(
            (self, ty),
            (Scalar::I64(_), DataType::Int64)
                | (Scalar::F64(_), DataType::Float64)
                | (Scalar::Date(_), DataType::Date)
                | (Scalar::String(_), DataType::Varchar)
        )
    }
}

// Always holds both values; "no zone map" is ChunkMetadata.zone_map == None.
#[derive(Debug, PartialEq)]
pub struct ZoneMap {
    pub min: Scalar,
    pub max: Scalar,
}
impl ZoneMap {
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        self.min.encode(buffer);
        self.max.encode(buffer);
    }

    pub fn decode(buffer: &mut &[u8], ty: DataType) -> Result<Self, String> {
        let min = Scalar::decode(buffer, ty)?;
        let max = Scalar::decode(buffer, ty)?;
        Ok(Self { min, max })
    }
}

#[derive(Debug, PartialEq)]
pub struct ChunkMetadata {
    pub chunk_length: u32,
    pub offset: u64,
    pub null_count: u32,
    pub zone_map: Option<ZoneMap>, // None when every value in the chunk is NULL
}
impl ChunkMetadata {
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        buffer.extend_from_slice(&self.chunk_length.to_le_bytes());
        buffer.extend_from_slice(&self.offset.to_le_bytes());
        buffer.extend_from_slice(&self.null_count.to_le_bytes());
        // On disk an Option is a presence byte (0/1), then the value only if present.
        match &self.zone_map {
            Some(zone_map) => {
                buffer.push(1);
                zone_map.encode(buffer);
            }
            None => buffer.push(0),
        }
    }

    // `ty` is the type of the schema column this chunk belongs to.
    pub fn decode(buffer: &mut &[u8], ty: DataType) -> Result<Self, String> {
        // 1. Chunk length
        let len_bytes = take_bytes(buffer, 4, "Unexpected end reading chunk length")?;
        let chunk_length = u32::from_le_bytes(len_bytes.try_into().unwrap());

        // 2. Offset
        let offset_bytes = take_bytes(buffer, 8, "Unexpected end reading chunk offset")?;
        let offset = u64::from_le_bytes(offset_bytes.try_into().unwrap());

        // 3. Null count
        let null_bytes = take_bytes(buffer, 4, "Unexpected end reading null count")?;
        let null_count = u32::from_le_bytes(null_bytes.try_into().unwrap());

        // 4. Zone map: presence byte, then min/max only if present
        let present_bytes = take_bytes(buffer, 1, "Unexpected end reading zone map flag")?;
        let present_byte = present_bytes[0];

        let zone_map = match present_byte {
            0 => None,
            1 => Some(ZoneMap::decode(buffer, ty)?),
            _ => {
                return Err(format!(
                    "Corrupted data: zone map flag must be 0 or 1, got {}",
                    present_byte
                ));
            }
        };

        Ok(Self {
            chunk_length,
            offset,
            null_count,
            zone_map,
        })
    }
}

// No row_group_id: a row group's id is its index in PaxFooter.row_groups_metadata,
// the same position rule that links chunks to schema columns. Storing it would
// only duplicate what the order already says.
#[derive(Debug, PartialEq)]
pub struct RowGroupMeta {
    pub num_rows: u32,
    pub total_byte_size: u64,
    pub chunks_metadata: Vec<ChunkMetadata>, // one per schema column, in schema order
}
impl RowGroupMeta {
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        buffer.extend_from_slice(&self.num_rows.to_le_bytes());
        buffer.extend_from_slice(&self.total_byte_size.to_le_bytes());

        // no need for chunks length as table scheme already records that and we can match by indexing
        self.chunks_metadata
            .iter()
            .for_each(|chunk| chunk.encode(buffer));
    }

    // `columns` is the schema: it gives the chunk count and each chunk's type.
    pub fn decode(buffer: &mut &[u8], columns: &[Column]) -> Result<Self, String> {
        // 1. Number of rows
        let rows_bytes = take_bytes(buffer, 4, "Unexpected end reading row count")?;
        let num_rows = u32::from_le_bytes(rows_bytes.try_into().unwrap());

        // 2. Total byte size
        let size_bytes = take_bytes(buffer, 8, "Unexpected end reading row group size")?;
        let total_byte_size = u64::from_le_bytes(size_bytes.try_into().unwrap());

        // 3. One chunk per schema column, in schema order
        let mut chunks_metadata: Vec<ChunkMetadata> = Vec::with_capacity(columns.len());
        for i in 0..columns.len() {
            let chunk = ChunkMetadata::decode(buffer, columns[i].ty)?;
            chunks_metadata.push(chunk);
        }

        Ok(Self {
            num_rows,
            total_byte_size,
            chunks_metadata,
        })
    }
}

// will be loaded on first access
#[derive(Debug, PartialEq)]
pub struct PaxFooter {
    row_groups_metadata: Vec<RowGroupMeta>,
    scheme: TableSchema,
}
impl PaxFooter {
    pub fn new(scheme: TableSchema, row_groups_metadata: Vec<RowGroupMeta>) -> Self {
        Self {
            scheme,
            row_groups_metadata,
        }
    }

    // Schema goes first: decoding a row group needs it for the chunk count
    // and for each zone map's type.
    pub fn encode(&self, buffer: &mut Vec<u8>) -> Result<(), String> {
        // Check everything before writing, so a bad footer leaves the buffer untouched.
        let columns = &self.scheme.columns;
        for rg in 0..self.row_groups_metadata.len() {
            let row_group = &self.row_groups_metadata[rg];
            let chunk_count = row_group.chunks_metadata.len();

            if chunk_count != columns.len() {
                return Err(format!(
                    "row group {rg} has {chunk_count} chunks, schema has {} columns",
                    columns.len()
                ));
            }

            for i in 0..columns.len() {
                let chunk = &row_group.chunks_metadata[i];
                let column = &columns[i];

                match &chunk.zone_map {
                    None => {} // all-NULL chunk, nothing to check
                    Some(zone_map) => {
                        let min_ok = zone_map.min.matches(column.ty);
                        let max_ok = zone_map.max.matches(column.ty);
                        if !min_ok || !max_ok {
                            return Err(format!(
                                "row group {rg}: zone map type does not match column {}",
                                column.name
                            ));
                        }
                    }
                }
            }
        }

        self.scheme.encode(buffer);
        buffer.extend_from_slice(&(self.row_groups_metadata.len() as u32).to_le_bytes());
        self.row_groups_metadata
            .iter()
            .for_each(|row_group| row_group.encode(buffer));
        Ok(())
    }

    // `buffer` must hold exactly the footer bytes (the reader cuts them out using the footer length).
    pub fn decode(buffer: &mut &[u8]) -> Result<Self, String> {
        // 1. Schema first: row groups need it to decode
        let scheme = TableSchema::decode(buffer)?;

        // 2. Row group count
        let count_bytes = take_bytes(buffer, 4, "Unexpected end reading row group count")?;
        let row_group_count = u32::from_le_bytes(count_bytes.try_into().unwrap()) as usize;

        // 3. Row groups
        // No with_capacity here: a corrupted count (up to ~4 billion) would try to
        // reserve gigabytes up front. Vec::new() grows only as row groups really decode.
        let mut row_groups_metadata: Vec<RowGroupMeta> = Vec::new();
        for _ in 0..row_group_count {
            let row_group = RowGroupMeta::decode(buffer, &scheme.columns)?;
            row_groups_metadata.push(row_group);
        }

        // 4. Nothing may be left over, or the footer length and contents disagree
        if !buffer.is_empty() {
            return Err(format!(
                "Corrupted data: {} unexpected bytes after footer",
                buffer.len()
            ));
        }

        Ok(Self {
            scheme,
            row_groups_metadata,
        })
    }
}

// Copy: a one-byte tag is cheap to duplicate, so `encoding as u8` doesn't use it up before the match.
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum EncodingTag {
    Plain = 0,
    Dictionary = 1,
    FrameOfReference = 2,
    Delta = 3,
}

// How execution types map to the file layout:
//   row group      (all columns, up to 65,536 rows) -> split into 32 DataChunks when scanned
//   column chunk   (one column of a row group)      -> one Vector: values + validity
//   values section of a column chunk                -> VectorData
//   validity section (only if null_count > 0)       -> Bitmap
impl VectorData {
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        self.encode_range(0, self.len(), buffer);
    }

    // Encodes only rows start..start + num_rows, so the writer can write one row group
    // of a whole-table column without copying it first. `&v[range]` is a view, not a copy.
    pub fn encode_range(&self, start: usize, num_rows: usize, buffer: &mut Vec<u8>) {
        let range = start..start + num_rows;
        match self {
            VectorData::Int64(v) => {
                let v = &v[range];
                // Frame of reference: store min once, then each value as (value - min) in bit_width bits.
                // wrapping_sub as u64 gives the true distance even when it doesn't fit in an i64.
                let min = v.iter().copied().min().unwrap_or(0);
                let max = v.iter().copied().max().unwrap_or(0);
                let spread = max.wrapping_sub(min) as u64;
                let bit_width = get_bit_width(spread);
                let deltas: Vec<i64> = v
                    .iter()
                    .skip(1)
                    .zip(v.iter())
                    .map(|(&curr, &prev)| curr.wrapping_sub(prev))
                    .collect();
                let min_delta = deltas.iter().copied().min().unwrap_or(0);
                let max_delta = deltas.iter().copied().max().unwrap_or(0);
                let delta_spread = max_delta.wrapping_sub(min_delta) as u64;
                let delta_bit_width = get_bit_width(delta_spread);
                // num_rows - 1 deltas; saturating_sub stops at 0 instead of underflowing on 0 rows.
                // Plain still wins there (1 byte vs delta's 18-byte header), so delta is never written.
                let packed_delta_bits = num_rows.saturating_sub(1) * delta_bit_width as usize;
                // tag + first value + min_delta + bit_width + packed (delta - min_delta)
                let delta_bytes_size = 1 + 8 + 8 + 1 + packed_delta_bits.div_ceil(8);
                // tag + values as i64
                let plain_byte_size = 1 + 8 * num_rows;
                let packed_bits = num_rows * bit_width as usize;
                // tag + min + bit_width + packed deltas
                let frame_of_reference_byte_size = 1 + 8 + 1 + packed_bits.div_ceil(8);

                let candidates = [
                    (plain_byte_size, EncodingTag::Plain),
                    (frame_of_reference_byte_size, EncodingTag::FrameOfReference),
                    (delta_bytes_size, EncodingTag::Delta),
                ];
                let (byte_size, encoding) = candidates
                    .into_iter()
                    .min_by_key(|&(size, _)| size)
                    .expect("candidates is never empty");

                buffer.reserve(byte_size);
                buffer.push(encoding as u8);
                match encoding {
                    EncodingTag::Plain => {
                        for &val in v {
                            buffer.extend_from_slice(&val.to_le_bytes());
                        }
                    }
                    EncodingTag::FrameOfReference => {
                        buffer.extend_from_slice(&min.to_le_bytes());
                        buffer.push(bit_width);
                        pack(
                            v.iter().map(|&x| x.wrapping_sub(min) as u64),
                            bit_width,
                            buffer,
                        );
                    }
                    EncodingTag::Delta => {
                        // Delta never wins below 2 rows (its header alone beats plain), so v[0] exists.
                        buffer.extend_from_slice(&v[0].to_le_bytes());
                        buffer.extend_from_slice(&min_delta.to_le_bytes());
                        buffer.push(delta_bit_width);
                        pack(
                            deltas.iter().map(|&d| d.wrapping_sub(min_delta) as u64),
                            delta_bit_width,
                            buffer,
                        );
                    }
                    EncodingTag::Dictionary => unreachable!("Int64 is never dictionary encoded"),
                }
            }
            VectorData::Float64(v) => {
                let v = &v[range];
                buffer.reserve(v.len() * 8);
                for &val in v {
                    buffer.extend_from_slice(&val.to_le_bytes());
                }
            }
            VectorData::Date(v) => {
                let v = &v[range];
                // Same frame of reference as Int64, with i32 values.
                let min = v.iter().copied().min().unwrap_or(0);
                let max = v.iter().copied().max().unwrap_or(0);
                let spread = max.wrapping_sub(min) as u32;
                let bit_width = get_bit_width(spread as u64);

                // Same delta as Int64, with i32 values.
                let deltas: Vec<i32> = v
                    .iter()
                    .skip(1)
                    .zip(v.iter())
                    .map(|(&curr, &prev)| curr.wrapping_sub(prev))
                    .collect();
                let min_delta = deltas.iter().copied().min().unwrap_or(0);
                let max_delta = deltas.iter().copied().max().unwrap_or(0);
                let delta_spread = max_delta.wrapping_sub(min_delta) as u32;
                let delta_bit_width = get_bit_width(delta_spread as u64);
                // num_rows - 1 deltas; saturating_sub stops at 0 instead of underflowing on 0 rows.
                let packed_delta_bits = num_rows.saturating_sub(1) * delta_bit_width as usize;
                // tag + first value + min_delta + bit_width + packed (delta - min_delta)
                let delta_bytes_size = 1 + 4 + 4 + 1 + packed_delta_bits.div_ceil(8);
                // tag + values as i32
                let plain_byte_size = 1 + 4 * num_rows;
                let packed_bits = num_rows * bit_width as usize;
                // tag + min + bit_width + packed deltas
                let frame_of_reference_byte_size = 1 + 4 + 1 + packed_bits.div_ceil(8);

                // Simplest first: min_by_key keeps the first of equal sizes.
                let candidates = [
                    (plain_byte_size, EncodingTag::Plain),
                    (frame_of_reference_byte_size, EncodingTag::FrameOfReference),
                    (delta_bytes_size, EncodingTag::Delta),
                ];
                let (byte_size, encoding) = candidates
                    .into_iter()
                    .min_by_key(|&(size, _)| size)
                    .expect("candidates is never empty");

                buffer.reserve(byte_size);
                buffer.push(encoding as u8);
                // Through u32 when packing: a negative i32 cast straight to u64 would sign-extend.
                match encoding {
                    EncodingTag::Plain => {
                        for &val in v {
                            buffer.extend_from_slice(&val.to_le_bytes());
                        }
                    }
                    EncodingTag::FrameOfReference => {
                        buffer.extend_from_slice(&min.to_le_bytes());
                        buffer.push(bit_width);
                        pack(
                            v.iter().map(|&x| x.wrapping_sub(min) as u32 as u64),
                            bit_width,
                            buffer,
                        );
                    }
                    EncodingTag::Delta => {
                        // Delta never wins below 2 rows (its header alone beats plain), so v[0] exists.
                        buffer.extend_from_slice(&v[0].to_le_bytes());
                        buffer.extend_from_slice(&min_delta.to_le_bytes());
                        buffer.push(delta_bit_width);
                        pack(
                            deltas
                                .iter()
                                .map(|&d| d.wrapping_sub(min_delta) as u32 as u64),
                            delta_bit_width,
                            buffer,
                        );
                    }
                    EncodingTag::Dictionary => unreachable!("Date is never dictionary encoded"),
                }
            }
            VectorData::Varchar(string_vector) => {
                let mut codes_of: HashMap<&str, u32> = HashMap::new();
                let offsets = string_vector.offsets();
                let first = offsets[start];
                let last = offsets[start + num_rows];
                // Both sizes include the 1-byte tag.
                // plain:      tag + (num_rows + 1) offsets + string bytes
                // dictionary: tag + num_distinct (u32) + (num_distinct + 1) offsets
                //             + distinct bytes + num_rows codes packed in bit_width(num_distinct - 1) bits
                let total_plain_bytes_len = 1 + (num_rows + 1) * 4 + (last - first) as usize;
                let dict_bytes_len = |distinct: &StringVector, bit_width: usize| {
                    1 + 4
                        + (distinct.len() + 1) * 4
                        + distinct.data().len()
                        + (num_rows * bit_width).div_ceil(8)
                };
                let mut distinct_values = StringVector::new();
                let mut codes: Vec<u32> = Vec::with_capacity(num_rows);
                let mut use_plain = false;

                for i in start..start + num_rows {
                    let s = string_vector.get(i);
                    match codes_of.entry(s) {
                        Entry::Occupied(e) => codes.push(*e.get()),
                        Entry::Vacant(e) => {
                            let code = distinct_values.len() as u32;
                            codes.push(code);
                            e.insert(code);
                            distinct_values.push(s);
                            // Early exit: the distinct count only grows, and so does the code bit width.
                            // If the dictionary is too big at the current count, it can't win.
                            if dict_bytes_len(
                                &distinct_values,
                                get_bit_width((distinct_values.len() - 1) as u64) as usize,
                            ) >= total_plain_bytes_len
                            {
                                use_plain = true;
                                break;
                            }
                        }
                    }
                }
                // saturating_sub: 0 rows leave no distinct values, and 0 - 1 would underflow.
                let bit_width = get_bit_width(distinct_values.len().saturating_sub(1) as u64);
                let total_dict_bytes_len = dict_bytes_len(&distinct_values, bit_width as usize);

                if use_plain || total_dict_bytes_len >= total_plain_bytes_len {
                    // plain normal encoding
                    buffer.reserve(total_plain_bytes_len);
                    buffer.push(EncodingTag::Plain as u8);
                    for &o in &offsets[start..=start + num_rows] {
                        buffer.extend_from_slice(&(o - first).to_le_bytes());
                    }
                    let data = &string_vector.data()[first as usize..last as usize];
                    buffer.extend_from_slice(data.as_bytes())
                } else {
                    // dictionary encoding
                    buffer.reserve(total_dict_bytes_len);
                    buffer.push(EncodingTag::Dictionary as u8);

                    // num_distinct = values, not offsets; the reader reads num_distinct + 1 offsets.
                    buffer.extend_from_slice(&(distinct_values.len() as u32).to_le_bytes());

                    for &o in distinct_values.offsets() {
                        buffer.extend_from_slice(&o.to_le_bytes());
                    }
                    buffer.extend_from_slice(distinct_values.data().as_bytes());

                    pack(codes.iter().map(|&x| x as u64), bit_width, buffer);
                }
            }
            VectorData::Boolean(_) => unreachable!("PAX does not store Boolean columns"),
        }
    }
    pub fn decode(buffer: &mut &[u8], ty: DataType, num_rows: usize) -> Result<Self, String> {
        match ty {
            DataType::Int64 => {
                let encoding_tag = take_bytes(buffer, 1, "Unexpected end reading encoding tag")?[0];
                match encoding_tag {
                    0 => {
                        let bytes =
                            take_bytes(buffer, 8 * num_rows, "Unexpected end reading i64 values")?;
                        let mut values = Vec::with_capacity(num_rows); // safe: take_bytes already proved the bytes exist
                        for piece in bytes.chunks_exact(8) {
                            values.push(i64::from_le_bytes(piece.try_into().unwrap()));
                        }
                        Ok(VectorData::Int64(values))
                    }
                    2 => {
                        // Frame of reference: min, bit_width, then num_rows deltas packed back to back.
                        let min_bytes = take_bytes(buffer, 8, "Unexpected end reading FOR min")?;
                        let min = i64::from_le_bytes(min_bytes.try_into().unwrap());
                        let bit_width =
                            take_bytes(buffer, 1, "Unexpected end reading FOR bit width")?[0]
                                as u32;
                        let values = BitUnpacker::new(buffer, num_rows, bit_width)?
                            .map(|delta| min.wrapping_add(delta as i64))
                            .collect();
                        Ok(VectorData::Int64(values))
                    }
                    3 => {
                        if num_rows == 0 {
                            return Err("Corrupted data: delta encoding with 0 rows".to_string());
                        }
                        let first_bytes =
                            take_bytes(buffer, 8, "Unexpected end reading delta first value")?;
                        let first = i64::from_le_bytes(first_bytes.try_into().unwrap());
                        let min_delta_bytes =
                            take_bytes(buffer, 8, "Unexpected end reading min delta")?;
                        let min_delta = i64::from_le_bytes(min_delta_bytes.try_into().unwrap());
                        let bit_width =
                            take_bytes(buffer, 1, "Unexpected end reading delta bit width")?[0]
                                as u32;
                        let mut values = Vec::with_capacity(num_rows);
                        values.push(first);
                        let mut prev = first;
                        for packed in BitUnpacker::new(buffer, num_rows - 1, bit_width)? {
                            // Undo the encoder's two wrapping_subs: FOR on the delta, then the delta.
                            prev = prev.wrapping_add(min_delta.wrapping_add(packed as i64));
                            values.push(prev);
                        }
                        Ok(VectorData::Int64(values))
                    }
                    tag => Err(format!("Corrupted data: unknown encoding tag {tag}")),
                }
            }
            DataType::Float64 => {
                let bytes = take_bytes(buffer, 8 * num_rows, "Unexpected end reading f64 values")?;
                let mut values = Vec::with_capacity(num_rows);
                for piece in bytes.chunks_exact(8) {
                    values.push(f64::from_le_bytes(piece.try_into().unwrap()));
                }
                Ok(VectorData::Float64(values))
            }
            DataType::Date => {
                let encoding_tag = take_bytes(buffer, 1, "Unexpected end reading encoding tag")?[0];
                match encoding_tag {
                    0 => {
                        let bytes =
                            take_bytes(buffer, 4 * num_rows, "Unexpected end reading date values")?;
                        let mut values = Vec::with_capacity(num_rows);
                        for piece in bytes.chunks_exact(4) {
                            values.push(i32::from_le_bytes(piece.try_into().unwrap()));
                        }
                        Ok(VectorData::Date(values))
                    }
                    2 => {
                        let min_bytes = take_bytes(buffer, 4, "Unexpected end reading FOR min")?;
                        let min = i32::from_le_bytes(min_bytes.try_into().unwrap());
                        let bit_width =
                            take_bytes(buffer, 1, "Unexpected end reading FOR bit width")?[0]
                                as u32;
                        if bit_width > 32 {
                            return Err(format!("Corrupted data: FOR bit width {bit_width} > 32"));
                        }
                        let values = BitUnpacker::new(buffer, num_rows, bit_width)?
                            .map(|delta| min.wrapping_add(delta as i32))
                            .collect();
                        Ok(VectorData::Date(values))
                    }
                    3 => {
                        // Same delta layout as Int64, with a 4-byte first value and min_delta.
                        if num_rows == 0 {
                            return Err("Corrupted data: delta encoding with 0 rows".to_string());
                        }
                        let first_bytes =
                            take_bytes(buffer, 4, "Unexpected end reading delta first value")?;
                        let first = i32::from_le_bytes(first_bytes.try_into().unwrap());
                        let min_delta_bytes =
                            take_bytes(buffer, 4, "Unexpected end reading min delta")?;
                        let min_delta = i32::from_le_bytes(min_delta_bytes.try_into().unwrap());
                        let bit_width =
                            take_bytes(buffer, 1, "Unexpected end reading delta bit width")?[0]
                                as u32;
                        if bit_width > 32 {
                            return Err(format!(
                                "Corrupted data: delta bit width {bit_width} > 32"
                            ));
                        }
                        let mut values = Vec::with_capacity(num_rows);
                        values.push(first);
                        let mut prev = first;
                        for packed in BitUnpacker::new(buffer, num_rows - 1, bit_width)? {
                            prev = prev.wrapping_add(min_delta.wrapping_add(packed as i32));
                            values.push(prev);
                        }
                        Ok(VectorData::Date(values))
                    }
                    tag => Err(format!("Corrupted data: unknown encoding tag {tag}")),
                }
            }
            DataType::Varchar => {
                // The first byte says which layout follows (EncodingTag).
                let encoding_tag = take_bytes(buffer, 1, "Unexpected end reading encoding tag")?[0];
                match encoding_tag {
                    0 => {
                        // Plain
                        // 1. Offsets: num_rows + 1 of them; string i is data[offsets[i]..offsets[i + 1]]
                        let offset_bytes = take_bytes(
                            buffer,
                            4 * (num_rows + 1),
                            "Unexpected end reading string offsets",
                        )?;
                        // ALLOC: one 256 KB Vec<u32> per chunk (same size as on disk); it moves into the
                        // StringVector, no conversion and no per-row allocation.
                        let mut offsets: Vec<u32> = Vec::with_capacity(num_rows + 1);
                        for piece in offset_bytes.chunks_exact(4) {
                            offsets.push(u32::from_le_bytes(piece.try_into().unwrap()));
                        }

                        // 2. Data area: the last offset is its total length. Not checked yet: a huge value
                        // makes take_bytes fail, a wrong small one is caught by from_parts below.
                        let data_len = offsets[num_rows];
                        let data = take_bytes(
                            buffer,
                            data_len as usize,
                            "Unexpected end reading string data",
                        )?;

                        // 3. Check UTF-8 once for the whole data area, then copy it into one String.
                        // ALLOC: one String of data_len bytes per chunk, instead of one per row.
                        let text = std::str::from_utf8(data)
                            .map_err(|_| "Invalid UTF-8 in string value".to_string())?
                            .to_string();

                        // 4. from_parts checks the offsets (start at 0, never decrease, end at data_len,
                        // on character boundaries) and returns Err on corrupt data instead of panicking.
                        Ok(VectorData::Varchar(StringVector::from_parts(
                            offsets, text,
                        )?))
                    }
                    1 => {
                        // Dictionary: num_distinct, the distinct values (same layout as plain),
                        let num_distinct_bytes =
                            take_bytes(buffer, 4, "Unexpected end reading num of distinct")?;
                        let num_distinct =
                            u32::from_le_bytes(num_distinct_bytes.try_into().unwrap());
                        let mut distinct_offsets: Vec<u32> =
                            Vec::with_capacity(num_distinct as usize + 1);
                        let distinct_offsets_bytes = take_bytes(
                            buffer,
                            4 * (num_distinct as usize + 1),
                            "Unexpected end reading distinct offsets",
                        )?;
                        for piece in distinct_offsets_bytes.chunks_exact(4) {
                            distinct_offsets.push(u32::from_le_bytes(piece.try_into().unwrap()));
                        }
                        let data_len = distinct_offsets[num_distinct as usize];
                        let data = take_bytes(
                            buffer,
                            data_len as usize,
                            "Unexpected end reading string data",
                        )?;

                        let dict_text = std::str::from_utf8(data)
                            .map_err(|_| "Invalid UTF-8 in string value".to_string())?
                            .to_string();

                        let distinct_values =
                            StringVector::from_parts(distinct_offsets, dict_text)?;
                        let bit_width =
                            get_bit_width(distinct_values.len().saturating_sub(1) as u64);
                        let codes: Vec<u32> = BitUnpacker::new(buffer, num_rows, bit_width as u32)?
                            .map(|code| code as u32)
                            .collect();

                        // Pass 1: check every code and build the output offsets.
                        // A code past the distinct values would index out of bounds.
                        let distinct_offsets = distinct_values.offsets();
                        let mut offsets: Vec<u32> = Vec::with_capacity(num_rows + 1);
                        let mut end: usize = 0;
                        offsets.push(0);
                        for &code in &codes {
                            let code = code as usize;
                            if code >= distinct_values.len() {
                                return Err(format!(
                                    "Corrupted data: code {code} but only {num_distinct} distinct values"
                                ));
                            }
                            end += (distinct_offsets[code + 1] - distinct_offsets[code]) as usize;
                            offsets.push(u32::try_from(end).map_err(|_| {
                                "Corrupted data: decoded strings exceed 4 GB".to_string()
                            })?);
                        }

                        // Pass 2: copy each row's bytes out of the distinct values. Bytes, not
                        // &str: slicing a &str checks character boundaries on every row.
                        // ALLOC: one buffer of exactly `end` bytes per chunk.
                        let distinct_bytes = distinct_values.data().as_bytes();
                        let mut data: Vec<u8> = Vec::with_capacity(end);
                        for &code in &codes {
                            let code = code as usize;
                            let range = distinct_offsets[code] as usize
                                ..distinct_offsets[code + 1] as usize;
                            data.extend_from_slice(&distinct_bytes[range]);
                        }
                        // Pieces of valid UTF-8 joined at their boundaries stay valid, but checking
                        // is one fast pass and keeps this safe.
                        let text = String::from_utf8(data)
                            .map_err(|_| "Invalid UTF-8 in string value".to_string())?;
                        Ok(VectorData::Varchar(StringVector::from_parts(
                            offsets, text,
                        )?))
                    }
                    tag => Err(format!("Corrupted data: unknown encoding tag {tag}")),
                }
            }
            DataType::Boolean => Err("PAX does not store Boolean columns".to_string()),
        }
    }
}
// Appends the deltas back to back, bit_width bits each, low bits first:
// ceil(n * bit_width / 8) bytes. Each delta must fit in bit_width bits.
fn pack(deltas: impl Iterator<Item = u64>, bit_width: u8, buffer: &mut Vec<u8>) {
    let bit_width = bit_width as u32;
    // u128: up to 7 waiting bits + a 64-bit delta = 71 bits.
    let mut acc: u128 = 0;
    let mut bits_in_acc: u32 = 0;
    for delta in deltas {
        // A stray high bit would silently corrupt the next value.
        debug_assert!(
            bit_width == 64 || delta >> bit_width == 0,
            "delta {delta} needs more than {bit_width} bits"
        );
        acc |= (delta as u128) << bits_in_acc;
        bits_in_acc += bit_width;
        while bits_in_acc >= 8 {
            buffer.push(acc as u8);
            acc >>= 8;
            bits_in_acc -= 8;
        }
    }
    if bits_in_acc > 0 {
        buffer.push(acc as u8);
    }
}

struct BitUnpacker<'a> {
    acc: u128,
    bits_in_acc: u32,
    bit_width: u32,
    mask: u128,
    rows_left: usize,
    bytes: &'a [u8],
}
impl<'a> BitUnpacker<'a> {
    pub fn new(buffer: &mut &'a [u8], num_rows: usize, bit_width: u32) -> Result<Self, String> {
        if bit_width > 64 {
            return Err(format!("Corrupted data: FOR bit width {bit_width} > 64"));
        }
        let bytes = take_bytes(
            buffer,
            (num_rows * bit_width as usize).div_ceil(8),
            "Unexpected end reading packed values",
        )?;
        let mask = (1_u128 << bit_width) - 1;
        Ok(Self {
            acc: 0,
            bits_in_acc: 0,
            bit_width,
            mask,
            rows_left: num_rows,
            bytes,
        })
    }
}
impl Iterator for BitUnpacker<'_> {
    type Item = u64;
    fn next(&mut self) -> Option<Self::Item> {
        if self.rows_left == 0 {
            return None;
        }
        while self.bits_in_acc < self.bit_width {
            let (&first, rest) = self.bytes.split_first()?;
            self.acc |= (first as u128) << self.bits_in_acc;
            self.bytes = rest;
            self.bits_in_acc += 8;
        }
        let delta = (self.acc & self.mask) as u64;
        self.acc >>= self.bit_width;
        self.bits_in_acc -= self.bit_width;
        self.rows_left -= 1;
        Some(delta)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.rows_left, Some(self.rows_left))
    }
}

impl Bitmap {
    pub fn encode(&self, buffer: &mut Vec<u8>) {
        self.encode_range(0, self.words.len() * 64, buffer);
    }

    // Writes the words covering rows start..start + num_rows. `start` must be a multiple
    // of 64 so the range is whole words; no bit shifting needed.
    pub fn encode_range(&self, start: usize, num_rows: usize, buffer: &mut Vec<u8>) {
        assert!(
            start % 64 == 0,
            "Bitmap::encode_range: start {start} is not a multiple of 64"
        );
        let first_word = start / 64;
        let words = &self.words[first_word..first_word + Bitmap::num_words(num_rows)];
        buffer.reserve(words.len() * 8);
        for &word in words {
            buffer.extend_from_slice(&word.to_le_bytes());
        }
    }

    pub fn decode(buffer: &mut &[u8], num_rows: usize) -> Result<Self, String> {
        let num_words = Bitmap::num_words(num_rows);
        let bytes = take_bytes(buffer, 8 * num_words, "Unexpected end reading bitmap")?;

        let mut words = Vec::with_capacity(num_words); // safe: take_bytes already proved the bytes exist
        for piece in bytes.chunks_exact(8) {
            words.push(u64::from_le_bytes(piece.try_into().unwrap()));
        }
        Ok(Bitmap { words })
    }
}
// One column chunk on disk: [bitmap, only if null_count > 0][values].
impl Vector {
    // Writes the chunk and returns its null_count for ChunkMetadata.
    // The count comes from the bitmap, so the footer can never disagree with the bytes.
    pub fn encode(&self, buffer: &mut Vec<u8>) -> u32 {
        self.encode_range(0, self.data.len(), buffer)
    }

    // Writes rows start..start + num_rows as one column chunk; the writer calls this once
    // per row group and column. `start` must be a multiple of 64 (row-group starts are).
    pub fn encode_range(&self, start: usize, num_rows: usize, buffer: &mut Vec<u8>) -> u32 {
        debug_assert_eq!(
            self.validity.words.len(),
            Bitmap::num_words(self.data.len())
        );
        let null_count = self.validity.null_count_range(start, num_rows);
        if null_count > 0 {
            self.validity.encode_range(start, num_rows, buffer);
        }
        self.data.encode_range(start, num_rows, buffer);
        null_count as u32
    }

    // Min/max of the non-NULL rows in start..start + num_rows, for one column chunk's zone map.
    // The caller must check null_count < num_rows first: an all-NULL chunk gets no zone map.
    pub fn zone_map_range(&self, start: usize, num_rows: usize) -> ZoneMap {
        let end = start + num_rows;
        // The first non-NULL row seeds min and max, so no sentinels like i64::MAX are needed.
        let mut first = start;
        while first < end && !self.validity.is_valid(first) {
            first += 1;
        }
        assert!(
            first < end,
            "zone_map_range: rows {start}..{end} are all NULL"
        );

        match &self.data {
            VectorData::Int64(v) => {
                let mut min = v[first];
                let mut max = v[first];
                for i in first + 1..end {
                    if self.validity.is_valid(i) {
                        min = min.min(v[i]);
                        max = max.max(v[i]);
                    }
                }
                ZoneMap {
                    min: Scalar::I64(min),
                    max: Scalar::I64(max),
                }
            }
            VectorData::Float64(v) => {
                // f64::min/max ignore NaN: min(NaN, 2.0) = 2.0. A chunk of only NaN gives NaN, NaN.
                let mut min = v[first];
                let mut max = v[first];
                for i in first + 1..end {
                    if self.validity.is_valid(i) {
                        min = min.min(v[i]);
                        max = max.max(v[i]);
                    }
                }
                ZoneMap {
                    min: Scalar::F64(min),
                    max: Scalar::F64(max),
                }
            }
            VectorData::Date(v) => {
                let mut min = v[first];
                let mut max = v[first];
                for i in first + 1..end {
                    if self.validity.is_valid(i) {
                        min = min.min(v[i]);
                        max = max.max(v[i]);
                    }
                }
                ZoneMap {
                    min: Scalar::Date(min),
                    max: Scalar::Date(max),
                }
            }
            VectorData::Varchar(v) => {
                // Borrow while scanning and clone only the two winners, not every string.
                // String comparison is byte-wise, which for UTF-8 equals code-point order.
                let mut min = v.get(first);
                let mut max = v.get(first);
                for i in first + 1..end {
                    if self.validity.is_valid(i) {
                        if v.get(i) < min {
                            min = v.get(i);
                        }
                        if v.get(i) > max {
                            max = v.get(i);
                        }
                    }
                }
                ZoneMap {
                    min: Scalar::String(min.to_string()),
                    max: Scalar::String(max.to_string()),
                }
            }
            VectorData::Boolean(_) => unreachable!("PAX does not store Boolean columns"),
        }
    }

    pub fn decode(
        buffer: &mut &[u8],
        ty: DataType,
        num_rows: usize,
        null_count: u32,
    ) -> Result<Self, String> {
        let validity = if null_count > 0 {
            let bitmap = Bitmap::decode(buffer, num_rows)?;
            // The footer and the chunk must agree; this also rejects null_count > num_rows.
            if bitmap.null_count(num_rows) != null_count as usize {
                return Err("Chunk null count does not match the footer".to_string());
            }
            bitmap
        } else {
            Bitmap::all_valid(num_rows) // ALLOC: 8 KB per chunk, filled with 1s; small
        };
        let data = VectorData::decode(buffer, ty, num_rows)?;
        Ok(Vector { data, validity })
    }
}

// Bits needed to hold every value up to max_value; 0 when max_value is 0.
fn get_bit_width(max_value: u64) -> u8 {
    (u64::BITS - max_value.leading_zeros()) as u8
}

fn take_bytes<'a>(buffer: &mut &'a [u8], len: usize, err_msg: &str) -> Result<&'a [u8], String> {
    if buffer.len() < len {
        return Err(err_msg.to_string());
    }
    let (chunk, rest) = buffer.split_at(len);
    *buffer = rest;
    Ok(chunk)
}

pub fn write(path: &str, schema: &TableSchema, columns: &[Vector]) -> Result<(), String> {
    // Validate everything before creating the file, so bad input never leaves a partial file.
    if columns.is_empty() || columns.len() != schema.columns.len() {
        return Err(format!(
            "Schema has {} columns but {} were given",
            schema.columns.len(),
            columns.len()
        ));
    }
    let total_rows = columns[0].data.len();
    for i in 0..columns.len() {
        let column = &columns[i];
        let expected = &schema.columns[i];
        if column.data.data_type() != expected.ty {
            return Err(format!(
                "Column {} is {:?} in the schema but the data is {:?}",
                expected.name,
                expected.ty,
                column.data.data_type()
            ));
        }
        if column.data.len() != total_rows {
            return Err(format!(
                "Column {} has {} rows, expected {}",
                expected.name,
                column.data.len(),
                total_rows
            ));
        }
        // null_count_range would panic on a short bitmap; reject it here instead.
        if column.validity.words.len() != Bitmap::num_words(total_rows) {
            return Err(format!(
                "Column {} bitmap has {} words, expected {}",
                expected.name,
                column.validity.words.len(),
                Bitmap::num_words(total_rows)
            ));
        }
    }
    //- No half-written files: write to path.tmp, call sync_all(), then rename it to path.
    //   A rename is atomic, so readers never see a file without its footer. This is cheap, and it fits the write-once design.
    //- Honest benchmarks: a read benchmark straight after writing measures RAM, not disk. For cold-cache numbers,
    // drop the page cache first (sync; echo 3 | sudo tee /proc/sys/vm/drop_caches), and say which kind of number you're reporting.
    let mut buffer: Vec<u8> = MAGIC.to_vec();
    let mut rg_metas: Vec<RowGroupMeta> =
        Vec::with_capacity((total_rows + ROW_GROUP_SIZE - 1) / ROW_GROUP_SIZE);
    for start_idx in (0..total_rows).step_by(ROW_GROUP_SIZE) {
        let end_idx = std::cmp::min(start_idx + ROW_GROUP_SIZE, total_rows);
        let current_batch_count = end_idx - start_idx;
        let mut chunks_meta: Vec<ChunkMetadata> = Vec::with_capacity(columns.len()); // one per column
        let len_before_write = buffer.len();
        for column in columns {
            let offset = buffer.len() as u64;
            let null_count = column.encode_range(start_idx, current_batch_count, &mut buffer);
            let chunk_length = (buffer.len() as u64 - offset) as u32;
            let zone_map = if null_count != current_batch_count as u32 {
                Some(column.zone_map_range(start_idx, current_batch_count))
            } else {
                None
            };
            chunks_meta.push(ChunkMetadata {
                chunk_length,
                offset,
                null_count,
                zone_map,
            });
        }
        let rg_meta = RowGroupMeta {
            chunks_metadata: chunks_meta,
            num_rows: current_batch_count as u32,
            total_byte_size: (buffer.len() - len_before_write) as u64,
        };
        rg_metas.push(rg_meta);
    }
    let footer = PaxFooter::new(schema.clone(), rg_metas);
    let footer_start = buffer.len();
    footer.encode(&mut buffer)?; // validates, then appends
    let footer_len = (buffer.len() - footer_start) as u32; // measured, like chunk_length
    buffer.extend_from_slice(&footer_len.to_le_bytes());
    buffer.extend_from_slice(&MAGIC);
    let tmp_path = format!("{path}.tmp");
    let mut file = File::create(&tmp_path).map_err(|e| e.to_string())?;
    file.write_all(&buffer).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    fs::rename(&tmp_path, path).map_err(|e| e.to_string())?;
    Ok(())
}

// An open PAX file: the file handle plus its decoded footer. Fields are private so
// callers can't move the file cursor or swap the footer; read through the methods.
pub struct PaxFile {
    file: File,
    footer: PaxFooter,
}

impl PaxFile {
    pub fn open(path: &str) -> Result<PaxFile, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let file_len = file.metadata().map_err(|e| e.to_string())?.len();
        // Smallest possible file: leading magic (4) + footer length (4) + trailing magic (4).
        if file_len < 12 {
            return Err(format!(
                "file is {file_len} bytes, too small for a PAX file"
            ));
        }

        // Tail: [u32 footer length][MAGIC]
        let mut tail = [0u8; 8];
        file.seek(SeekFrom::End(-8)).map_err(|e| e.to_string())?;
        file.read_exact(&mut tail).map_err(|e| e.to_string())?;

        let mut start_magic = [0u8; 4];
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        file.read_exact(&mut start_magic)
            .map_err(|e| e.to_string())?;

        if tail[4..8] != MAGIC || start_magic != MAGIC {
            return Err("file is corrupted".to_string());
        }
        let footer_len = u32::from_le_bytes(tail[0..4].try_into().unwrap());

        if footer_len as u64 > file_len - 12 {
            return Err(format!(
                "footer length {footer_len} does not fit in a {file_len}-byte file"
            ));
        }

        file.seek(SeekFrom::Start(file_len - 8 - (footer_len as u64)))
            .map_err(|e| e.to_string())?;
        let mut footer_buffer = vec![0u8; footer_len as usize];
        file.read_exact(&mut footer_buffer)
            .map_err(|e| e.to_string())?;
        let mut slice: &[u8] = &footer_buffer;
        let footer = PaxFooter::decode(&mut slice)?;
        if !slice.is_empty() {
            return Err("failure decoding the footer".to_string());
        }
        Ok(PaxFile { file, footer })
    }

    pub fn footer(&self) -> &PaxFooter {
        &self.footer
    }

    // Bytes on disk of the given columns over all row groups: what a scan of them reads.
    pub fn columns_bytes(&self, columns: &[usize]) -> u64 {
        let mut total = 0;
        for group in &self.footer.row_groups_metadata {
            for &column in columns {
                total += group.chunks_metadata[column].chunk_length as u64;
            }
        }
        total
    }

    pub fn read_chunk(&self, group: usize, column: usize) -> Result<Vector, String> {
        // Every error names the chunk, so a failure in a 160-chunk scan says which one.
        let context = |e: String| format!("reading row group {group} column {column}: {e}");

        let rg_metadata = self
            .footer
            .row_groups_metadata
            .get(group)
            .ok_or_else(|| context("row group out of range".to_string()))?;
        let chunk_metadata = rg_metadata
            .chunks_metadata
            .get(column)
            .ok_or_else(|| context("column out of range".to_string()))?;
        // The footer decoder keeps chunks_metadata and the schema the same length,
        // so this index is in range once the one above is.
        let ty = self.footer.scheme.columns[column].ty;

        // ALLOC: one buffer per chunk (~0.3–1 MB), zeroed and then overwritten right away by the read,
        // freed at the end of this function. Large, so glibc uses mmap/munmap: page faults on every
        // scan (with the decoded Vecs: ~840 per run of 7,10,11,12, ~39% of its time in the kernel).
        // Reusing one buffer avoids it.
        let mut chunk_buffer = vec![0u8; chunk_metadata.chunk_length as usize];
        self.file
            .read_exact_at(&mut chunk_buffer, chunk_metadata.offset)
            .map_err(|e| context(e.to_string()))?;

        let mut slice: &[u8] = &chunk_buffer;
        let vector = Vector::decode(
            &mut slice,
            ty,
            rg_metadata.num_rows as usize,
            chunk_metadata.null_count,
        )
        .map_err(context)?;
        // chunk_length and the data must agree: leftover bytes mean one of them is wrong.
        if !slice.is_empty() {
            return Err(context(format!(
                "{} bytes left over after decoding",
                slice.len()
            )));
        }
        Ok(vector)
    }
}

// Lets Scan read a PAX file. Everything except read_row_group comes from the footer, already in memory.
impl TableSource for PaxFile {
    // How many row groups the footer lists.
    fn num_row_groups(&self) -> usize {
        self.footer.row_groups_metadata.len()
    }

    // Rows in group `group`, from the footer (u32 on disk, usize in memory).
    // An out-of-range group is a caller bug, so indexing may panic.
    fn row_group_num_rows(&self, group: usize) -> usize {
        self.footer.row_groups_metadata[group].num_rows as usize
    }

    // One read_chunk per requested column, in the order asked; columns not listed are never read.
    // read_chunk already checks the indexes and adds context to errors.
    fn read_row_group(&self, group: usize, columns: &[usize]) -> Result<Vec<Vector>, String> {
        let group_num = self.num_row_groups();
        if group >= group_num {
            return Err(format!(
                "row group {group} out of range: file has {group_num}"
            ));
        }
        columns
            .iter()
            .map(|&column| self.read_chunk(group, column))
            .collect()
    }

    // False only when a zone map proves no row of the group can pass some range. Anything
    // uncertain (no answer from compare, unknown column) counts as "may match": skipping
    // wrongly loses rows, keeping wrongly only costs a read.
    fn may_match(&self, rg: usize, pushed_filters: &[ColumnRange]) -> bool {
        let chunks = &self.footer.row_groups_metadata[rg].chunks_metadata;
        for range in pushed_filters {
            let Some(chunk) = chunks.get(range.column) else {
                continue; // unknown column: can't tell
            };
            // All NULL: a comparison with NULL is never true, so no row can pass.
            let Some(zm) = &chunk.zone_map else {
                return false;
            };
            // e.g. price > 20 AND price < 300: skip if max <= 20 or min >= 300
            let lower_bound_cannot_match = match &range.low {
                Bound::Included(low) => {
                    // zm.max < low
                    matches!(zm.max.compare(low), Some(Ordering::Less))
                }
                Bound::Excluded(low) => {
                    // zm.max <= low
                    matches!(zm.max.compare(low), Some(Ordering::Less | Ordering::Equal))
                }
                Bound::Unbounded => false, // no limit can't rule anything out
            };

            if lower_bound_cannot_match {
                return false;
            }

            let upper_bound_cannot_match = match &range.high {
                Bound::Included(high) => {
                    // zm.min > high
                    matches!(zm.min.compare(high), Some(Ordering::Greater))
                }
                Bound::Excluded(high) => {
                    // zm.min >= high
                    matches!(
                        zm.min.compare(high),
                        Some(Ordering::Greater | Ordering::Equal)
                    )
                }
                Bound::Unbounded => false,
            };
            if upper_bound_cannot_match {
                return false;
            }
        }

        // If we made it through all ranges without returning false, it may match
        true
    }

    fn read_rows(&self, rg: usize, column: usize, rows: &[u16]) -> Result<Vector, String> {
        let context = |e: String| format!("reading row group {rg} column {column}: {e}");

        let rg_metadata = self
            .footer
            .row_groups_metadata
            .get(rg)
            .ok_or_else(|| context("row group out of range".to_string()))?;
        let chunk_metadata = rg_metadata
            .chunks_metadata
            .get(column)
            .ok_or_else(|| context("column out of range".to_string()))?;
        let ty = self.footer.scheme.columns[column].ty;
        if ty != DataType::Float64 {
            return Ok(self.read_chunk(rg, column)?.take_rows(rows));
        }
        let mut chunk_buffer = vec![0u8; chunk_metadata.chunk_length as usize];
        self.file
            .read_exact_at(&mut chunk_buffer, chunk_metadata.offset)
            .map_err(|e| context(e.to_string()))?;
        let mut slice: &[u8] = &chunk_buffer;
        let num_rows = rg_metadata.num_rows as usize;
        let bitmap = if chunk_metadata.null_count > 0 {
            let bitmap = Bitmap::decode(&mut slice, num_rows).map_err(context)?;
            // The footer and the chunk must agree, as Vector::decode checks for read_chunk.
            if bitmap.null_count(num_rows) != chunk_metadata.null_count as usize {
                return Err(context(
                    "chunk null count does not match the footer".to_string(),
                ));
            }
            Some(bitmap)
        } else {
            None
        };
        if slice.len() != 8 * num_rows {
            return Err(context("corrupted file".to_string()));
        }

        let mut data: Vec<f64> = Vec::with_capacity(rows.len());
        for &r in rows {
            let at = 8 * r as usize;
            data.push(f64::from_le_bytes(slice[at..at + 8].try_into().unwrap()));
        }
        let validity = match bitmap {
            Some(bm) => {
                let mut out = Bitmap::all_valid(rows.len());
                for (i, &r) in rows.iter().enumerate() {
                    if !bm.is_valid(r as usize) {
                        out.set_null(i);
                    }
                }
                out
            }
            None => Bitmap::all_valid(rows.len()),
        };
        Ok(Vector {
            data: VectorData::Float64(data),
            validity,
        })
    }
}
