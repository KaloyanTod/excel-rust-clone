//! Starting the engine thread on the workbook file, and the demo cells of a new workbook.

use super::*;

pub(super) const DEFAULT_WORKBOOK_FILE: &str = "workbook.redb";

pub(super) const WORKBOOK_PATH_ENV: &str = "EXCEL_RUST_WORKBOOK";

impl SpreadsheetApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        cc.egui_ctx.set_theme(egui::Theme::Light);
        // Ctrl+- and Ctrl++ belong to row deletion and insertion, as in
        // Excel; spreadsheet zoom stays on Ctrl+wheel and the View menu.
        cc.egui_ctx
            .options_mut(|options| options.zoom_with_keyboard = false);
        let (event_sender, engine_events) = mpsc::channel();
        let repaint = cc.egui_ctx.clone();
        let path = workbook_path();
        let engine = spawn_engine(
            EngineConfig {
                seed_new_workbook: demonstration_cells(),
                ..EngineConfig::default()
            },
            move |events| {
                let (port, worker) =
                    spawn_native_worker_for_path(path, move |event| events.send(event))?;
                Ok(StorageStart {
                    port: Box::new(port),
                    join: Box::new(move || {
                        if let Err(error) = worker.join() {
                            tracing::error!(%error, "storage worker stopped with an error");
                        }
                    }),
                })
            },
            move |batch| {
                if event_sender.send(batch).is_ok() {
                    tracing::trace!(repaint_reason = "engine events", "requesting repaint");
                    repaint.request_repaint();
                }
            },
        )?;
        let session = WorkbookSession::new();
        let rendering = RendererController::new(session.sheet());
        Ok(Self {
            session,
            engine: Some(engine),
            engine_events,
            rendering,
            resize: None,
            resize_press_consumed: false,
            drag_selecting: false,
            focused_editor: None,
            return_focus_to_grid: false,
            name_box: NameBox::default(),
            horizontal_scrollbar: InfiniteScrollbarState::default(),
            vertical_scrollbar: InfiniteScrollbarState::default(),
            exit_sent: false,
        })
    }
}

pub(super) fn demonstration_cells() -> Vec<(CellPosition, String)> {
    [
        ((0, 0), "Spreadsheet Renderer"),
        ((1, 0), "123.45"),
        ((1, 1), "Editable"),
        ((3, 2), "Rust + eframe + egui"),
    ]
    .into_iter()
    .map(|((row, column), text)| (CellPosition::new(row, column), text.to_owned()))
    .collect()
}

pub(super) fn workbook_path() -> PathBuf {
    std::env::var_os(WORKBOOK_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKBOOK_FILE))
}
