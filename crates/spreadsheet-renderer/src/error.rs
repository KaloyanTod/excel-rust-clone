use thiserror::Error;

/// Failures that can occur while initializing or drawing the spreadsheet.
#[derive(Debug, Error)]
pub enum RenderError {
    /// Creating a presentation surface for the window failed.
    #[error("failed to create the window surface: {0}")]
    CreateSurface(#[from] wgpu::CreateSurfaceError),

    /// No graphics adapter could satisfy the surface requirements.
    #[error("failed to select a compatible graphics adapter: {0}")]
    RequestAdapter(#[from] wgpu::RequestAdapterError),

    /// Creating the logical GPU device failed.
    #[error("failed to create the graphics device: {0}")]
    RequestDevice(#[from] wgpu::RequestDeviceError),

    /// The selected adapter cannot present to the window surface.
    #[error("the window surface exposes no compatible configuration")]
    UnsupportedSurface,

    /// Text shaping or atlas preparation failed.
    #[error("failed to prepare spreadsheet text: {0}")]
    TextPrepare(#[from] glyphon::PrepareError),

    /// Glyphon's prepared text could not be submitted to the render pass.
    #[error("failed to render spreadsheet text: {0}")]
    TextRender(#[from] glyphon::RenderError),

    /// Acquiring the next surface image timed out.
    #[error("surface acquisition timed out")]
    SurfaceTimeout,

    /// The window is currently not visible enough to acquire a surface image.
    #[error("surface is occluded")]
    SurfaceOccluded,

    /// The surface configuration became outdated and was refreshed.
    #[error("surface configuration was outdated and has been refreshed")]
    SurfaceOutdated,

    /// The surface was lost and has been recreated.
    #[error("surface was lost and has been recreated")]
    SurfaceLost,

    /// Surface acquisition produced a validation error.
    #[error("surface acquisition failed validation")]
    SurfaceValidation,

    /// The graphics device reported a validation error.
    #[error("the graphics device reported a validation error")]
    DeviceValidation,

    /// The graphics backend reported an internal error.
    #[error("the graphics backend reported an internal error")]
    DeviceInternal,

    /// The graphics device was lost.
    #[error("the graphics device was lost")]
    DeviceLost,

    /// The graphics device exhausted available memory.
    #[error("the graphics device ran out of memory")]
    OutOfMemory,
}

impl RenderError {
    /// Returns whether drawing can be attempted again without rebuilding the app.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::SurfaceTimeout
                | Self::SurfaceOccluded
                | Self::SurfaceOutdated
                | Self::SurfaceLost
        )
    }

    /// Returns whether the application must exit to avoid repeated allocation failures.
    #[must_use]
    pub const fn is_out_of_memory(&self) -> bool {
        matches!(self, Self::OutOfMemory)
    }
}
