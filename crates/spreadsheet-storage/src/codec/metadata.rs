//! Workbook metadata: schema 2 with axis maps and detached ranges; schema 1 still decodes.

use super::*;

/// The version written now.
const METADATA_SCHEMA_VERSION: u32 = 2;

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
    /// Sorts what has no natural order, so equal workbooks give equal bytes.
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

/// Checks every field and rebuilds the snapshot.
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

/// Refuses an active cell off the sheet.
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

/// Refuses sizes that are zero, negative, infinite or NaN.
fn validate_dimension(name: &str, size: f32) -> Result<(), String> {
    if size.is_finite() && size > 0.0 {
        Ok(())
    } else {
        Err(format!(
            "{name} must be finite and greater than zero, got {size}"
        ))
    }
}

/// Checks a row or column map by building it: it must cover the axis exactly and use no ID twice.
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

/// Refuses deleted ranges that are empty or reach the end of the ID space.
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

/// Checks custom sizes and that their IDs ascend without repeating.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StorageError, WorkbookMetadataSnapshot};
    use spreadsheet_core::{AxisMap, CellPosition, ChunkShape, IdRange, SHEET_COLUMNS, SHEET_ROWS};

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
