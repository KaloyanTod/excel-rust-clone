use std::borrow::Cow;

use glyphon::{
    Attrs, Buffer, Cache, Color, Family, FontSystem, Metrics, Resolution, Shaping, SwashCache,
    TextArea, TextAtlas, TextBounds, TextRenderer as GlyphonRenderer, Viewport as GlyphonViewport,
    Wrap,
};

use crate::{RenderError, geometry::Rect};

const CELL_FONT_SIZE: f32 = 14.0;
const CELL_LINE_HEIGHT: f32 = 18.0;
const TEXT_PADDING_X: f32 = 5.0;

/// One logical, independently clipped piece of spreadsheet text.
pub(crate) struct TextItem<'a> {
    pub(crate) text: Cow<'a, str>,
    pub(crate) rect: Rect,
    pub(crate) clip: Rect,
    pub(crate) color: [u8; 3],
}

impl<'a> TextItem<'a> {
    pub(crate) fn owned(text: String, rect: Rect, clip: Rect, color: [u8; 3]) -> Self {
        Self {
            text: Cow::Owned(text),
            rect,
            clip,
            color,
        }
    }
}

/// Persistent glyphon resources and a reusable pool of shaped text buffers.
pub(crate) struct SpreadsheetText {
    font_system: FontSystem,
    swash_cache: SwashCache,
    viewport: GlyphonViewport,
    atlas: TextAtlas,
    renderer: GlyphonRenderer,
    buffers: Vec<Buffer>,
}

impl SpreadsheetText {
    pub(crate) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Self {
        let font_system = FontSystem::new();
        let swash_cache = SwashCache::new();
        let cache = Cache::new(device);
        let viewport = GlyphonViewport::new(device, &cache);
        let mut atlas = TextAtlas::new(device, queue, &cache, format);
        let renderer =
            GlyphonRenderer::new(&mut atlas, device, wgpu::MultisampleState::default(), None);

        Self {
            font_system,
            swash_cache,
            viewport,
            atlas,
            renderer,
            buffers: Vec::new(),
        }
    }

    pub(crate) fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        physical_width: u32,
        physical_height: u32,
        scale_factor: f64,
        items: &[TextItem<'_>],
    ) -> Result<(), RenderError> {
        self.viewport.update(
            queue,
            Resolution {
                width: physical_width,
                height: physical_height,
            },
        );

        while self.buffers.len() < items.len() {
            self.buffers.push(Buffer::new(
                &mut self.font_system,
                Metrics::new(CELL_FONT_SIZE, CELL_LINE_HEIGHT),
            ));
        }

        for (buffer, item) in self.buffers.iter_mut().zip(items) {
            let available_width = (item.rect.width - TEXT_PADDING_X * 2.0).max(0.0);
            buffer.set_metrics(Metrics::new(CELL_FONT_SIZE, CELL_LINE_HEIGHT));
            buffer.set_wrap(Wrap::None);
            buffer.set_size(
                Some(available_width),
                Some(item.rect.height.max(CELL_LINE_HEIGHT)),
            );
            buffer.set_text(
                item.text.as_ref(),
                &Attrs::new().family(Family::SansSerif),
                Shaping::Advanced,
                None,
            );
            buffer.shape_until_scroll(&mut self.font_system, true);
        }

        let scale = scale_factor.max(0.1) as f32;
        let areas = self
            .buffers
            .iter()
            .zip(items)
            .map(|(buffer, item)| TextArea {
                buffer,
                left: (item.rect.x + TEXT_PADDING_X) * scale,
                top: (item.rect.y + (item.rect.height - CELL_LINE_HEIGHT).max(0.0) * 0.5) * scale,
                scale,
                bounds: physical_bounds(item.clip, scale),
                default_color: Color::rgb(item.color[0], item.color[1], item.color[2]),
                custom_glyphs: &[],
            });

        self.renderer.prepare(
            device,
            queue,
            &mut self.font_system,
            &mut self.atlas,
            &self.viewport,
            areas,
            &mut self.swash_cache,
        )?;

        Ok(())
    }

    pub(crate) fn render(&self, pass: &mut wgpu::RenderPass<'_>) -> Result<(), RenderError> {
        self.renderer
            .render(&self.atlas, &self.viewport, pass)
            .map_err(RenderError::from)
    }

    pub(crate) fn trim(&mut self) {
        self.atlas.trim();
    }
}

fn physical_bounds(rect: Rect, scale: f32) -> TextBounds {
    TextBounds {
        left: (rect.x * scale).ceil() as i32,
        top: (rect.y * scale).ceil() as i32,
        right: ((rect.x + rect.width) * scale).floor() as i32,
        bottom: ((rect.y + rect.height) * scale).floor() as i32,
    }
}
