use thiserror::Error;

/// Failures produced while preparing or painting the spreadsheet callback.
#[derive(Debug, Error)]
pub enum RenderError {
    /// Text shaping or atlas preparation failed.
    #[error("failed to prepare spreadsheet text: {0}")]
    TextPrepare(#[from] glyphon::PrepareError),

    /// Glyphon's prepared text could not be submitted to the render pass.
    #[error("failed to render spreadsheet text: {0}")]
    TextRender(#[from] glyphon::RenderError),

    /// The callback was installed without its persistent GPU resources.
    #[error("spreadsheet callback GPU resources are missing")]
    MissingCallbackResources,
}
