//! Chunk index entries: version 2 holds bounds and per-column totals; version 1 bounds only.

use super::*;

/// Index entries holding only bounds: a version byte and five `u32`s.
const CHUNK_INDEX_V1: u8 = 1;

/// Exact length of a version 1 entry.
const CHUNK_INDEX_V1_BYTES: usize = 21;

/// Index entries holding bounds and per-column totals (postcard).
const CHUNK_INDEX_VERSION: u8 = 2;

/// One decoded `chunk_index` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkIndexEntry {
    /// Where the chunk holds data.
    pub summary: ChunkSummary,
    /// Per-column totals; absent in version 1 entries or when the stored
    /// totals disagree with the summary.
    pub totals: Option<ChunkTotals>,
}

/// A version 2 entry after its version byte: bounds, then totals.
#[derive(Debug, Serialize, Deserialize)]
struct ChunkIndexEntryV2 {
    cells: u32,
    first_row: u32,
    last_row: u32,
    first_column: u32,
    last_column: u32,
    columns: Vec<ColumnTotalsV2>,
}

/// Totals of one column.
#[derive(Debug, Serialize, Deserialize)]
struct ColumnTotalsV2 {
    column: u32,
    cells: u32,
    numbers: u32,
    sum: f64,
    min: f64,
    max: f64,
}

/// Encodes a chunk's bounds and totals for the chunk index table.
///
/// # Errors
///
/// Returns a codec error if serialization fails.
pub fn encode_chunk_index_entry(
    summary: ChunkSummary,
    totals: &ChunkTotals,
) -> Result<Vec<u8>, StorageError> {
    let entry = ChunkIndexEntryV2 {
        cells: summary.cells,
        first_row: summary.first_row,
        last_row: summary.last_row,
        first_column: summary.first_column,
        last_column: summary.last_column,
        columns: totals
            .columns()
            .iter()
            .map(|(column, totals)| ColumnTotalsV2 {
                column: *column,
                cells: totals.cells,
                numbers: totals.numbers,
                sum: totals.sum,
                min: totals.min,
                max: totals.max,
            })
            .collect(),
    };
    let body =
        postcard::to_allocvec(&entry).map_err(|error| StorageError::Codec(error.to_string()))?;
    let mut bytes = Vec::with_capacity(1 + body.len());
    bytes.push(CHUNK_INDEX_VERSION);
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// Decodes a chunk index entry, or `None` when it is malformed or its bounds
/// do not fit `shape`. A missing entry only makes the bounds index
/// conservative and sends aggregates to the chunk itself.
#[must_use]
pub fn decode_chunk_index_entry(bytes: &[u8], shape: ChunkShape) -> Option<ChunkIndexEntry> {
    let (summary, columns) = match *bytes.first()? {
        CHUNK_INDEX_V1 if bytes.len() == CHUNK_INDEX_V1_BYTES => {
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
            (summary, None)
        }
        CHUNK_INDEX_VERSION => {
            let (entry, rest) = postcard::take_from_bytes::<ChunkIndexEntryV2>(&bytes[1..]).ok()?;
            if !rest.is_empty() {
                return None;
            }
            let summary = ChunkSummary {
                cells: entry.cells,
                first_row: entry.first_row,
                last_row: entry.last_row,
                first_column: entry.first_column,
                last_column: entry.last_column,
            };
            let columns = entry
                .columns
                .into_iter()
                .map(|column| {
                    (
                        column.column,
                        ColumnTotals {
                            cells: column.cells,
                            numbers: column.numbers,
                            sum: column.sum,
                            min: column.min,
                            max: column.max,
                        },
                    )
                })
                .collect();
            (summary, Some(columns))
        }
        _ => return None,
    };
    if !summary.fits(shape) {
        return None;
    }
    let totals = columns
        .and_then(ChunkTotals::from_columns)
        .filter(|totals| totals.is_consistent_with(&summary));
    Some(ChunkIndexEntry { summary, totals })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spreadsheet_core::{
        Cell, CellValue, ChunkShape, ChunkSummary, ChunkTotals, DecodedChunk, LocalCellPosition,
    };

    #[test]
    fn index_entries_round_trip_bounds_and_totals() {
        let shape = ChunkShape::default();
        let chunk = mixed_chunk();
        let summary = chunk.summary().expect("cells");
        let totals = ChunkTotals::of(&chunk);
        let bytes = encode_chunk_index_entry(summary, &totals).expect("encodes");
        assert_eq!(bytes[0], 2, "version byte");
        assert_eq!(
            decode_chunk_index_entry(&bytes, shape),
            Some(ChunkIndexEntry {
                summary,
                totals: Some(totals),
            })
        );
        assert_eq!(
            decode_chunk_index_entry(&bytes[..bytes.len() - 1], shape),
            None
        );
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(decode_chunk_index_entry(&trailing, shape), None);
        assert_eq!(decode_chunk_index_entry(&[9, 1, 2], shape), None);
        assert_eq!(decode_chunk_index_entry(&[], shape), None);

        let narrow = ChunkShape::new(4096, 32).expect("shape");
        assert_eq!(
            decode_chunk_index_entry(&bytes, narrow),
            None,
            "bounds outside the shape"
        );
    }

    #[test]
    fn version_1_index_entries_decode_as_bounds_only() {
        let shape = ChunkShape::default();
        let summary = ChunkSummary {
            cells: 12,
            first_row: 3,
            last_row: 4000,
            first_column: 1,
            last_column: 63,
        };
        let mut bytes = vec![1_u8];
        for value in [12_u32, 3, 4000, 1, 63] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            decode_chunk_index_entry(&bytes, shape),
            Some(ChunkIndexEntry {
                summary,
                totals: None,
            })
        );
        assert_eq!(decode_chunk_index_entry(&bytes[..5], shape), None);
        bytes[17..21].copy_from_slice(&64_u32.to_le_bytes());
        assert_eq!(decode_chunk_index_entry(&bytes, shape), None);
    }

    #[test]
    fn totals_that_disagree_with_their_bounds_are_dropped() {
        let shape = ChunkShape::default();
        let chunk = mixed_chunk();
        let summary = chunk.summary().expect("cells");
        let mut other = DecodedChunk::default();
        let _ = other.set_cell(
            LocalCellPosition::new(0, 0),
            Cell::new(CellValue::Number(1.0)),
        );
        let bytes = encode_chunk_index_entry(summary, &ChunkTotals::of(&other)).expect("encodes");
        assert_eq!(
            decode_chunk_index_entry(&bytes, shape),
            Some(ChunkIndexEntry {
                summary,
                totals: None,
            }),
            "the bounds are still usable"
        );
    }
}
