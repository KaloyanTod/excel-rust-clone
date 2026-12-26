//! Chunks: schema 2 stores cells by column with a text palette; schema 1 still decodes.

use spreadsheet_core::ChunkBuilder;

use super::*;

/// Row-oriented chunks with text and numbers only. Still decoded.
const CHUNK_SCHEMA_V1: u16 = 1;

/// Column-oriented chunks with a text palette. Written from now on.
const CHUNK_SCHEMA_VERSION: u16 = 2;

/// Kind tag of a number.
const KIND_NUMBER: u8 = 0;

/// Kind tag of text.
const KIND_TEXT: u8 = 1;

/// Kind tag of a boolean.
const KIND_BOOL: u8 = 2;

/// Kind tag of an error value.
const KIND_ERROR: u8 = 3;

/// Leading field shared by every chunk version.
#[derive(Debug, Deserialize)]
struct ChunkHeader {
    schema_version: u16,
}

/// One section per used column, in column order, plus a palette holding
/// each distinct text once (in order of first appearance).
#[derive(Debug, Serialize, Deserialize)]
struct PersistedChunkV2 {
    schema_version: u16,
    texts: Vec<String>,
    columns: Vec<ColumnSectionV2>,
}

/// One column of a chunk. `kinds` says for each filled row which of the lists
/// below holds its value; each list is in row order.
#[derive(Debug, Serialize, Deserialize)]
struct ColumnSectionV2 {
    local_column: u32,
    /// The first populated row, then the gap to each following one.
    row_deltas: Vec<u32>,
    /// One tag per populated row: 0 number, 1 text, 2 boolean, 3 error.
    kinds: Vec<u8>,
    /// Number cells, in row order.
    numbers: Vec<f64>,
    /// Palette indices of text cells, in row order.
    texts: Vec<u32>,
    /// One bit per boolean cell, least significant bit first.
    booleans: Vec<u8>,
    /// Error codes ([`ErrorKind::code`]) of error cells, in row order.
    errors: Vec<u8>,
}

/// Schema 1: every cell with its own position.
#[derive(Debug, Serialize, Deserialize)]
struct PersistedChunkV1 {
    schema_version: u16,
    cells: Vec<PersistedCellV1>,
}

/// One cell of schema 1.
#[derive(Debug, Serialize, Deserialize)]
struct PersistedCellV1 {
    local_row: u32,
    local_column: u32,
    value: PersistedCellValueV1,
}

/// The two kinds of value schema 1 knew.
#[derive(Debug, Serialize, Deserialize)]
enum PersistedCellValueV1 {
    Text(String),
    Number(f64),
}

/// Deterministically serializes and compresses one sparse decoded chunk in
/// the current column-oriented schema.
pub fn encode_chunk(shape: ChunkShape, chunk: &DecodedChunk) -> Result<Vec<u8>, StorageError> {
    validate_shape(shape).map_err(StorageError::Codec)?;
    chunk
        .validate_for_shape(shape)
        .map_err(|error| StorageError::Codec(error.to_string()))?;

    // Cells arrive in row order within each column.
    let mut by_column = BTreeMap::<u32, Vec<(u32, &CellValue)>>::new();
    for (local, cell) in chunk.iter() {
        by_column
            .entry(local.column)
            .or_default()
            .push((local.row, &cell.value));
    }
    let mut palette = HashMap::<&str, u32>::new();
    let mut texts = Vec::<String>::new();
    let mut columns = Vec::with_capacity(by_column.len());
    for (local_column, cells) in by_column {
        let mut section = ColumnSectionV2 {
            local_column,
            row_deltas: Vec::with_capacity(cells.len()),
            kinds: Vec::with_capacity(cells.len()),
            numbers: Vec::new(),
            texts: Vec::new(),
            booleans: Vec::new(),
            errors: Vec::new(),
        };
        let mut previous_row = None;
        let mut boolean_count = 0_usize;
        for (row, value) in cells {
            section
                .row_deltas
                .push(previous_row.map_or(row, |previous| row - previous));
            previous_row = Some(row);
            match value {
                CellValue::Number(number) => {
                    section.kinds.push(KIND_NUMBER);
                    // Rust equality treats negative and positive zero as equal;
                    // canonicalize their otherwise different IEEE bit patterns.
                    section
                        .numbers
                        .push(if *number == 0.0 { 0.0 } else { *number });
                }
                CellValue::Text(text) => {
                    section.kinds.push(KIND_TEXT);
                    let index = *palette.entry(text.as_str()).or_insert_with(|| {
                        texts.push(text.clone());
                        u32::try_from(texts.len() - 1).expect("a chunk holds fewer than 2^32 cells")
                    });
                    section.texts.push(index);
                }
                CellValue::Bool(flag) => {
                    section.kinds.push(KIND_BOOL);
                    if boolean_count.is_multiple_of(8) {
                        section.booleans.push(0);
                    }
                    if *flag && let Some(byte) = section.booleans.last_mut() {
                        *byte |= 1 << (boolean_count % 8);
                    }
                    boolean_count += 1;
                }
                CellValue::Error(kind) => {
                    section.kinds.push(KIND_ERROR);
                    section.errors.push(kind.code());
                }
            }
        }
        columns.push(section);
    }

    let postcard = postcard::to_allocvec(&PersistedChunkV2 {
        schema_version: CHUNK_SCHEMA_VERSION,
        texts,
        columns,
    })
    .map_err(|error| StorageError::Codec(error.to_string()))?;
    if postcard.len() > DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES {
        return Err(StorageError::Compression(format!(
            "postcard chunk length {} exceeds configured format limit {DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES}",
            postcard.len()
        )));
    }
    Ok(lz4_flex::compress_prepend_size(&postcard))
}

/// Decompresses and decodes one chunk with the default allocation guard.
pub fn decode_chunk(
    key: ChunkKey,
    shape: ChunkShape,
    bytes: &[u8],
) -> Result<DecodedChunk, StorageError> {
    decode_chunk_with_config(key, shape, bytes, CodecConfig::default())
}

/// Decompresses and decodes one chunk with an explicit allocation guard.
pub fn decode_chunk_with_config(
    key: ChunkKey,
    shape: ChunkShape,
    bytes: &[u8],
    config: CodecConfig,
) -> Result<DecodedChunk, StorageError> {
    validate_shape(shape).map_err(|reason| corrupt_chunk(key, reason))?;
    let maximum = shape.maximum_key();
    if key.row_block > maximum.row_block || key.column_block > maximum.column_block {
        return Err(corrupt_chunk(
            key,
            "chunk key is outside the representable coordinate space",
        ));
    }
    let size_bytes: [u8; 4] = bytes
        .get(..4)
        .ok_or_else(|| corrupt_chunk(key, "missing LZ4 size header"))?
        .try_into()
        .map_err(|_| corrupt_chunk(key, "invalid LZ4 size header"))?;
    let declared_size = usize::try_from(u32::from_le_bytes(size_bytes))
        .map_err(|_| corrupt_chunk(key, "decoded length does not fit this platform"))?;
    if declared_size > config.max_decompressed_chunk_bytes {
        return Err(corrupt_chunk(
            key,
            format!(
                "declared decoded length {declared_size} exceeds limit {}",
                config.max_decompressed_chunk_bytes
            ),
        ));
    }

    let compressed = bytes
        .get(4..)
        .ok_or_else(|| corrupt_chunk(key, "missing LZ4 block data"))?;
    let mut postcard = vec![0_u8; declared_size];
    let written = lz4_flex::block::decompress_into(compressed, &mut postcard)
        .map_err(|error| corrupt_chunk(key, format!("malformed LZ4 data: {error}")))?;
    if written != declared_size {
        return Err(corrupt_chunk(
            key,
            format!(
                "LZ4 header declares {declared_size} decoded bytes but block produced {written}"
            ),
        ));
    }
    let malformed =
        |error: postcard::Error| corrupt_chunk(key, format!("malformed postcard data: {error}"));
    let header: ChunkHeader = postcard::from_bytes(&postcard).map_err(malformed)?;
    match header.schema_version {
        CHUNK_SCHEMA_V1 => decode_chunk_v1(
            key,
            shape,
            postcard::from_bytes(&postcard).map_err(malformed)?,
        ),
        CHUNK_SCHEMA_VERSION => decode_chunk_v2(
            key,
            shape,
            postcard::from_bytes(&postcard).map_err(malformed)?,
        ),
        found => Err(corrupt_chunk(
            key,
            format!(
                "unsupported schema version {found}; supported version is {CHUNK_SCHEMA_VERSION}"
            ),
        )),
    }
}

/// Rebuilds a schema 1 chunk, refusing positions outside the shape and duplicates.
fn decode_chunk_v1(
    key: ChunkKey,
    shape: ChunkShape,
    dto: PersistedChunkV1,
) -> Result<DecodedChunk, StorageError> {
    let capacity = u64::from(shape.rows) * u64::from(shape.columns);
    let cell_count = u64::try_from(dto.cells.len())
        .map_err(|_| corrupt_chunk(key, "cell record count does not fit u64"))?;
    if cell_count > capacity {
        return Err(corrupt_chunk(
            key,
            format!("{cell_count} cell records exceed logical capacity {capacity}"),
        ));
    }

    let mut seen = HashSet::with_capacity(dto.cells.len());
    let mut chunk = DecodedChunk::default();
    for persisted in dto.cells {
        let local = LocalCellPosition::new(persisted.local_row, persisted.local_column);
        if !shape.contains_local(local) {
            return Err(corrupt_chunk(
                key,
                format!("local position {local:?} is outside shape {shape:?}"),
            ));
        }
        shape.global_id(key, local).map_err(|error| {
            corrupt_chunk(
                key,
                format!("local position {local:?} exceeds the coordinate boundary: {error}"),
            )
        })?;
        if !seen.insert(local) {
            return Err(corrupt_chunk(
                key,
                format!("duplicate local position {local:?}"),
            ));
        }
        let value = match persisted.value {
            PersistedCellValueV1::Text(text) => CellValue::Text(text),
            PersistedCellValueV1::Number(number) => CellValue::Number(number),
        };
        let _ = chunk.set_cell(local, Cell::new(value));
    }
    Ok(chunk)
}

/// Rebuilds a schema 2 chunk. Everything is checked before it is used: columns
/// and rows ascend and lie inside the shape, every list has the length its
/// kinds ask for, and palette indices and error codes exist.
fn decode_chunk_v2(
    key: ChunkKey,
    shape: ChunkShape,
    dto: PersistedChunkV2,
) -> Result<DecodedChunk, StorageError> {
    let PersistedChunkV2 { texts, columns, .. } = dto;
    let mut chunk = ChunkBuilder::default();
    let mut previous_column = None;
    let mut farthest = None::<LocalCellPosition>;
    for section in columns {
        let column = section.local_column;
        if column >= shape.columns {
            return Err(corrupt_chunk(
                key,
                format!("column section {column} is outside shape {shape:?}"),
            ));
        }
        if previous_column.is_some_and(|previous| column <= previous) {
            return Err(corrupt_chunk(
                key,
                "column sections must be strictly increasing",
            ));
        }
        previous_column = Some(column);
        if section.row_deltas.is_empty() {
            return Err(corrupt_chunk(
                key,
                format!("column section {column} is empty"),
            ));
        }
        if section.kinds.len() != section.row_deltas.len() {
            return Err(corrupt_chunk(
                key,
                format!("column {column} has a kind count that does not match its rows"),
            ));
        }
        let mut counts = [0_usize; 4];
        for kind in &section.kinds {
            let slot = counts.get_mut(usize::from(*kind)).ok_or_else(|| {
                corrupt_chunk(key, format!("column {column} has unknown cell kind {kind}"))
            })?;
            *slot += 1;
        }
        if counts[usize::from(KIND_NUMBER)] != section.numbers.len()
            || counts[usize::from(KIND_TEXT)] != section.texts.len()
            || counts[usize::from(KIND_BOOL)].div_ceil(8) != section.booleans.len()
            || counts[usize::from(KIND_ERROR)] != section.errors.len()
        {
            return Err(corrupt_chunk(
                key,
                format!("column {column} has value arrays that do not match its kinds"),
            ));
        }

        let mut numbers = section.numbers.into_iter();
        let mut text_indices = section.texts.into_iter();
        let mut errors = section.errors.into_iter();
        let mut boolean_index = 0_usize;
        let mut row = None::<u32>;
        for (delta, kind) in section.row_deltas.into_iter().zip(section.kinds) {
            let next = match row {
                None => delta,
                Some(_) if delta == 0 => {
                    return Err(corrupt_chunk(key, format!("column {column} repeats a row")));
                }
                Some(previous) => previous
                    .checked_add(delta)
                    .ok_or_else(|| corrupt_chunk(key, "row offset overflows"))?,
            };
            if next >= shape.rows {
                return Err(corrupt_chunk(
                    key,
                    format!("row {next} of column {column} is outside shape {shape:?}"),
                ));
            }
            row = Some(next);
            let value = match kind {
                KIND_NUMBER => CellValue::Number(numbers.next().unwrap_or_default()),
                KIND_TEXT => {
                    let index = text_indices.next().unwrap_or(u32::MAX);
                    let text = usize::try_from(index)
                        .ok()
                        .and_then(|index| texts.get(index))
                        .ok_or_else(|| {
                            corrupt_chunk(key, format!("text index {index} is outside the palette"))
                        })?;
                    CellValue::Text(text.clone())
                }
                KIND_BOOL => {
                    let byte = section.booleans[boolean_index / 8];
                    let flag = byte & (1 << (boolean_index % 8)) != 0;
                    boolean_index += 1;
                    CellValue::Bool(flag)
                }
                _ => {
                    let code = errors.next().unwrap_or(0);
                    CellValue::Error(
                        ErrorKind::from_code(code).ok_or_else(|| {
                            corrupt_chunk(key, format!("unknown error code {code}"))
                        })?,
                    )
                }
            };
            let local = LocalCellPosition::new(next, column);
            chunk.push(local, Cell::new(value));
            farthest = Some(LocalCellPosition::new(
                farthest.map_or(next, |far| far.row.max(next)),
                column,
            ));
        }
    }
    if let Some(local) = farthest {
        shape.global_id(key, local).map_err(|error| {
            corrupt_chunk(
                key,
                format!("local position {local:?} exceeds the coordinate boundary: {error}"),
            )
        })?;
    }
    Ok(chunk.finish())
}

/// The error for a chunk whose bytes make no sense.
fn corrupt_chunk(key: ChunkKey, reason: impl Into<String>) -> StorageError {
    StorageError::CorruptChunk {
        key,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StorageError;
    use spreadsheet_core::{
        Cell, CellValue, ChunkKey, ChunkShape, DecodedChunk, LocalCellPosition,
    };

    fn encoded_dto(dto: &PersistedChunkV1) -> Vec<u8> {
        let postcard = postcard::to_allocvec(dto).expect("test DTO serializes");
        lz4_flex::compress_prepend_size(&postcard)
    }

    #[test]
    fn equal_chunks_encode_to_identical_bytes_in_any_insertion_order() {
        let shape = ChunkShape::default();
        let mut first = DecodedChunk::default();
        let mut second = DecodedChunk::default();
        let a = (
            LocalCellPosition::new(12, 2),
            Cell::new(CellValue::Number(4.5)),
        );
        let b = (
            LocalCellPosition::new(1, 9),
            Cell::new(CellValue::Text("Unicode: Привет 🌍".to_owned())),
        );
        let _ = first.set_cell(a.0, a.1.clone());
        let _ = first.set_cell(b.0, b.1.clone());
        let _ = second.set_cell(b.0, b.1);
        let _ = second.set_cell(a.0, a.1);

        assert_eq!(encode_chunk(shape, &first), encode_chunk(shape, &second));

        let mut positive_zero = DecodedChunk::default();
        let mut negative_zero = DecodedChunk::default();
        let local = LocalCellPosition::new(0, 0);
        let _ = positive_zero.set_cell(local, Cell::new(CellValue::Number(0.0)));
        let _ = negative_zero.set_cell(local, Cell::new(CellValue::Number(-0.0)));
        assert_eq!(positive_zero, negative_zero);
        assert_eq!(
            encode_chunk(shape, &positive_zero),
            encode_chunk(shape, &negative_zero)
        );
    }

    #[test]
    fn chunks_round_trip_text_numbers_unicode_and_empty() {
        let key = ChunkKey::new(4, 7);
        let shape = ChunkShape::default();
        let mut chunk = DecodedChunk::default();
        let _ = chunk.set_cell(
            LocalCellPosition::new(0, 0),
            Cell::new(CellValue::Text("hello 🦀".to_owned())),
        );
        let _ = chunk.set_cell(
            LocalCellPosition::new(4095, 63),
            Cell::new(CellValue::Number(-123.25)),
        );
        let encoded = encode_chunk(shape, &chunk).expect("chunk encodes");
        let postcard = lz4_flex::decompress_size_prepended(&encoded).expect("valid LZ4");
        let dto: PersistedChunkV2 =
            postcard::from_bytes(&postcard).expect("valid persisted chunk DTO");
        assert_eq!(dto.columns.len(), 2);
        assert_eq!(decode_chunk(key, shape, &encoded), Ok(chunk));

        let empty = DecodedChunk::default();
        let encoded = encode_chunk(shape, &empty).expect("empty chunk encodes");
        assert_eq!(decode_chunk(key, shape, &encoded), Ok(empty));
    }

    fn encoded_v2(dto: &PersistedChunkV2) -> Vec<u8> {
        let postcard = postcard::to_allocvec(dto).expect("test DTO serializes");
        lz4_flex::compress_prepend_size(&postcard)
    }

    fn decoded_dto(chunk: &DecodedChunk) -> PersistedChunkV2 {
        let encoded = encode_chunk(ChunkShape::default(), chunk).expect("chunk encodes");
        let postcard = lz4_flex::decompress_size_prepended(&encoded).expect("valid LZ4");
        postcard::from_bytes(&postcard).expect("schema 2 DTO")
    }

    #[test]
    fn schema_2_round_trips_every_value_type_with_a_text_palette() {
        let key = ChunkKey::new(2, 5);
        let shape = ChunkShape::default();
        let chunk = mixed_chunk();
        let encoded = encode_chunk(shape, &chunk).expect("chunk encodes");
        assert_eq!(decode_chunk(key, shape, &encoded), Ok(chunk.clone()));

        let dto = decoded_dto(&chunk);
        assert_eq!(dto.schema_version, CHUNK_SCHEMA_VERSION);
        assert_eq!(
            dto.texts,
            ["region", "Пример 🌍"],
            "repeated text is stored once"
        );
        let columns = dto
            .columns
            .iter()
            .map(|section| section.local_column)
            .collect::<Vec<_>>();
        assert_eq!(columns, [0, 3, 63]);
        assert_eq!(
            dto.columns[1].numbers,
            [1.5, 0.0],
            "negative zero is canonical"
        );
        assert_eq!(dto.columns[1].booleans, [0b101]);
    }

    /// The file format depends on these bytes. Only a new `lz4_flex` that
    /// compresses differently may change them without a new schema version.
    #[test]
    fn encoded_bytes_match_files_already_written() {
        let filled = |cells: &mut dyn Iterator<Item = (u32, u32, CellValue)>| {
            let mut chunk = DecodedChunk::default();
            for (row, column, value) in cells {
                let _ = chunk.set_cell(LocalCellPosition::new(row, column), Cell::new(value));
            }
            chunk
        };
        let dense = filled(&mut (0..4096).flat_map(|row| {
            (0..64).map(move |column| {
                let value = f64::from(row * 64 + column) / 4.0 - 1000.0;
                (row, column, CellValue::Number(value))
            })
        }));
        // 1,777 is coprime to the chunk's 262,144 cells, so no cell repeats.
        let sparse = filled(&mut (0..2_000_u32).map(|index| {
            let slot = index * 1_777 % 262_144;
            let value = match index % 5 {
                0 => CellValue::Text(format!("label {}", index % 40)),
                1 => CellValue::Bool(index % 3 == 0),
                2 => CellValue::Error(ErrorKind::ALL[index as usize % 10]),
                _ => CellValue::Number(f64::from(index) * 0.37),
            };
            (slot / 64, slot % 64, value)
        }));
        // Row by row, "b" comes first; column by column, "a" does.
        let palette = filled(
            &mut [
                (0, 1, "b"),
                (1, 0, "a"),
                (2, 1, "a"),
                (2, 0, "c"),
                (3, 2, "b"),
            ]
            .into_iter()
            .map(|(row, column, text)| (row, column, CellValue::Text(text.to_owned()))),
        );
        assert_eq!(decoded_dto(&palette).texts, ["a", "c", "b"]);

        // FNV-1a: the standard library's hashers may change between releases.
        let fingerprint = |chunk: &DecodedChunk| {
            let bytes = encode_chunk(ChunkShape::default(), chunk).expect("chunk encodes");
            let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
            });
            (bytes.len(), hash)
        };
        assert_eq!(
            [
                fingerprint(&DecodedChunk::default()),
                fingerprint(&palette),
                fingerprint(&mixed_chunk()),
                fingerprint(&sparse),
                fingerprint(&dense),
            ],
            [
                (8, 0xb570_0acb_534c_e1c0),
                (49, 0x55fd_4c97_ddbb_4665),
                (94, 0xd1f6_5687_2b02_a56b),
                (5956, 0x737e_bb8c_332b_d5e0),
                (1_054_963, 0x0a49_7f18_653f_5e8a),
            ]
        );
    }

    #[test]
    fn schema_1_chunks_still_decode() {
        let key = ChunkKey::new(0, 0);
        let legacy = PersistedChunkV1 {
            schema_version: CHUNK_SCHEMA_V1,
            cells: vec![
                PersistedCellV1 {
                    local_row: 3,
                    local_column: 1,
                    value: PersistedCellValueV1::Text("old".to_owned()),
                },
                PersistedCellV1 {
                    local_row: 0,
                    local_column: 0,
                    value: PersistedCellValueV1::Number(2.0),
                },
            ],
        };
        let decoded = decode_chunk(key, ChunkShape::default(), &encoded_dto(&legacy))
            .expect("schema 1 decodes");
        assert_eq!(
            decoded.cell(LocalCellPosition::new(3, 1)),
            Some(&Cell::new(CellValue::Text("old".to_owned())))
        );
        assert_eq!(decoded.len(), 2);
    }

    #[test]
    fn corrupt_column_sections_are_typed_corruption() {
        let key = ChunkKey::new(0, 0);
        let shape = ChunkShape::default();
        let good = decoded_dto(&mixed_chunk());
        type Corruption = Box<dyn Fn(&mut PersistedChunkV2)>;
        let cases: Vec<(&str, Corruption)> = vec![
            (
                "missing number",
                Box::new(|dto| {
                    dto.columns[1].numbers.pop();
                }),
            ),
            ("text index", Box::new(|dto| dto.columns[0].texts[0] = 9)),
            (
                "repeated row",
                Box::new(|dto| dto.columns[0].row_deltas[1] = 0),
            ),
            (
                "row past the shape",
                Box::new(|dto| dto.columns[2].row_deltas[0] = 4096),
            ),
            (
                "column past the shape",
                Box::new(|dto| dto.columns[2].local_column = 64),
            ),
            (
                "columns out of order",
                Box::new(|dto| dto.columns.swap(0, 1)),
            ),
            (
                "empty section",
                Box::new(|dto| {
                    let section = &mut dto.columns[2];
                    section.row_deltas.clear();
                    section.kinds.clear();
                    section.errors.clear();
                }),
            ),
            ("unknown kind", Box::new(|dto| dto.columns[0].kinds[0] = 9)),
            (
                "unknown error",
                Box::new(|dto| dto.columns[2].errors[0] = 0),
            ),
            (
                "missing boolean bits",
                Box::new(|dto| dto.columns[1].booleans.clear()),
            ),
        ];
        for (name, corrupt) in cases {
            let mut dto = PersistedChunkV2 {
                schema_version: good.schema_version,
                texts: good.texts.clone(),
                columns: good
                    .columns
                    .iter()
                    .map(|section| ColumnSectionV2 {
                        local_column: section.local_column,
                        row_deltas: section.row_deltas.clone(),
                        kinds: section.kinds.clone(),
                        numbers: section.numbers.clone(),
                        texts: section.texts.clone(),
                        booleans: section.booleans.clone(),
                        errors: section.errors.clone(),
                    })
                    .collect(),
            };
            corrupt(&mut dto);
            assert!(
                matches!(
                    decode_chunk(key, shape, &encoded_v2(&dto)),
                    Err(StorageError::CorruptChunk { .. })
                ),
                "{name} must be reported as corruption"
            );
        }
    }

    #[test]
    fn malformed_compression_and_postcard_are_typed_corruption() {
        let key = ChunkKey::new(1, 2);
        let malformed_lz4 = [1, 0, 0, 0, 0xff];
        assert!(matches!(
            decode_chunk(key, ChunkShape::default(), &malformed_lz4),
            Err(StorageError::CorruptChunk { key: found, .. }) if found == key
        ));

        let malformed_postcard = lz4_flex::compress_prepend_size(&[0xff, 0xff]);
        assert!(matches!(
            decode_chunk(key, ChunkShape::default(), &malformed_postcard),
            Err(StorageError::CorruptChunk { .. })
        ));
    }

    #[test]
    fn duplicate_and_out_of_range_cells_are_rejected() {
        let key = ChunkKey::new(0, 0);
        let value = || PersistedCellValueV1::Text("x".to_owned());
        let duplicate = PersistedChunkV1 {
            schema_version: CHUNK_SCHEMA_V1,
            cells: vec![
                PersistedCellV1 {
                    local_row: 1,
                    local_column: 2,
                    value: value(),
                },
                PersistedCellV1 {
                    local_row: 1,
                    local_column: 2,
                    value: value(),
                },
            ],
        };
        assert!(matches!(
            decode_chunk(key, ChunkShape::default(), &encoded_dto(&duplicate)),
            Err(StorageError::CorruptChunk { reason, .. }) if reason.contains("duplicate")
        ));

        let out_of_range = PersistedChunkV1 {
            schema_version: CHUNK_SCHEMA_V1,
            cells: vec![PersistedCellV1 {
                local_row: 4096,
                local_column: 0,
                value: value(),
            }],
        };
        assert!(matches!(
            decode_chunk(key, ChunkShape::default(), &encoded_dto(&out_of_range)),
            Err(StorageError::CorruptChunk { reason, .. }) if reason.contains("outside")
        ));

        let shape = ChunkShape::default();
        let boundary_padding = PersistedChunkV1 {
            schema_version: CHUNK_SCHEMA_V1,
            cells: vec![PersistedCellV1 {
                local_row: shape.rows - 1,
                local_column: shape.columns - 1,
                value: value(),
            }],
        };
        assert!(matches!(
            decode_chunk(
                shape.maximum_key(),
                shape,
                &encoded_dto(&boundary_padding),
            ),
            Err(StorageError::CorruptChunk { reason, .. })
                if reason.contains("coordinate boundary")
        ));
    }

    #[test]
    fn unsupported_schema_and_impossible_record_count_are_rejected() {
        let key = ChunkKey::new(3, 4);
        let unsupported = PersistedChunkV1 {
            schema_version: CHUNK_SCHEMA_VERSION + 1,
            cells: Vec::new(),
        };
        assert!(matches!(
            decode_chunk(key, ChunkShape::default(), &encoded_dto(&unsupported)),
            Err(StorageError::CorruptChunk { reason, .. }) if reason.contains("unsupported schema")
        ));

        let too_many = PersistedChunkV1 {
            schema_version: CHUNK_SCHEMA_V1,
            cells: vec![
                PersistedCellV1 {
                    local_row: 0,
                    local_column: 0,
                    value: PersistedCellValueV1::Number(1.0),
                },
                PersistedCellV1 {
                    local_row: 0,
                    local_column: 0,
                    value: PersistedCellValueV1::Number(2.0),
                },
            ],
        };
        let one_cell_shape = ChunkShape::new(1, 1).expect("valid test shape");
        assert!(matches!(
            decode_chunk(key, one_cell_shape, &encoded_dto(&too_many)),
            Err(StorageError::CorruptChunk { reason, .. }) if reason.contains("logical capacity")
        ));
    }

    #[test]
    fn decompression_size_guard_runs_before_allocation() {
        let key = ChunkKey::new(0, 0);
        let bytes = 65_u32.to_le_bytes();
        let result = decode_chunk_with_config(
            key,
            ChunkShape::default(),
            &bytes,
            CodecConfig {
                max_decompressed_chunk_bytes: 64,
            },
        );
        assert!(matches!(
            result,
            Err(StorageError::CorruptChunk { reason, .. }) if reason.contains("exceeds limit")
        ));
    }
}
