//! Paints the visible grid with egui shapes.
//!
//! Backgrounds, grid lines and header borders go into one pixel-snapped
//! [`Mesh`]; the selection border into a second one. Text is laid out with
//! egui's own fonts, so the grid and the in-cell editor use the same typeface
//! and metrics, and egui's galley cache avoids reshaping unchanged text.

use egui::{Color32, FontId, Mesh, Painter, Pos2, Shape, Vec2, emath::GuiRounding, pos2};
use spreadsheet_core::{
    CellPosition, CellRegion, CellValue, Selection, SheetView, format_general_number,
};

use crate::geometry::{
    AxisCellLayout, Rect, Viewport, VisibleLayout, column_label, corner_header_rect, grid_body_rect,
};

/// Unzoomed cell font size in points.
pub const CELL_FONT_SIZE: f32 = 14.0;

/// Header label font size in points (headers do not zoom).
pub const HEADER_FONT_SIZE: f32 = 13.0;

/// Unzoomed horizontal gap between a cell edge and its text.
pub const CELL_TEXT_PADDING: f32 = 5.0;

/// Thickness of the selection's border, in points.
const SELECTION_BORDER_WIDTH: f32 = 2.0;
/// How far a selection that goes on out of view is drawn past the edge, so
/// that its border there is not visible.
const OFFSCREEN_MARGIN: f32 = 8.0;

/// Columns searched left of the view for text that spills into it.
// ponytail: text starting further left than this is not drawn; raise the
// limit (one cell lookup per visible row and column) if that ever shows.
const SPILL_SEARCH_COLUMNS: usize = 64;

/// Background of cells.
const BODY_COLOR: Color32 = Color32::WHITE;
/// Background of row and column headers.
const HEADER_COLOR: Color32 = Color32::from_rgb(241, 243, 246);
/// Background of headers of selected rows and columns.
const SELECTED_HEADER_COLOR: Color32 = Color32::from_rgb(214, 232, 255);
/// Background of the corner between the headers.
const CORNER_COLOR: Color32 = Color32::from_rgb(227, 230, 235);
/// Lines between cells.
const GRID_COLOR: Color32 = Color32::from_rgb(201, 207, 214);
/// Lines between the headers and the cells.
const HEADER_BORDER_COLOR: Color32 = Color32::from_rgb(158, 166, 176);
/// Background of selected cells other than the active one.
const SELECTION_FILL_COLOR: Color32 = Color32::from_rgb(230, 242, 255);
/// The selection's border.
const SELECTION_BORDER_COLOR: Color32 = Color32::from_rgb(31, 107, 209);
/// Row numbers and column letters.
const HEADER_TEXT_COLOR: Color32 = Color32::from_rgb(54, 60, 70);
/// Cell contents.
const CELL_TEXT_COLOR: Color32 = Color32::from_rgb(28, 32, 38);

/// View state drawn over the cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GridOverlay {
    /// Highlighted range and active cell.
    pub selection: Selection,
    /// Cell whose text is hidden because an editor is drawn over it.
    pub editing_cell: Option<CellPosition>,
}

/// The font used for cell text at a spreadsheet zoom level. In-cell editors
/// should use it so editing does not change the text's appearance.
#[must_use]
pub fn cell_font(zoom: f32) -> FontId {
    FontId::proportional(CELL_FONT_SIZE * usable_zoom(zoom))
}

/// Paints one frame, back to front: backgrounds and lines, header labels, cell
/// text, and the selection's border on top.
pub(crate) fn paint_grid(
    painter: &Painter,
    rect: egui::Rect,
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: &VisibleLayout,
    zoom: f32,
    overlay: &GridOverlay,
) {
    if viewport.width <= 0.0 || viewport.height <= 0.0 {
        return;
    }
    let painter = painter.with_clip_rect(rect);
    let frame = Frame {
        origin: rect.min.to_vec2(),
        pixels_per_point: (viewport.scale_factor as f32).max(0.25),
        body: grid_body_rect(viewport),
        viewport,
        layout,
        zoom: usable_zoom(zoom),
    };
    let range = range_screen_rect(layout, overlay.selection.range());

    let mut background = frame.mesh();
    paint_backgrounds(&mut background, &frame, overlay, range);
    paint_grid_lines(&mut background, &frame);
    painter.add(Shape::mesh(background.mesh));

    paint_headers(&painter, &frame);
    paint_cell_text(&painter, &frame, sheet, overlay.editing_cell);

    if let Some(range) = range {
        let mut border = frame.mesh();
        border.border(
            range,
            SELECTION_BORDER_WIDTH,
            SELECTION_BORDER_COLOR,
            frame.body,
        );
        if !border.mesh.is_empty() {
            painter.add(Shape::mesh(border.mesh));
        }
    }
}

/// What every painting step needs to know about the current frame.
struct Frame<'a> {
    origin: Vec2,
    pixels_per_point: f32,
    body: Rect,
    viewport: &'a Viewport,
    layout: &'a VisibleLayout,
    zoom: f32,
}

impl Frame<'_> {
    /// An empty mesh in the coordinates of this frame.
    fn mesh(&self) -> MeshBuilder {
        MeshBuilder {
            mesh: Mesh::default(),
            origin: self.origin,
            pixels_per_point: self.pixels_per_point,
        }
    }

    /// The strip with the column letters.
    fn column_headers(&self) -> Rect {
        Rect {
            x: self.body.x,
            y: 0.0,
            width: self.body.width,
            height: self.body.y,
        }
    }

    /// The strip with the row numbers.
    fn row_headers(&self) -> Rect {
        Rect {
            x: 0.0,
            y: self.body.y,
            width: self.body.x,
            height: self.body.height,
        }
    }

    /// Converts a rectangle of the grid to screen coordinates.
    fn absolute(&self, rect: Rect) -> egui::Rect {
        egui::Rect::from_min_size(
            pos2(rect.x, rect.y) + self.origin,
            egui::vec2(rect.width, rect.height),
        )
    }

    /// One physical pixel, in points.
    fn line_width(&self) -> f32 {
        1.0 / self.pixels_per_point
    }
}

/// Fills cells and headers, highlights the headers of the selection, and tints
/// a selected range except for its active cell.
fn paint_backgrounds(
    background: &mut MeshBuilder,
    frame: &Frame<'_>,
    overlay: &GridOverlay,
    range: Option<Rect>,
) {
    let body = frame.body;
    let column_headers = frame.column_headers();
    let row_headers = frame.row_headers();
    background.rect(body, BODY_COLOR);
    background.rect(column_headers, HEADER_COLOR);
    background.rect(row_headers, HEADER_COLOR);
    background.rect(corner_header_rect(), CORNER_COLOR);
    let Some(range) = range else {
        return;
    };
    background.clipped(
        Rect {
            x: range.x,
            y: 0.0,
            width: range.width,
            height: body.y,
        },
        column_headers,
        SELECTED_HEADER_COLOR,
    );
    background.clipped(
        Rect {
            x: 0.0,
            y: range.y,
            width: body.x,
            height: range.height,
        },
        row_headers,
        SELECTED_HEADER_COLOR,
    );
    if !overlay.selection.is_single() {
        background.clipped(range, body, SELECTION_FILL_COLOR);
        if let Some(active) = frame.layout.cell_rect(overlay.selection.active()) {
            background.clipped(active, body, BODY_COLOR);
        }
    }
}

/// Draws the line after every row and column and the two header borders.
fn paint_grid_lines(background: &mut MeshBuilder, frame: &Frame<'_>) {
    let body = frame.body;
    let viewport = frame.viewport;
    let line = frame.line_width();
    let column_area = Rect {
        x: body.x,
        y: 0.0,
        width: body.width,
        height: viewport.height,
    };
    for column in &frame.layout.columns {
        background.clipped(
            Rect {
                x: column.screen_end() - line,
                y: 0.0,
                width: line,
                height: viewport.height,
            },
            column_area,
            GRID_COLOR,
        );
    }
    let row_area = Rect {
        x: 0.0,
        y: body.y,
        width: viewport.width,
        height: body.height,
    };
    for row in &frame.layout.rows {
        background.clipped(
            Rect {
                x: 0.0,
                y: row.screen_end() - line,
                width: viewport.width,
                height: line,
            },
            row_area,
            GRID_COLOR,
        );
    }
    background.rect(
        Rect {
            x: body.x - line,
            y: 0.0,
            width: line,
            height: viewport.height,
        },
        HEADER_BORDER_COLOR,
    );
    background.rect(
        Rect {
            x: 0.0,
            y: body.y - line,
            width: viewport.width,
            height: line,
        },
        HEADER_BORDER_COLOR,
    );
}

/// Writes the column letters and row numbers.
fn paint_headers(painter: &Painter, frame: &Frame<'_>) {
    let font = FontId::proportional(HEADER_FONT_SIZE);
    let column_painter = painter.with_clip_rect(frame.absolute(frame.column_headers()));
    for column in &frame.layout.columns {
        if let Ok(label) = column_label(column.index) {
            let cell = Rect {
                x: column.screen_start,
                y: 0.0,
                width: column.size,
                height: frame.body.y,
            };
            paint_centered(&column_painter, frame, cell, label, &font);
        }
    }
    let row_painter = painter.with_clip_rect(frame.absolute(frame.row_headers()));
    for row in &frame.layout.rows {
        if let Some(label) = row.index.checked_add(1) {
            let cell = Rect {
                x: 0.0,
                y: row.screen_start,
                width: frame.body.x,
                height: row.size,
            };
            paint_centered(&row_painter, frame, cell, label.to_string(), &font);
        }
    }
}

/// Writes a label into the middle of a header cell.
fn paint_centered(painter: &Painter, frame: &Frame<'_>, cell: Rect, label: String, font: &FontId) {
    let galley = painter.layout_no_wrap(label, font.clone(), HEADER_TEXT_COLOR);
    let position = pos2(
        cell.x + (cell.width - galley.size().x) * 0.5,
        cell.y + (cell.height - galley.size().y) * 0.5,
    ) + frame.origin;
    painter.galley(
        position.round_to_pixels(frame.pixels_per_point),
        galley,
        HEADER_TEXT_COLOR,
    );
}

/// Writes the contents of all visible cells.
///
/// Numbers align right and become `###` when they do not fit. Text aligns
/// left and runs on over empty cells to its right. Booleans and errors are
/// centered. Text that begins left of the view is looked up as well, because
/// it may reach into it.
fn paint_cell_text(
    painter: &Painter,
    frame: &Frame<'_>,
    sheet: &dyn SheetView,
    editing_cell: Option<CellPosition>,
) {
    let body = frame.body;
    let body_painter = painter.with_clip_rect(frame.absolute(body));
    let font = cell_font(frame.zoom);
    let padding = CELL_TEXT_PADDING * frame.zoom;
    let columns = &columns_with_spill_sources(sheet, frame);
    let first_visible = columns.partition_point(|column| column.screen_end() <= body.x);
    for row in &frame.layout.rows {
        if row.screen_end() <= body.y || row.screen_start >= body.bottom() {
            continue;
        }
        // Text from the nearest value left of the view may reach into it.
        let spill_source = columns[..first_visible].iter().rposition(|column| {
            sheet
                .cell(CellPosition::new(row.index, column.index))
                .is_some()
        });
        for column_slot in spill_source.into_iter().chain(first_visible..columns.len()) {
            let column = &columns[column_slot];
            if column.screen_start >= body.right() {
                break;
            }
            let position = CellPosition::new(row.index, column.index);
            if Some(position) == editing_cell {
                continue;
            }
            let Some(cell) = sheet.cell(position) else {
                continue;
            };
            let bounds = Rect {
                x: column.screen_start,
                y: row.screen_start,
                width: column.size,
                height: row.size,
            };
            let available = (column.size - padding * 2.0).max(0.0);
            match &cell.value {
                CellValue::Number(number) => {
                    let mut galley = painter.layout_no_wrap(
                        format_general_number(*number),
                        font.clone(),
                        CELL_TEXT_COLOR,
                    );
                    if galley.size().x > available {
                        galley = hash_fill(painter, &font, available);
                    }
                    let x = bounds.right() - padding - galley.size().x;
                    paint_cell_galley(&body_painter, frame, bounds, x, galley);
                }
                CellValue::Text(text) if !text.is_empty() => {
                    let galley =
                        painter.layout_no_wrap(text.clone(), font.clone(), CELL_TEXT_COLOR);
                    let x = bounds.x + padding;
                    if galley.size().x <= available {
                        paint_cell_galley(&body_painter, frame, bounds, x, galley);
                    } else {
                        let needed_right = x + galley.size().x + padding;
                        let clip_right = spill_extent(
                            sheet,
                            row.index,
                            &columns[column_slot + 1..],
                            bounds.right(),
                            needed_right,
                            editing_cell,
                        );
                        let clip = Rect {
                            width: clip_right - bounds.x,
                            ..bounds
                        };
                        if let Some(clip) = clip.intersection(body) {
                            let spill_painter = painter.with_clip_rect(frame.absolute(clip));
                            paint_cell_galley(&spill_painter, frame, bounds, x, galley);
                        }
                    }
                }
                CellValue::Text(_) => {}
                CellValue::Bool(_) | CellValue::Error(_) => {
                    // Excel centers booleans and errors and clips them to
                    // their own cell.
                    let galley = painter.layout_no_wrap(
                        cell.value.display_text(),
                        font.clone(),
                        CELL_TEXT_COLOR,
                    );
                    let x = bounds.x + (bounds.width - galley.size().x) * 0.5;
                    if let Some(clip) = bounds.intersection(body) {
                        let cell_painter = painter.with_clip_rect(frame.absolute(clip));
                        paint_cell_galley(&cell_painter, frame, bounds, x, galley);
                    }
                }
            }
        }
    }
}

/// The layout's columns, preceded by the ones text could spill from.
fn columns_with_spill_sources(sheet: &dyn SheetView, frame: &Frame<'_>) -> Vec<AxisCellLayout> {
    let laid_out = &frame.layout.columns;
    let Some(first) = laid_out.first() else {
        return Vec::new();
    };
    let mut screen_start = first.screen_start;
    let mut columns = (0..first.index)
        .rev()
        .take(SPILL_SEARCH_COLUMNS)
        .map(|index| {
            let size = sheet.column_width(index) * frame.zoom;
            screen_start -= size;
            AxisCellLayout {
                index,
                screen_start,
                size,
            }
        })
        .collect::<Vec<_>>();
    columns.reverse();
    columns.extend_from_slice(laid_out);
    columns
}

/// Extends overflowing text across empty neighbors, as Excel does.
fn spill_extent(
    sheet: &dyn SheetView,
    row: u64,
    following: &[AxisCellLayout],
    cell_right: f32,
    needed_right: f32,
    editing_cell: Option<CellPosition>,
) -> f32 {
    let mut right = cell_right;
    for next in following {
        if right >= needed_right {
            break;
        }
        let position = CellPosition::new(row, next.index);
        if sheet.cell(position).is_some() || Some(position) == editing_cell {
            break;
        }
        right = next.screen_end();
    }
    right
}

/// As many `#` as fit, at least one: the number is too wide for its cell.
fn hash_fill(painter: &Painter, font: &FontId, available: f32) -> std::sync::Arc<egui::Galley> {
    let hash_width = painter
        .layout_no_wrap("#".to_owned(), font.clone(), CELL_TEXT_COLOR)
        .size()
        .x
        .max(1.0);
    let count = ((available / hash_width).floor() as usize).max(1);
    painter.layout_no_wrap("#".repeat(count), font.clone(), CELL_TEXT_COLOR)
}

/// Draws laid-out text at `x`, centered between top and bottom of its cell.
fn paint_cell_galley(
    painter: &Painter,
    frame: &Frame<'_>,
    bounds: Rect,
    x: f32,
    galley: std::sync::Arc<egui::Galley>,
) {
    let y = bounds.y + (bounds.height - galley.size().y) * 0.5;
    let position: Pos2 = pos2(x, y) + frame.origin;
    painter.galley(
        position.round_to_pixels(frame.pixels_per_point),
        galley,
        CELL_TEXT_COLOR,
    );
}

/// Screen rectangle of a cell region, extended past the layout edges where
/// the region continues offscreen so clipped borders stay open.
fn range_screen_rect(layout: &VisibleLayout, region: CellRegion) -> Option<Rect> {
    let (x0, x1) = axis_extent(&layout.columns, region.start_column, region.end_column)?;
    let (y0, y1) = axis_extent(&layout.rows, region.start_row, region.end_row)?;
    Some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// Where a range of rows or columns begins and ends on the screen, or `None` if
/// it is out of view.
fn axis_extent(cells: &[AxisCellLayout], start: u64, end: u64) -> Option<(f32, f32)> {
    let first = cells.first()?;
    let last = cells.last()?;
    if end <= first.index || start > last.index {
        return None;
    }
    let leading = if start < first.index {
        first.screen_start - OFFSCREEN_MARGIN
    } else {
        cells.iter().find(|cell| cell.index >= start)?.screen_start
    };
    let trailing = if end > last.index.saturating_add(1) {
        last.screen_end() + OFFSCREEN_MARGIN
    } else {
        cells
            .iter()
            .rev()
            .find(|cell| cell.index < end)?
            .screen_end()
    };
    Some((leading, trailing))
}

/// Collects colored rectangles into one mesh. Edges are rounded to physical
/// pixels, so lines are equally sharp everywhere.
struct MeshBuilder {
    mesh: Mesh,
    origin: Vec2,
    pixels_per_point: f32,
}

impl MeshBuilder {
    /// Adds a rectangle.
    fn rect(&mut self, rect: Rect, color: Color32) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let min = self.snap(pos2(rect.x, rect.y) + self.origin);
        let max = self.snap(pos2(rect.right(), rect.bottom()) + self.origin);
        if max.x > min.x && max.y > min.y {
            self.mesh
                .add_colored_rect(egui::Rect::from_min_max(min, max), color);
        }
    }

    /// Adds the part of a rectangle that lies inside `clip`.
    fn clipped(&mut self, rect: Rect, clip: Rect, color: Color32) {
        if let Some(rect) = rect.intersection(clip) {
            self.rect(rect, color);
        }
    }

    /// Adds the four sides of a frame drawn just inside `rect`.
    fn border(&mut self, rect: Rect, width: f32, color: Color32, clip: Rect) {
        for edge in [
            Rect {
                height: width,
                ..rect
            },
            Rect {
                y: rect.bottom() - width,
                height: width,
                ..rect
            },
            Rect { width, ..rect },
            Rect {
                x: rect.right() - width,
                width,
                ..rect
            },
        ] {
            self.clipped(edge, clip, color);
        }
    }

    /// Rounds a point to the nearest physical pixel.
    fn snap(&self, point: Pos2) -> Pos2 {
        let scale = self.pixels_per_point;
        pos2(
            (point.x * scale).round() / scale,
            (point.y * scale).round() / scale,
        )
    }
}

/// A zoom factor to multiply by; nonsense becomes 1.
fn usable_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    }
}
