//! Menus, the formula bar and the status bar.

use super::*;

impl SpreadsheetApp {
    /// The row under the toolbar: the name box, then the formula bar.
    ///
    /// The formula bar edits the session's buffer, the same one the in-cell
    /// editor uses, so both always show the same text. Enter commits, Escape
    /// cancels, and both give the keyboard back to the grid.
    pub(super) fn formula_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let selection = selection_label(self.session.selection());
            let session = &mut self.session;
            if self
                .name_box
                .show(ui, &selection, |name| session.go_to(name))
            {
                self.return_focus_to_grid = true;
            }
            ui.separator();
            ui.label("fx");
            let editing = self.session.editing();
            let formula_active = editing.is_some_and(|edit| edit.target == EditTarget::Formula);
            let enabled = self.session.accepts_edits() && (editing.is_none() || formula_active);
            let response = ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(self.session.edit_buffer_mut())
                    .desired_width(f32::INFINITY)
                    .id_salt("formula_editor"),
            );
            if response.gained_focus() && editing.is_none() {
                self.session.begin_edit(EditTarget::Formula, None);
            }
            if formula_active && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                let _ = self.session.commit_edit(false);
                response.surrender_focus();
                self.return_focus_to_grid = true;
            } else if formula_active && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                self.session.cancel_edit();
                response.surrender_focus();
                self.return_focus_to_grid = true;
            }
        });
    }

    /// Everything above the grid: menus, the toolbar and the formula bar.
    pub(super) fn chrome(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Save    Ctrl+S").clicked() {
                    self.save();
                    ui.close();
                }
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    ui.close();
                }
            });
            ui.menu_button("Edit", |ui| {
                if ui
                    .add_enabled(self.session.can_undo(), egui::Button::new("Undo    Ctrl+Z"))
                    .clicked()
                {
                    self.session.undo();
                    ui.close();
                }
                if ui
                    .add_enabled(self.session.can_redo(), egui::Button::new("Redo    Ctrl+Y"))
                    .clicked()
                {
                    self.session.redo();
                    ui.close();
                }
                ui.separator();
                if ui.button("Edit cell    F2").clicked() {
                    self.session.begin_edit(EditTarget::Cell, None);
                    ui.close();
                }
                if ui.button("Clear    Delete").clicked() {
                    self.session.clear_selection();
                    ui.close();
                }
                ui.separator();
                if ui.button("Insert rows above    Ctrl+Shift+=").clicked() {
                    self.session.insert_rows();
                    ui.close();
                }
                if ui.button("Insert columns left").clicked() {
                    self.session.insert_columns();
                    ui.close();
                }
                if ui.button("Delete rows    Ctrl+-").clicked() {
                    self.session.delete_rows();
                    ui.close();
                }
                if ui.button("Delete columns").clicked() {
                    self.session.delete_columns();
                    ui.close();
                }
            });
            ui.menu_button("View", |ui| {
                for (label, zoom) in [("50%", 0.5), ("100%", 1.0), ("150%", 1.5), ("200%", 2.0)] {
                    if ui.button(label).clicked() {
                        self.set_zoom(zoom);
                        ui.close();
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.session.can_undo(), egui::Button::new("Undo"))
                .clicked()
            {
                self.session.undo();
            }
            if ui
                .add_enabled(self.session.can_redo(), egui::Button::new("Redo"))
                .clicked()
            {
                self.session.redo();
            }
            ui.separator();
            ui.label(format!("Zoom: {:.0}%", self.rendering.zoom() * 100.0));
        });
        self.formula_bar(ui);
        ui.separator();
    }

    /// The line under the grid: the last status message, the selection, cache use
    /// and, on the right, the zoom, the selection's totals and unsaved work.
    pub(super) fn status_bar(&mut self, ui: &mut egui::Ui) {
        let totals = self
            .session
            .selection_stats()
            .and_then(|stats| stats.status_text());
        let stats = self.session.engine_state();
        ui.horizontal(|ui| {
            ui.label(self.session.status());
            ui.separator();
            ui.label(selection_label(self.session.selection()));
            ui.separator();
            ui.label(format!(
                "Cache: {} chunks / {} KiB",
                stats.resident_chunks,
                stats.resident_bytes / 1024
            ));
            if stats.unreadable_chunks > 0 {
                ui.separator();
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("{} unreadable chunks", stats.unreadable_chunks),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{:.0}%", self.rendering.zoom() * 100.0));
                if let Some(totals) = totals {
                    ui.separator();
                    ui.label(totals);
                }
                if stats.unsaved {
                    ui.separator();
                    ui.label("Unsaved changes");
                }
            });
        });
    }
}

/// The cell's name, such as `B12`.
pub(super) fn cell_label(position: CellPosition) -> String {
    column_label(position.column).map_or_else(
        |_| format!("R{}C{}", position.row.saturating_add(1), position.column),
        |column| format!("{column}{}", position.row.saturating_add(1)),
    )
}

/// The name of the selected cell, or of the range as `A1:C9`.
pub(super) fn selection_label(selection: Selection) -> String {
    let range = selection.range();
    let first = CellPosition::new(range.start_row, range.start_column);
    if selection.is_single() {
        cell_label(first)
    } else {
        let last = CellPosition::new(range.end_row - 1, range.end_column - 1);
        format!("{}:{}", cell_label(first), cell_label(last))
    }
}

#[cfg(test)]
mod tests {
    use spreadsheet_core::{CellPosition, Selection};

    use super::*;

    #[test]
    fn selection_labels_use_a1_notation() {
        let single = Selection::single(CellPosition::new(0, 0));
        assert_eq!(selection_label(single), "A1");
        let range = single.extended_to(CellPosition::new(9, 27));
        assert_eq!(selection_label(range), "A1:AB10");
    }
}
