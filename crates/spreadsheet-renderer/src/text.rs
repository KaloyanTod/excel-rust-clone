use glyphon::{
    Attrs, Buffer, Cache, Color, Family, FontSystem, Metrics, Resolution, Shaping, SwashCache,
    TextArea, TextAtlas, TextBounds, TextRenderer as GlyphonRenderer, Viewport as GlyphonViewport,
    Wrap,
};

use crate::{RenderError, geometry::Rect};

const CELL_FONT_SIZE: f32 = 14.0;
const CELL_LINE_HEIGHT: f32 = 18.0;
const TEXT_PADDING_X: f32 = 5.0;

#[derive(Debug, Clone)]
pub(crate) struct TextItem {
    pub(crate) text: String,
    pub(crate) rect: Rect,
    pub(crate) clip: Rect,
    pub(crate) color: [u8; 3],
    pub(crate) zoom_with_sheet: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TextRenderScale {
    pub(crate) physical_width: u32,
    pub(crate) physical_height: u32,
    pub(crate) pixels_per_point: f32,
    pub(crate) spreadsheet_zoom: f32,
}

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
        render_scale: TextRenderScale,
        items: &[TextItem],
    ) -> Result<(), RenderError> {
        self.viewport.update(
            queue,
            Resolution {
                width: render_scale.physical_width.max(1),
                height: render_scale.physical_height.max(1),
            },
        );
        while self.buffers.len() < items.len() {
            self.buffers.push(Buffer::new(
                &mut self.font_system,
                Metrics::new(CELL_FONT_SIZE, CELL_LINE_HEIGHT),
            ));
        }
        let scale = render_scale.pixels_per_point.max(0.1);
        for (buffer, item) in self.buffers.iter_mut().zip(items) {
            let metrics = item_metrics(item, render_scale.spreadsheet_zoom);
            buffer.set_metrics(Metrics::new(metrics.font_size, metrics.line_height));
            buffer.set_wrap(Wrap::None);
            buffer.set_size(
                Some((item.rect.width - metrics.padding_x * 2.0).max(0.0)),
                Some(item.rect.height.max(metrics.line_height)),
            );
            buffer.set_text(
                &item.text,
                &Attrs::new().family(Family::SansSerif),
                Shaping::Advanced,
                None,
            );
            buffer.shape_until_scroll(&mut self.font_system, true);
        }
        let areas = self.buffers.iter().zip(items).map(|(buffer, item)| {
            let metrics = item_metrics(item, render_scale.spreadsheet_zoom);
            TextArea {
                buffer,
                left: (item.rect.x + metrics.padding_x) * scale,
                top: (item.rect.y + (item.rect.height - metrics.line_height).max(0.0) * 0.5)
                    * scale,
                scale,
                bounds: physical_bounds(item.clip, scale),
                default_color: Color::rgb(item.color[0], item.color[1], item.color[2]),
                custom_glyphs: &[],
            }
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

    pub(crate) fn render(&self, pass: &mut wgpu::RenderPass<'static>) -> Result<(), RenderError> {
        self.renderer
            .render(&self.atlas, &self.viewport, pass)
            .map_err(RenderError::from)
    }

    pub(crate) fn trim(&mut self) {
        self.atlas.trim();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TextMetrics {
    font_size: f32,
    line_height: f32,
    padding_x: f32,
}

fn scaled_text_metrics(zoom: f32) -> TextMetrics {
    let zoom = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    TextMetrics {
        font_size: CELL_FONT_SIZE * zoom,
        line_height: CELL_LINE_HEIGHT * zoom,
        padding_x: TEXT_PADDING_X * zoom,
    }
}

fn item_metrics(item: &TextItem, spreadsheet_zoom: f32) -> TextMetrics {
    scaled_text_metrics(if item.zoom_with_sheet {
        spreadsheet_zoom
    } else {
        1.0
    })
}

fn physical_bounds(rect: Rect, scale: f32) -> TextBounds {
    TextBounds {
        left: (rect.x * scale).ceil() as i32,
        top: (rect.y * scale).ceil() as i32,
        right: (rect.right() * scale).floor() as i32,
        bottom: (rect.bottom() * scale).floor() as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::{CELL_FONT_SIZE, CELL_LINE_HEIGHT, TEXT_PADDING_X, scaled_text_metrics};

    #[test]
    fn spreadsheet_zoom_scales_text_without_using_display_dpi() {
        let metrics = scaled_text_metrics(1.5);
        assert_eq!(metrics.font_size, CELL_FONT_SIZE * 1.5);
        assert_eq!(metrics.line_height, CELL_LINE_HEIGHT * 1.5);
        assert_eq!(metrics.padding_x, TEXT_PADDING_X * 1.5);
        assert_eq!(scaled_text_metrics(f32::NAN), scaled_text_metrics(1.0));
    }
}
