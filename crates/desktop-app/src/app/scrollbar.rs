//! Scrollbars over an unbounded sheet: the thumb pans by pages and recentres,
//! and keeps panning while it is held at an end of its track.

use super::*;

/// Width of the vertical and height of the horizontal scrollbar, in points.
pub(super) const SCROLLBAR_THICKNESS: f32 = 14.0;

/// The thumb's length as a part of the track.
pub(super) const SCROLLBAR_HANDLE_FRACTION: f32 = 0.14;

/// Screens panned by moving the thumb along the whole track.
pub(super) const SCROLLBAR_VIRTUAL_PAGES: f64 = 8.0;

/// Pages panned per second while the thumb is held at an end of its track.
/// Each further thumb length the pointer is past the end adds as much again.
pub(super) const SCROLLBAR_HELD_PAGES_PER_SECOND: f64 = 4.0;

/// Longest frame counted while the thumb is held, so a stall is not a jump.
const LONGEST_HELD_FRAME: f32 = 0.1;

/// One scrollbar between frames. The position is only where the thumb is on
/// its track, not where the view is on the sheet.
#[derive(Debug, Default)]
pub(super) struct InfiniteScrollbarState {
    position: f32,
    grab_offset: Option<f32>,
}

/// The direction a scrollbar moves in; its methods pick x or y.
#[derive(Debug, Clone, Copy)]
pub(super) enum ScrollbarAxis {
    Horizontal,
    Vertical,
}

impl ScrollbarAxis {
    /// The part of a pointer position that lies along the track.
    fn coordinate(self, position: egui::Pos2) -> f32 {
        match self {
            Self::Horizontal => position.x,
            Self::Vertical => position.y,
        }
    }

    /// Where the track begins.
    fn start(self, rect: egui::Rect) -> f32 {
        self.coordinate(rect.min)
    }

    /// How long the track is.
    fn length(self, rect: egui::Rect) -> f32 {
        match self {
            Self::Horizontal => rect.width(),
            Self::Vertical => rect.height(),
        }
    }

    /// The rectangle of a thumb that begins at `start` on the track.
    fn handle_rect(self, track: egui::Rect, start: f32, length: f32) -> egui::Rect {
        match self {
            Self::Horizontal => egui::Rect::from_min_max(
                egui::pos2(start, track.min.y),
                egui::pos2(start + length, track.max.y),
            ),
            Self::Vertical => egui::Rect::from_min_max(
                egui::pos2(track.min.x, start),
                egui::pos2(track.max.x, start + length),
            ),
        }
    }
}

impl SpreadsheetApp {
    /// Shows both scrollbars and scrolls the grid by what they report.
    pub(super) fn scrollbars_ui(
        &mut self,
        ui: &mut egui::Ui,
        horizontal_rect: egui::Rect,
        vertical_rect: egui::Rect,
        outer_rect: egui::Rect,
    ) {
        let body = self.rendering.grid_body_rect();
        let enabled = self.session.close_state() == CloseState::Open;
        let horizontal_delta = infinite_scrollbar(
            ui,
            horizontal_rect,
            ui.id().with("horizontal_scrollbar"),
            ScrollbarAxis::Horizontal,
            &mut self.horizontal_scrollbar,
            self.rendering.is_at_horizontal_start(),
            body.width,
            enabled,
        );
        let vertical_delta = infinite_scrollbar(
            ui,
            vertical_rect,
            ui.id().with("vertical_scrollbar"),
            ScrollbarAxis::Vertical,
            &mut self.vertical_scrollbar,
            self.rendering.is_at_vertical_start(),
            body.height,
            enabled,
        );
        if horizontal_delta != 0.0 || vertical_delta != 0.0 {
            let _ = self
                .rendering
                .pan_by(self.session.sheet(), horizontal_delta, vertical_delta);
        }

        let corner = egui::Rect::from_min_max(
            egui::pos2(horizontal_rect.max.x, vertical_rect.max.y),
            outer_rect.max,
        );
        ui.painter()
            .rect_filled(corner, 0.0, ui.visuals().extreme_bg_color);
    }
}

/// Shows one scrollbar and returns how far to pan, in points.
///
/// Moving the thumb pans in proportion, up to [`SCROLLBAR_VIRTUAL_PAGES`]
/// screens. Holding it at an end keeps panning. On release the thumb returns
/// to the middle, or to the start when the view is at the first row or
/// column (`at_start`), so the next drag can go either way.
#[allow(clippy::too_many_arguments)]
pub(super) fn infinite_scrollbar(
    ui: &mut egui::Ui,
    track: egui::Rect,
    id: egui::Id,
    axis: ScrollbarAxis,
    state: &mut InfiniteScrollbarState,
    at_start: bool,
    viewport_extent: f32,
    enabled: bool,
) -> f64 {
    let sense = if enabled {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(track, id, sense);
    let track_length = axis.length(track);
    if track_length <= 0.0 || !track_length.is_finite() {
        state.grab_offset = None;
        return 0.0;
    }

    let handle_length = (track_length * SCROLLBAR_HANDLE_FRACTION)
        .max(SCROLLBAR_THICKNESS * 2.0)
        .min(track_length);
    let travel = (track_length - handle_length).max(0.0);
    let pointer_down = enabled && response.is_pointer_button_down_on();
    if !pointer_down {
        state.grab_offset = None;
        state.position = if at_start { 0.0 } else { 0.5 };
    }

    let previous_position = state.position;
    let previous_start = axis.start(track) + state.position * travel;
    let previous_handle = axis.handle_rect(track, previous_start, handle_length);
    let mut held_delta = 0.0;
    if pointer_down
        && travel > 0.0
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let pointer_coordinate = axis.coordinate(pointer);
        let grab_offset = *state.grab_offset.get_or_insert_with(|| {
            if previous_handle.contains(pointer) {
                pointer_coordinate - previous_start
            } else {
                handle_length * 0.5
            }
        });
        let wanted_start = pointer_coordinate - grab_offset;
        let (first_start, last_start) = (axis.start(track), axis.start(track) + travel);
        let next_start = wanted_start.clamp(first_start, last_start);
        state.position = ((next_start - axis.start(track)) / travel).clamp(0.0, 1.0);

        // The sheet goes on where the track ends, so the thumb must not feel
        // like the end of the sheet. A window without focus may never hear
        // that the button was released.
        let direction = if !ui.input(|input| input.focused) {
            0.0
        } else if wanted_start >= last_start {
            1.0
        } else if wanted_start <= first_start && !at_start {
            -1.0
        } else {
            0.0
        };
        if direction != 0.0 {
            let past_end = (wanted_start - next_start).abs() / handle_length;
            let seconds = ui.input(|input| input.stable_dt.min(LONGEST_HELD_FRAME));
            held_delta = direction
                * SCROLLBAR_HELD_PAGES_PER_SECOND
                * f64::from((1.0 + past_end) * seconds * viewport_extent.max(0.0));
            ui.ctx().request_repaint();
        }
    }

    let handle_start = axis.start(track) + state.position * travel;
    let handle = axis
        .handle_rect(track, handle_start, handle_length)
        .shrink2(match axis {
            ScrollbarAxis::Horizontal => egui::vec2(1.0, 2.0),
            ScrollbarAxis::Vertical => egui::vec2(2.0, 1.0),
        });
    let visuals = ui.visuals();
    ui.painter()
        .rect_filled(track, 0.0, visuals.extreme_bg_color);
    let widget_visuals = if pointer_down {
        &visuals.widgets.active
    } else if response
        .hover_pos()
        .is_some_and(|pointer| handle.contains(pointer))
    {
        &visuals.widgets.hovered
    } else {
        &visuals.widgets.inactive
    };
    ui.painter()
        .rect_filled(handle, widget_visuals.corner_radius, widget_visuals.bg_fill);
    if response.hovered() {
        ui.ctx().set_cursor_icon(if pointer_down {
            egui::CursorIcon::Grabbing
        } else {
            egui::CursorIcon::Grab
        });
    }

    scrollbar_pan_delta(state.position - previous_position, viewport_extent) + held_delta
}

/// Points to pan for a move of the thumb by `position_delta` of its track.
pub(super) fn scrollbar_pan_delta(position_delta: f32, viewport_extent: f32) -> f64 {
    if !position_delta.is_finite() || !viewport_extent.is_finite() || viewport_extent <= 0.0 {
        return 0.0;
    }
    f64::from(position_delta) * SCROLLBAR_VIRTUAL_PAGES * f64::from(viewport_extent)
}

#[cfg(test)]
mod tests {

    use super::*;

    fn track_from(left: f32, length: f32) -> egui::Rect {
        egui::Rect::from_min_size(
            egui::pos2(left, 0.0),
            egui::vec2(length, SCROLLBAR_THICKNESS),
        )
    }

    const EXTENT: f32 = 1_000.0;

    /// A horizontal scrollbar driven frame by frame at 60 frames a second.
    struct Track {
        rect: egui::Rect,
        focused: bool,
        context: egui::Context,
        state: InfiniteScrollbarState,
        time: f64,
        /// Distance panned from the first column.
        panned: f64,
        repaint_soon: bool,
    }

    impl Track {
        fn new() -> Self {
            Self::with_rect(track_from(0.0, 1_000.0))
        }

        fn with_rect(rect: egui::Rect) -> Self {
            let mut track = Self {
                rect,
                focused: true,
                context: egui::Context::default(),
                state: InfiniteScrollbarState::default(),
                time: 0.0,
                panned: 0.0,
                repaint_soon: false,
            };
            track.frame(vec![]);
            track
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(2_000.0, 600.0),
                )),
                time: Some(self.time),
                focused: self.focused,
                events,
                ..Default::default()
            };
            let (rect, state, panned) = (self.rect, &mut self.state, &mut self.panned);
            let output = self.context.run_ui(input, |ui| {
                let delta = infinite_scrollbar(
                    ui,
                    rect,
                    egui::Id::new("track"),
                    ScrollbarAxis::Horizontal,
                    state,
                    *panned <= 0.0,
                    EXTENT,
                    true,
                );
                *panned = (*panned + delta).max(0.0);
            });
            self.repaint_soon = output
                .viewport_output
                .values()
                .any(|viewport| viewport.repaint_delay.is_zero());
            output.drop_without_applying_deltas();
        }

        fn frames(&mut self, count: usize) {
            for _ in 0..count {
                self.frame(vec![]);
            }
        }

        fn button(&mut self, x: f32, pressed: bool) {
            self.frame(vec![egui::Event::PointerButton {
                pos: egui::pos2(x, 5.0),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }

        fn drag_to(&mut self, x: f32) {
            self.frame(vec![egui::Event::PointerMoved(egui::pos2(x, 5.0))]);
        }

        fn grab(&mut self, x: f32) {
            self.drag_to(x);
            self.button(x, true);
        }
    }

    #[test]
    fn holding_the_thumb_at_the_end_keeps_scrolling() {
        let mut track = Track::new();
        track.grab(70.0);
        // The thumb is 140 wide, so the pointer reaches the end at 930.
        track.drag_to(929.0);
        let at_the_end = track.panned;
        assert!((at_the_end - 8.0 * f64::from(EXTENT)).abs() < 20.0);
        track.frames(60);
        assert_eq!(track.panned, at_the_end, "short of the end it stays put");

        track.drag_to(990.0);
        track.frames(60);
        let near = track.panned - at_the_end;
        assert!(near > f64::from(EXTENT), "one second moved only {near}");
        assert!(track.repaint_soon, "the next frame must not wait for input");

        let before = track.panned;
        track.drag_to(1_800.0);
        track.frames(60);
        assert!(track.panned - before > near * 2.0, "further out is faster");

        track.button(1_800.0, false);
        track.frames(5);
        let released = track.panned;
        track.frames(60);
        assert_eq!(track.panned, released);
        assert!(!track.repaint_soon, "idle must not repaint");
    }

    #[test]
    fn holding_the_thumb_at_the_start_scrolls_back_to_the_first_column() {
        let mut track = Track::new();
        track.grab(70.0);
        track.drag_to(1_200.0);
        track.frames(120);
        track.button(1_200.0, false);
        track.frames(2);
        assert!(track.panned > 12.0 * f64::from(EXTENT));

        track.grab(500.0);
        track.drag_to(-200.0);
        track.frames(600);
        assert_eq!(track.panned, 0.0);
        track.frames(5);
        assert!(!track.repaint_soon, "nothing is left to scroll");
    }

    #[test]
    fn the_end_is_recognized_wherever_the_track_lies() {
        for step in 0..200 {
            let left = step as f32 * 0.37;
            let length = 700.0 + step as f32 * 3.1;
            let mut track = Track::with_rect(track_from(left, length));
            track.grab(left + 5.0);
            track.drag_to(left + length + 50.0);
            let at_the_end = track.panned;
            track.frames(10);
            assert!(track.panned > at_the_end, "track at {left}, {length} long");
        }
    }

    #[test]
    fn a_release_lost_with_the_focus_does_not_scroll_forever() {
        let mut track = Track::new();
        track.grab(70.0);
        track.drag_to(1_200.0);
        track.frames(5);
        // Alt+Tab: the button goes up over another window.
        track.focused = false;
        track.frame(vec![egui::Event::WindowFocused(false)]);
        let left_at = track.panned;
        track.frames(60);
        assert_eq!(track.panned, left_at);
        assert!(!track.repaint_soon, "idle must not repaint");
    }

    #[test]
    fn pressing_the_thumb_without_moving_does_not_scroll() {
        let mut track = Track::new();
        track.grab(70.0);
        track.frames(30);
        assert_eq!(track.panned, 0.0);
    }

    #[test]
    fn virtual_scrollbar_drag_scales_to_viewport_pages() {
        assert_eq!(scrollbar_pan_delta(0.25, 600.0), 1_200.0);
        assert_eq!(scrollbar_pan_delta(-0.5, 200.0), -800.0);
        assert_eq!(scrollbar_pan_delta(f32::NAN, 200.0), 0.0);
        assert_eq!(scrollbar_pan_delta(0.5, 0.0), 0.0);
    }
}
