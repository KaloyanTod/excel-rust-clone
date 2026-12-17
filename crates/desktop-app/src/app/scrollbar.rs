//! Scrollbars over an unbounded sheet: the thumb pans by pages and recentres.

use super::*;

pub(super) const SCROLLBAR_THICKNESS: f32 = 14.0;

pub(super) const SCROLLBAR_HANDLE_FRACTION: f32 = 0.14;

pub(super) const SCROLLBAR_VIRTUAL_PAGES: f64 = 8.0;

#[derive(Debug, Default)]
pub(super) struct InfiniteScrollbarState {
    position: f32,
    grab_offset: Option<f32>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ScrollbarAxis {
    Horizontal,
    Vertical,
}

impl ScrollbarAxis {
    fn coordinate(self, position: egui::Pos2) -> f32 {
        match self {
            Self::Horizontal => position.x,
            Self::Vertical => position.y,
        }
    }

    fn start(self, rect: egui::Rect) -> f32 {
        self.coordinate(rect.min)
    }

    fn length(self, rect: egui::Rect) -> f32 {
        match self {
            Self::Horizontal => rect.width(),
            Self::Vertical => rect.height(),
        }
    }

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
        let next_start =
            (pointer_coordinate - grab_offset).clamp(axis.start(track), axis.start(track) + travel);
        state.position = ((next_start - axis.start(track)) / travel).clamp(0.0, 1.0);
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

    scrollbar_pan_delta(state.position - previous_position, viewport_extent)
}

pub(super) fn scrollbar_pan_delta(position_delta: f32, viewport_extent: f32) -> f64 {
    if !position_delta.is_finite() || !viewport_extent.is_finite() || viewport_extent <= 0.0 {
        return 0.0;
    }
    f64::from(position_delta) * SCROLLBAR_VIRTUAL_PAGES * f64::from(viewport_extent)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn virtual_scrollbar_drag_scales_to_viewport_pages() {
        assert_eq!(scrollbar_pan_delta(0.25, 600.0), 1_200.0);
        assert_eq!(scrollbar_pan_delta(-0.5, 200.0), -800.0);
        assert_eq!(scrollbar_pan_delta(f32::NAN, 200.0), 0.0);
        assert_eq!(scrollbar_pan_delta(0.5, 0.0), 0.0);
    }
}
