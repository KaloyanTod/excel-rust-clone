//! Painting tests run a real egui pass and inspect the produced shapes.

use std::collections::HashMap;

use egui::{Pos2, Rect, Shape, epaint::ClippedShape, pos2, vec2};
use spreadsheet_core::{Cell, CellPosition, CellValue, Selection, SheetView};
use spreadsheet_renderer::{
    CELL_TEXT_PADDING, COLUMN_HEADER_HEIGHT, GridOverlay, ROW_HEADER_WIDTH, RendererController,
};

const ORIGIN: Pos2 = pos2(10.0, 20.0);

#[derive(Default)]
struct TestSheet {
    cells: HashMap<CellPosition, Cell>,
}

impl TestSheet {
    fn with(mut self, row: u64, column: u64, value: CellValue) -> Self {
        let _ = self
            .cells
            .insert(CellPosition::new(row, column), Cell::new(value));
        self
    }
}

impl SheetView for TestSheet {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        self.cells.get(&position)
    }
    fn row_height(&self, _row: u64) -> f32 {
        24.0
    }
    fn column_width(&self, _column: u64) -> f32 {
        100.0
    }
}

fn text(value: &str) -> CellValue {
    CellValue::Text(value.to_owned())
}

fn paint(sheet: &TestSheet, overlay: GridOverlay) -> Vec<ClippedShape> {
    paint_scrolled(sheet, overlay, 0.0)
}

/// Paints after scrolling right by `scroll_x` points.
fn paint_scrolled(sheet: &TestSheet, overlay: GridOverlay, scroll_x: f64) -> Vec<ClippedShape> {
    let context = egui::Context::default();
    let mut controller = RendererController::new(sheet);
    let rect = Rect::from_min_size(ORIGIN, vec2(640.0, 400.0));
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 800.0))),
        ..Default::default()
    };
    let output = context.run_ui(input, |ui| {
        let _ = controller.resize(sheet, rect.width(), rect.height(), 1.0);
        let _ = controller.pan_by(sheet, scroll_x, 0.0);
        let _ = controller.paint(ui.painter(), rect, sheet, &overlay);
    });
    let shapes = output.shapes.clone();
    output.drop_without_applying_deltas();
    shapes
}

struct PaintedText {
    text: String,
    left: f32,
    right: f32,
    clip: Rect,
}

fn texts(shapes: &[ClippedShape]) -> Vec<PaintedText> {
    shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            Shape::Text(shape) => Some(PaintedText {
                text: shape.galley.text().to_owned(),
                left: shape.pos.x,
                right: shape.pos.x + shape.galley.size().x,
                clip: clipped.clip_rect,
            }),
            _ => None,
        })
        .collect()
}

fn find<'a>(painted: &'a [PaintedText], text: &str) -> &'a PaintedText {
    painted
        .iter()
        .find(|item| item.text == text)
        .unwrap_or_else(|| panic!("{text:?} was not painted"))
}

fn body_x() -> f32 {
    ORIGIN.x + ROW_HEADER_WIDTH
}

#[test]
fn only_visible_cells_are_painted() {
    let sheet =
        TestSheet::default()
            .with(0, 0, text("visible"))
            .with(50_000, 50_000, text("hidden"));
    let painted = texts(&paint(&sheet, GridOverlay::default()));
    let _ = find(&painted, "visible");
    assert!(!painted.iter().any(|item| item.text == "hidden"));
}

#[test]
fn the_edited_cell_is_left_to_the_editor() {
    let sheet = TestSheet::default().with(0, 0, text("being edited"));
    let overlay = GridOverlay {
        editing_cell: Some(CellPosition::new(0, 0)),
        ..GridOverlay::default()
    };
    let painted = texts(&paint(&sheet, overlay));
    assert!(!painted.iter().any(|item| item.text == "being edited"));
}

#[test]
fn numbers_align_right_and_text_aligns_left() {
    let sheet = TestSheet::default()
        .with(0, 0, CellValue::Number(42.0))
        .with(0, 1, text("abc"));
    let painted = texts(&paint(&sheet, GridOverlay::default()));
    let number = find(&painted, "42");
    assert!((number.right - (body_x() + 100.0 - CELL_TEXT_PADDING)).abs() < 1.0);
    let label = find(&painted, "abc");
    assert!((label.left - (body_x() + 100.0 + CELL_TEXT_PADDING)).abs() < 1.0);
}

#[test]
fn numbers_that_do_not_fit_show_hashes() {
    let sheet = TestSheet::default().with(0, 0, CellValue::Number(123_456_789_012_345.0));
    let painted = texts(&paint(&sheet, GridOverlay::default()));
    assert!(!painted.iter().any(|item| item.text.contains("123")));
    let hashes = painted
        .iter()
        .find(|item| !item.text.is_empty() && item.text.chars().all(|c| c == '#'))
        .expect("overflowing number shows #");
    assert!(hashes.right - hashes.left <= 100.0);
}

#[test]
fn long_text_spills_into_empty_neighbors_only() {
    let long = "a long label that is much wider than one column";
    let spilling = TestSheet::default().with(0, 0, text(long));
    let painted = texts(&paint(&spilling, GridOverlay::default()));
    assert!(find(&painted, long).clip.max.x > body_x() + 150.0);

    let blocked = TestSheet::default()
        .with(0, 0, text(long))
        .with(0, 1, text("x"));
    let painted = texts(&paint(&blocked, GridOverlay::default()));
    assert!(find(&painted, long).clip.max.x <= body_x() + 100.5);
}

#[test]
fn headers_are_labeled() {
    let painted = texts(&paint(&TestSheet::default(), GridOverlay::default()));
    for label in ["A", "B", "1", "2", "10"] {
        let _ = find(&painted, label);
    }
    let a = find(&painted, "A");
    assert!(a.clip.max.y <= ORIGIN.y + COLUMN_HEADER_HEIGHT + 0.5);
}

#[test]
fn grid_geometry_is_batched_into_two_meshes() {
    let mut sheet = TestSheet::default();
    for row in 0..10 {
        sheet = sheet.with(row, 0, CellValue::Number(row as f64));
    }
    let shapes = paint(&sheet, GridOverlay::default());
    let meshes = shapes
        .iter()
        .filter(|clipped| matches!(clipped.shape, Shape::Mesh(_)))
        .count();
    assert_eq!(meshes, 2, "background and selection border");
}

#[test]
fn the_selection_border_wraps_the_whole_range() {
    let overlay = GridOverlay {
        selection: Selection::single(CellPosition::new(0, 0)).extended_to(CellPosition::new(1, 1)),
        ..GridOverlay::default()
    };
    let shapes = paint(&TestSheet::default(), overlay);
    let border = shapes
        .iter()
        .rev()
        .filter_map(|clipped| match &clipped.shape {
            Shape::Mesh(mesh) => Some(mesh.calc_bounds()),
            _ => None,
        })
        .next()
        .expect("selection border mesh");
    assert!((border.min.x - body_x()).abs() <= 1.0);
    assert!((border.max.x - (body_x() + 200.0)).abs() <= 2.0);
    assert!((border.max.y - (ORIGIN.y + COLUMN_HEADER_HEIGHT + 48.0)).abs() <= 2.0);
}

#[test]
fn text_keeps_spilling_after_its_own_column_scrolls_away() {
    let long = "a long title that spills over several empty columns";
    let sheet = TestSheet::default().with(0, 0, text(long));
    let start = texts(&paint(&sheet, GridOverlay::default()));
    let unscrolled = find(&start, long);
    assert!(unscrolled.right > body_x() + 250.0, "spills past column C");

    for scroll in [50.0, 100.0, 150.0, 200.0, 250.0] {
        let painted = texts(&paint_scrolled(&sheet, GridOverlay::default(), scroll));
        let item = painted
            .iter()
            .find(|item| item.text == long)
            .unwrap_or_else(|| panic!("the text vanished after scrolling {scroll}"));
        assert_eq!(item.left, unscrolled.left - scroll as f32);
        assert!(item.clip.left() >= body_x(), "never over the row headers");
        assert!(item.clip.right() >= item.right, "not cut off on the right");
    }
}

#[test]
fn text_from_a_scrolled_away_column_stops_at_the_next_value() {
    let long = "a long title that spills over several empty columns";
    let sheet = TestSheet::default()
        .with(0, 0, text(long))
        .with(0, 1, CellValue::Number(7.0))
        .with(1, 0, text(long))
        .with(1, 3, CellValue::Number(8.0));
    let painted = texts(&paint_scrolled(&sheet, GridOverlay::default(), 200.0));
    let spilled = painted
        .iter()
        .filter(|item| item.text == long)
        .collect::<Vec<_>>();
    // Row 1 is blocked by B1, which is itself out of view; row 2 reaches D2.
    assert_eq!(spilled.len(), 1);
    assert_eq!(spilled[0].clip.right(), body_x() + 100.0);
}
