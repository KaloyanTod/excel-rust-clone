//! Versioned deterministic persistence DTOs and guarded chunk compression.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use spreadsheet_core::{
    AxisLayout, AxisMap, AxisRun, Cell, CellPosition, CellValue, ChunkKey, ChunkShape,
    ChunkSummary, DecodedChunk, IdRange, LocalCellPosition, SHEET_COLUMNS, SHEET_ROWS,
};

use crate::{StorageError, WorkbookMetadataSnapshot};

const METADATA_SCHEMA_VERSION: u32 = 2;
const CHUNK_SCHEMA_VERSION: u16 = 1;
const CHUNK_SUMMARY_VERSION: u8 = 1;
const CHUNK_SUMMARY_BYTES: usize = 21;

/// Default upper bound for one decoded postcard chunk payload (256 MiB).
pub const DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES: usize = 256 * 1024 * 1024;

/// Defensive codec limits applied before allocating decompression output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecConfig {
    /// Largest accepted size from an LZ4 prepended-size header.
    pub max_decompressed_chunk_bytes: usize,
}

impl Default for CodecConfig {
    fn default() -> Self {
        Self {
            max_decompressed_chunk_bytes: DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES,
        }
    }
}

/// Leading field shared by every metadata version.
#[derive(Debug, Deserialize)]
struct MetadataHeader {
    schema_version: u32,
}

/// Workbooks written before rows and columns had permanent IDs.
#[derive(Debug, Serialize, Deserialize)]
struct WorkbookMetadataV1 {
    schema_version: u32,
    chunk_rows: u32,
    chunk_columns: u32,
    active_row: u64,
    active_column: u64,
    populated_cell_count: u64,
    default_row_height: f32,
    default_column_width: f32,
    row_height_overrides: Vec<(u64, f32)>,
    column_width_overrides: Vec<(u64, f32)>,
}

/// Adds the row and column maps (runs of `(length, first ID)`) and the
/// detached ID ranges (`(first ID, length)`). Custom sizes are keyed by ID.
#[derive(Debug, Serialize, Deserialize)]
struct WorkbookMetadataV2 {
    schema_version: u32,
    chunk_rows: u32,
    chunk_columns: u32,
    active_row: u64,
    active_column: u64,
    populated_cell_count: u64,
    default_row_height: f32,
    default_column_width: f32,
    row_height_overrides: Vec<(u64, f32)>,
    column_width_overrides: Vec<(u64, f32)>,
    row_runs: Vec<(u64, u64)>,
    row_next_fresh_id: u64,
    column_runs: Vec<(u64, u64)>,
    column_next_fresh_id: u64,
    detached_rows: Vec<(u64, u64)>,
    detached_columns: Vec<(u64, u64)>,
}

impl WorkbookMetadataV2 {
    fn from_snapshot(metadata: &WorkbookMetadataSnapshot) -> Self {
        let mut row_height_overrides = metadata.row_height_overrides.clone();
        let mut column_width_overrides = metadata.column_width_overrides.clone();
        row_height_overrides.sort_by_key(|(index, _)| *index);
        column_width_overrides.sort_by_key(|(index, _)| *index);
        let runs = |layout: &AxisLayout| {
            layout
                .runs
                .iter()
                .map(|run| (run.len, run.first_id))
                .collect::<Vec<_>>()
        };
        let ranges = |ranges: &[IdRange]| {
            let mut pairs = ranges
                .iter()
                .map(|range| (range.first, range.len))
                .collect::<Vec<_>>();
            pairs.sort_unstable();
            pairs
        };
        Self {
            schema_version: METADATA_SCHEMA_VERSION,
            chunk_rows: metadata.chunk_shape.rows,
            chunk_columns: metadata.chunk_shape.columns,
            active_row: metadata.active_cell.row,
            active_column: metadata.active_cell.column,
            populated_cell_count: metadata.populated_cell_count,
            default_row_height: metadata.default_row_height,
            default_column_width: metadata.default_column_width,
            row_height_overrides,
            column_width_overrides,
            row_runs: runs(&metadata.row_layout),
            row_next_fresh_id: metadata.row_layout.next_fresh_id,
            column_runs: runs(&metadata.column_layout),
            column_next_fresh_id: metadata.column_layout.next_fresh_id,
            detached_rows: ranges(&metadata.detached_rows),
            detached_columns: ranges(&metadata.detached_columns),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedChunkV1 {
    schema_version: u16,
    cells: Vec<PersistedCellV1>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedCellV1 {
    local_row: u32,
    local_column: u32,
    value: PersistedCellValueV1,
}

#[derive(Debug, Serialize, Deserialize)]
enum PersistedCellValueV1 {
    Text(String),
    Number(f64),
}

/// Serializes metadata through the current stable DTO, sorting sparse
/// overrides and validating the row and column maps.
pub fn encode_metadata(metadata: &WorkbookMetadataSnapshot) -> Result<Vec<u8>, StorageError> {
    validate_shape(metadata.chunk_shape).map_err(StorageError::Codec)?;
    validate_position(metadata.active_cell).map_err(StorageError::Codec)?;
    validate_dimension("default row height", metadata.default_row_height)
        .map_err(StorageError::Codec)?;
    validate_dimension("default column width", metadata.default_column_width)
        .map_err(StorageError::Codec)?;
    let dto = WorkbookMetadataV2::from_snapshot(metadata);
    validate_overrides("row height", &dto.row_height_overrides).map_err(StorageError::Codec)?;
    validate_overrides("column width", &dto.column_width_overrides).map_err(StorageError::Codec)?;
    validate_layout("row", SHEET_ROWS, &dto.row_runs, dto.row_next_fresh_id)
        .map_err(StorageError::Codec)?;
    validate_layout(
        "column",
        SHEET_COLUMNS,
        &dto.column_runs,
        dto.column_next_fresh_id,
    )
    .map_err(StorageError::Codec)?;
    validate_detached("row", &dto.detached_rows).map_err(StorageError::Codec)?;
    validate_detached("column", &dto.detached_columns).map_err(StorageError::Codec)?;
    postcard::to_allocvec(&dto).map_err(|error| StorageError::Codec(error.to_string()))
}

/// Decodes and validates a metadata record of any supported version.
pub fn decode_metadata(bytes: &[u8]) -> Result<WorkbookMetadataSnapshot, StorageError> {
    let corrupt = |error: postcard::Error| StorageError::CorruptMetadata(error.to_string());
    let header: MetadataHeader = postcard::from_bytes(bytes).map_err(corrupt)?;
    match header.schema_version {
        1 => decode_metadata_v1(postcard::from_bytes(bytes).map_err(corrupt)?),
        METADATA_SCHEMA_VERSION => {
            decode_metadata_v2(postcard::from_bytes(bytes).map_err(corrupt)?)
        }
        found => Err(StorageError::UnsupportedSchema {
            found,
            supported: METADATA_SCHEMA_VERSION,
        }),
    }
}

/// Version 1 predates permanent IDs: every map is the identity, nothing is
/// detached, and an active cell past today's sheet edge is pulled back onto
/// the sheet.
fn decode_metadata_v1(dto: WorkbookMetadataV1) -> Result<WorkbookMetadataSnapshot, StorageError> {
    let chunk_shape = ChunkShape::new(dto.chunk_rows, dto.chunk_columns)
        .map_err(|error| StorageError::CorruptMetadata(error.to_string()))?;
    validate_dimension("default row height", dto.default_row_height)
        .map_err(StorageError::CorruptMetadata)?;
    validate_dimension("default column width", dto.default_column_width)
        .map_err(StorageError::CorruptMetadata)?;
    validate_overrides("row height", &dto.row_height_overrides)
        .map_err(StorageError::CorruptMetadata)?;
    validate_overrides("column width", &dto.column_width_overrides)
        .map_err(StorageError::CorruptMetadata)?;
    Ok(WorkbookMetadataSnapshot {
        chunk_shape,
        active_cell: CellPosition::new(
            dto.active_row.min(SHEET_ROWS - 1),
            dto.active_column.min(SHEET_COLUMNS - 1),
        ),
        populated_cell_count: dto.populated_cell_count,
        default_row_height: dto.default_row_height,
        default_column_width: dto.default_column_width,
        row_height_overrides: dto.row_height_overrides,
        column_width_overrides: dto.column_width_overrides,
        row_layout: AxisMap::identity(SHEET_ROWS).layout(),
        column_layout: AxisMap::identity(SHEET_COLUMNS).layout(),
        detached_rows: Vec::new(),
        detached_columns: Vec::new(),
        generation: 0,
    })
}

fn decode_metadata_v2(dto: WorkbookMetadataV2) -> Result<WorkbookMetadataSnapshot, StorageError> {
    let chunk_shape = ChunkShape::new(dto.chunk_rows, dto.chunk_columns)
        .map_err(|error| StorageError::CorruptMetadata(error.to_string()))?;
    let active_cell = CellPosition::new(dto.active_row, dto.active_column);
    validate_position(active_cell).map_err(StorageError::CorruptMetadata)?;
    validate_dimension("default row height", dto.default_row_height)
        .map_err(StorageError::CorruptMetadata)?;
    validate_dimension("default column width", dto.default_column_width)
        .map_err(StorageError::CorruptMetadata)?;
    validate_overrides("row height", &dto.row_height_overrides)
        .map_err(StorageError::CorruptMetadata)?;
    validate_overrides("column width", &dto.column_width_overrides)
        .map_err(StorageError::CorruptMetadata)?;
    let row_layout = validate_layout("row", SHEET_ROWS, &dto.row_runs, dto.row_next_fresh_id)
        .map_err(StorageError::CorruptMetadata)?;
    let column_layout = validate_layout(
        "column",
        SHEET_COLUMNS,
        &dto.column_runs,
        dto.column_next_fresh_id,
    )
    .map_err(StorageError::CorruptMetadata)?;
    let detached_rows =
        validate_detached("row", &dto.detached_rows).map_err(StorageError::CorruptMetadata)?;
    let detached_columns = validate_detached("column", &dto.detached_columns)
        .map_err(StorageError::CorruptMetadata)?;
    Ok(WorkbookMetadataSnapshot {
        chunk_shape,
        active_cell,
        populated_cell_count: dto.populated_cell_count,
        default_row_height: dto.default_row_height,
        default_column_width: dto.default_column_width,
        row_height_overrides: dto.row_height_overrides,
        column_width_overrides: dto.column_width_overrides,
        row_layout,
        column_layout,
        detached_rows,
        detached_columns,
        // Generations coordinate one live session's acknowledgements and are
        // intentionally not part of the stable workbook format.
        generation: 0,
    })
}

/// Encodes a chunk summary for the chunk index table.
#[must_use]
pub fn encode_chunk_summary(summary: ChunkSummary) -> [u8; CHUNK_SUMMARY_BYTES] {
    let mut bytes = [0_u8; CHUNK_SUMMARY_BYTES];
    bytes[0] = CHUNK_SUMMARY_VERSION;
    for (slot, value) in [
        summary.cells,
        summary.first_row,
        summary.last_row,
        summary.first_column,
        summary.last_column,
    ]
    .into_iter()
    .enumerate()
    {
        let start = 1 + slot * 4;
        bytes[start..start + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Decodes a chunk summary, or `None` when it is malformed or does not fit
/// `shape`. A missing summary only makes the bounds index conservative.
#[must_use]
pub fn decode_chunk_summary(bytes: &[u8], shape: ChunkShape) -> Option<ChunkSummary> {
    if bytes.len() != CHUNK_SUMMARY_BYTES || bytes[0] != CHUNK_SUMMARY_VERSION {
        return None;
    }
    let field = |slot: usize| {
        let start = 1 + slot * 4;
        bytes[start..start + 4]
            .try_into()
            .ok()
            .map(u32::from_le_bytes)
    };
    let summary = ChunkSummary {
        cells: field(0)?,
        first_row: field(1)?,
        last_row: field(2)?,
        first_column: field(3)?,
        last_column: field(4)?,
    };
    summary.fits(shape).then_some(summary)
}

/// Deterministically serializes and compresses one sparse decoded chunk.
pub fn encode_chunk(shape: ChunkShape, chunk: &DecodedChunk) -> Result<Vec<u8>, StorageError> {
    validate_shape(shape).map_err(StorageError::Codec)?;
    chunk
        .validate_for_shape(shape)
        .map_err(|error| StorageError::Codec(error.to_string()))?;

    let mut cells = chunk
        .iter()
        .map(|(local, cell)| PersistedCellV1 {
            local_row: local.row,
            local_column: local.column,
            value: match &cell.value {
                CellValue::Text(text) => PersistedCellValueV1::Text(text.clone()),
                CellValue::Number(number) => {
                    // Rust equality treats negative and positive zero as equal;
                    // canonicalize their otherwise different IEEE bit patterns.
                    PersistedCellValueV1::Number(if *number == 0.0 { 0.0 } else { *number })
                }
            },
        })
        .collect::<Vec<_>>();
    cells.sort_by_key(|cell| (cell.local_row, cell.local_column));

    let postcard = postcard::to_allocvec(&PersistedChunkV1 {
        schema_version: CHUNK_SCHEMA_VERSION,
        cells,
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
    let dto: PersistedChunkV1 = postcard::from_bytes(&postcard)
        .map_err(|error| corrupt_chunk(key, format!("malformed postcard data: {error}")))?;
    if dto.schema_version != CHUNK_SCHEMA_VERSION {
        return Err(corrupt_chunk(
            key,
            format!(
                "unsupported schema version {}; supported version is {CHUNK_SCHEMA_VERSION}",
                dto.schema_version
            ),
        ));
    }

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

fn validate_shape(shape: ChunkShape) -> Result<(), String> {
    if shape.rows == 0 || shape.columns == 0 {
        Err(format!(
            "chunk shape must be non-zero, got {} x {}",
            shape.rows, shape.columns
        ))
    } else {
        Ok(())
    }
}

fn validate_position(position: CellPosition) -> Result<(), String> {
    if position.is_valid() {
        Ok(())
    } else {
        Err(format!(
            "active cell ({}, {}) reaches the exclusive u64 boundary",
            position.row, position.column
        ))
    }
}

fn validate_dimension(name: &str, size: f32) -> Result<(), String> {
    if size.is_finite() && size > 0.0 {
        Ok(())
    } else {
        Err(format!(
            "{name} must be finite and greater than zero, got {size}"
        ))
    }
}

fn validate_layout(
    name: &str,
    limit: u64,
    runs: &[(u64, u64)],
    next_fresh_id: u64,
) -> Result<AxisLayout, String> {
    let layout = AxisLayout {
        runs: runs
            .iter()
            .map(|(len, first_id)| AxisRun {
                len: *len,
                first_id: *first_id,
            })
            .collect(),
        next_fresh_id,
    };
    AxisMap::from_layout(limit, layout.clone())
        .map(|_| layout)
        .map_err(|error| format!("{name} map: {error}"))
}

fn validate_detached(name: &str, ranges: &[(u64, u64)]) -> Result<Vec<IdRange>, String> {
    ranges
        .iter()
        .map(|(first, len)| {
            if *len == 0 || first.checked_add(*len).is_none_or(|end| end == u64::MAX) {
                Err(format!("detached {name} range {first}+{len} is invalid"))
            } else {
                Ok(IdRange::new(*first, *len))
            }
        })
        .collect()
}

fn validate_overrides(name: &str, overrides: &[(u64, f32)]) -> Result<(), String> {
    let mut previous = None;
    for &(index, size) in overrides {
        if index == u64::MAX {
            return Err(format!(
                "{name} override index reaches the exclusive u64 boundary"
            ));
        }
        validate_dimension(name, size)?;
        if previous.is_some_and(|previous_index| previous_index >= index) {
            return Err(format!(
                "{name} override indices must be strictly increasing and unique"
            ));
        }
        previous = Some(index);
    }
    Ok(())
}

fn corrupt_chunk(key: ChunkKey, reason: impl Into<String>) -> StorageError {
    StorageError::CorruptChunk {
        key,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CHUNK_SCHEMA_VERSION, CodecConfig, PersistedCellV1, PersistedCellValueV1, PersistedChunkV1,
        WorkbookMetadataV1, WorkbookMetadataV2, decode_chunk, decode_chunk_summary,
        decode_chunk_with_config, decode_metadata, encode_chunk, encode_chunk_summary,
        encode_metadata,
    };
    use crate::{StorageError, WorkbookMetadataSnapshot};
    use spreadsheet_core::{
        AxisMap, Cell, CellPosition, CellValue, ChunkKey, ChunkShape, ChunkSummary, DecodedChunk,
        IdRange, LocalCellPosition, SHEET_COLUMNS, SHEET_ROWS,
    };

    fn metadata() -> WorkbookMetadataSnapshot {
        let mut rows = AxisMap::identity(SHEET_ROWS);
        let _ = rows.insert(10, 3).expect("insert");
        let detached = rows.delete(40, 2).expect("delete");
        WorkbookMetadataSnapshot {
            chunk_shape: ChunkShape::new(4096, 64).expect("valid test shape"),
            active_cell: CellPosition::new(5_000_000, 65_537),
            populated_cell_count: 3,
            default_row_height: 20.0,
            default_column_width: 96.0,
            row_height_overrides: vec![(9, 40.0), (1, 25.0)],
            column_width_overrides: vec![(7, 120.0), (2, 80.0)],
            row_layout: rows.layout(),
            column_layout: AxisMap::identity(SHEET_COLUMNS).layout(),
            detached_rows: detached,
            detached_columns: Vec::new(),
            generation: 6,
        }
    }

    fn v1(active_row: u64) -> WorkbookMetadataV1 {
        WorkbookMetadataV1 {
            schema_version: 1,
            chunk_rows: 4096,
            chunk_columns: 64,
            active_row,
            active_column: 0,
            populated_cell_count: 2,
            default_row_height: 20.0,
            default_column_width: 96.0,
            row_height_overrides: vec![(3, 30.0)],
            column_width_overrides: Vec::new(),
        }
    }

    #[test]
    fn version_1_metadata_opens_with_identity_maps() {
        let bytes = postcard::to_allocvec(&v1(7)).expect("test DTO serializes");
        let decoded = decode_metadata(&bytes).expect("version 1 decodes");
        assert_eq!(decoded.row_layout, AxisMap::identity(SHEET_ROWS).layout());
        assert_eq!(
            decoded.column_layout,
            AxisMap::identity(SHEET_COLUMNS).layout()
        );
        assert!(decoded.detached_rows.is_empty());
        assert_eq!(decoded.row_height_overrides, vec![(3, 30.0)]);
        assert_eq!(decoded.active_cell, CellPosition::new(7, 0));

        let beyond = postcard::to_allocvec(&v1(u64::MAX - 1)).expect("test DTO serializes");
        let decoded = decode_metadata(&beyond).expect("old far positions still open");
        assert_eq!(decoded.active_cell.row, SHEET_ROWS - 1);
    }

    #[test]
    fn inconsistent_axis_maps_and_detached_ranges_are_corrupt() {
        let mut dto = WorkbookMetadataV2::from_snapshot(&metadata());
        dto.row_runs = vec![(5, 0)];
        let bytes = postcard::to_allocvec(&dto).expect("test DTO serializes");
        assert!(matches!(
            decode_metadata(&bytes),
            Err(StorageError::CorruptMetadata(reason)) if reason.contains("row")
        ));

        let mut dto = WorkbookMetadataV2::from_snapshot(&metadata());
        dto.detached_columns = vec![(u64::MAX - 1, 5)];
        let bytes = postcard::to_allocvec(&dto).expect("test DTO serializes");
        assert!(matches!(
            decode_metadata(&bytes),
            Err(StorageError::CorruptMetadata(_))
        ));
    }

    #[test]
    fn chunk_summaries_round_trip_and_reject_garbage() {
        let shape = ChunkShape::default();
        let summary = ChunkSummary {
            cells: 12,
            first_row: 3,
            last_row: 4000,
            first_column: 1,
            last_column: 63,
        };
        let bytes = encode_chunk_summary(summary);
        assert_eq!(decode_chunk_summary(&bytes, shape), Some(summary));
        assert_eq!(decode_chunk_summary(&bytes[..5], shape), None);
        let outside = encode_chunk_summary(ChunkSummary {
            last_column: 64,
            ..summary
        });
        assert_eq!(decode_chunk_summary(&outside, shape), None);
    }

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
        let dto: PersistedChunkV1 =
            postcard::from_bytes(&postcard).expect("valid persisted chunk DTO");
        assert_eq!(dto.cells.len(), 2);
        assert_eq!(decode_chunk(key, shape, &encoded), Ok(chunk));

        let empty = DecodedChunk::default();
        let encoded = encode_chunk(shape, &empty).expect("empty chunk encodes");
        assert_eq!(decode_chunk(key, shape, &encoded), Ok(empty));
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
            schema_version: CHUNK_SCHEMA_VERSION,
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
            schema_version: CHUNK_SCHEMA_VERSION,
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
            schema_version: CHUNK_SCHEMA_VERSION,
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
            schema_version: CHUNK_SCHEMA_VERSION,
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

    #[test]
    fn metadata_is_sorted_validated_and_round_trips() {
        let source = metadata();
        let bytes = encode_metadata(&source).expect("metadata encodes");
        let decoded = decode_metadata(&bytes).expect("metadata decodes");
        assert_eq!(decoded.row_height_overrides, vec![(1, 25.0), (9, 40.0)]);
        assert_eq!(decoded.column_width_overrides, vec![(2, 80.0), (7, 120.0)]);
        assert_eq!(decoded.chunk_shape, source.chunk_shape);
        assert_eq!(decoded.active_cell, source.active_cell);
        assert_eq!(decoded.row_layout, source.row_layout);
        assert_eq!(decoded.column_layout, source.column_layout);
        assert_eq!(decoded.detached_rows, source.detached_rows);
        assert_eq!(decoded.detached_rows, [IdRange::new(37, 2)]);
        assert_eq!(decoded.generation, 0);
    }

    #[test]
    fn malformed_and_invalid_metadata_are_typed() {
        assert!(matches!(
            decode_metadata(&[0xff]),
            Err(StorageError::CorruptMetadata(_))
        ));

        let invalid = WorkbookMetadataV1 {
            schema_version: 1,
            chunk_rows: 0,
            chunk_columns: 64,
            active_row: 0,
            active_column: 0,
            populated_cell_count: 0,
            default_row_height: f32::NAN,
            default_column_width: 96.0,
            row_height_overrides: Vec::new(),
            column_width_overrides: Vec::new(),
        };
        let bytes = postcard::to_allocvec(&invalid).expect("test DTO serializes");
        assert!(matches!(
            decode_metadata(&bytes),
            Err(StorageError::CorruptMetadata(_))
        ));

        let unsupported = WorkbookMetadataV1 {
            schema_version: 3,
            chunk_rows: 4096,
            chunk_columns: 64,
            active_row: 0,
            active_column: 0,
            populated_cell_count: 0,
            default_row_height: 20.0,
            default_column_width: 96.0,
            row_height_overrides: Vec::new(),
            column_width_overrides: Vec::new(),
        };
        let bytes = postcard::to_allocvec(&unsupported).expect("test DTO serializes");
        assert!(matches!(
            decode_metadata(&bytes),
            Err(StorageError::UnsupportedSchema {
                found: 3,
                supported: 2
            })
        ));

        let duplicate_override = WorkbookMetadataV1 {
            schema_version: 1,
            chunk_rows: 4096,
            chunk_columns: 64,
            active_row: 0,
            active_column: 0,
            populated_cell_count: 0,
            default_row_height: 20.0,
            default_column_width: 96.0,
            row_height_overrides: vec![(7, 22.0), (7, 23.0)],
            column_width_overrides: Vec::new(),
        };
        let bytes = postcard::to_allocvec(&duplicate_override).expect("test DTO serializes");
        assert!(matches!(
            decode_metadata(&bytes),
            Err(StorageError::CorruptMetadata(reason)) if reason.contains("strictly increasing")
        ));
    }
}
