use std::borrow::Cow;

use glyphon::{
    Attrs, Buffer, Cache, Color, Cursor, Family, FontSystem, Metrics, Resolution, Shaping,
    SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer as GlyphonRenderer,
    Viewport as GlyphonViewport, Wrap,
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
    pub(crate) caret_byte_index: Option<usize>,
}

impl<'a> TextItem<'a> {
    pub(crate) fn owned(text: String, rect: Rect, clip: Rect, color: [u8; 3]) -> Self {
        Self {
            text: Cow::Owned(text),
            rect,
            clip,
            color,
            caret_byte_index: None,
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
    ) -> Result<Option<Rect>, RenderError> {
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

        let scale = scale_factor.max(0.1) as f32;
        let mut caret = None;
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
            if caret.is_none()
                && let Some(byte_index) = item.caret_byte_index
            {
                caret = shaped_caret_rect(buffer, item, byte_index, scale);
            }
        }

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

        Ok(caret)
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

fn shaped_caret_rect(
    buffer: &Buffer,
    item: &TextItem<'_>,
    requested_byte_index: usize,
    scale: f32,
) -> Option<Rect> {
    let byte_index = preceding_char_boundary(item.text.as_ref(), requested_byte_index);
    let (cursor_x, line_top) = buffer.cursor_position(&Cursor::new(0, byte_index))?;
    positioned_caret_rect(item, cursor_x, line_top, scale)
}

fn positioned_caret_rect(
    item: &TextItem<'_>,
    cursor_x: f32,
    line_top: f32,
    scale: f32,
) -> Option<Rect> {
    let vertical_offset = (item.rect.height - CELL_LINE_HEIGHT).max(0.0) * 0.5;
    let width = 1.0 / scale.max(0.1);
    let preferred_x = item.rect.x + TEXT_PADDING_X + cursor_x;
    let maximum_x = (item.clip.right() - width).max(item.clip.x);
    let caret = Rect {
        x: preferred_x.clamp(item.clip.x, maximum_x),
        y: item.rect.y + vertical_offset + line_top,
        width,
        height: CELL_LINE_HEIGHT,
    };
    caret.intersection(item.clip)
}

fn preceding_char_boundary(text: &str, requested: usize) -> usize {
    let mut index = requested.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn physical_bounds(rect: Rect, scale: f32) -> TextBounds {
    TextBounds {
        left: (rect.x * scale).ceil() as i32,
        top: (rect.y * scale).ceil() as i32,
        right: ((rect.x + rect.width) * scale).floor() as i32,
        bottom: ((rect.y + rect.height) * scale).floor() as i32,
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use glyphon::{Attrs, Buffer, Cursor, Family, FontSystem, Metrics, Shaping, Wrap};

    use super::{
        CELL_FONT_SIZE, CELL_LINE_HEIGHT, TextItem, positioned_caret_rect, preceding_char_boundary,
        shaped_caret_rect,
    };
    use crate::geometry::Rect;

    #[test]
    fn caret_byte_index_is_clamped_to_a_preceding_character_boundary() {
        let text = "aβz";

        assert_eq!(preceding_char_boundary(text, usize::MAX), text.len());
        assert_eq!(preceding_char_boundary(text, 2), 1);
        assert_eq!(preceding_char_boundary(text, 3), 3);
    }

    #[test]
    fn caret_geometry_uses_text_origin_dpi_width_and_vertical_centering() {
        let item = TextItem {
            text: Cow::Borrowed("abc"),
            rect: Rect {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 22.0,
            },
            clip: Rect {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 22.0,
            },
            color: [0, 0, 0],
            caret_byte_index: Some(3),
        };

        assert_eq!(
            positioned_caret_rect(&item, 30.0, 0.0, 2.0),
            Some(Rect {
                x: 45.0,
                y: 22.0,
                width: 0.5,
                height: 18.0,
            })
        );
    }

    #[test]
    fn caret_geometry_is_kept_inside_the_visible_cell() {
        let item = TextItem {
            text: Cow::Borrowed("long"),
            rect: Rect {
                x: 10.0,
                y: 20.0,
                width: 40.0,
                height: 20.0,
            },
            clip: Rect {
                x: 20.0,
                y: 20.0,
                width: 30.0,
                height: 20.0,
            },
            color: [0, 0, 0],
            caret_byte_index: Some(4),
        };

        assert_eq!(
            positioned_caret_rect(&item, 100.0, 0.0, 1.0),
            Some(Rect {
                x: 49.0,
                y: 21.0,
                width: 1.0,
                height: 18.0,
            })
        );
        assert_eq!(
            positioned_caret_rect(&item, 5.0, 0.0, 1.0),
            Some(Rect {
                x: 20.0,
                y: 21.0,
                width: 1.0,
                height: 18.0,
            })
        );
    }

    #[test]
    fn an_empty_shaped_editor_has_a_starting_caret_position() {
        let mut font_system = FontSystem::new();
        let mut buffer = Buffer::new(
            &mut font_system,
            Metrics::new(CELL_FONT_SIZE, CELL_LINE_HEIGHT),
        );
        buffer.set_wrap(Wrap::None);
        buffer.set_size(Some(90.0), Some(22.0));
        buffer.set_text(
            "",
            &Attrs::new().family(Family::SansSerif),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut font_system, true);

        let item = TextItem {
            text: Cow::Borrowed(""),
            rect: Rect {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 22.0,
            },
            clip: Rect {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 22.0,
            },
            color: [0, 0, 0],
            caret_byte_index: Some(0),
        };

        assert_eq!(buffer.cursor_position(&Cursor::new(0, 0)), Some((0.0, 0.0)));
        assert_eq!(
            shaped_caret_rect(&buffer, &item, 0, 1.0),
            Some(Rect {
                x: 15.0,
                y: 22.0,
                width: 1.0,
                height: 18.0,
            })
        );
    }
}
