use std::mem;

use bytemuck::{Pod, Zeroable};
use spreadsheet_core::SheetView;

use crate::geometry::{
    Rect, Viewport, VisibleLayout, cell_to_screen_rect, column_header_rect, corner_header_rect,
    grid_body_rect, row_header_rect,
};

const INITIAL_VERTEX_BUFFER_SIZE: u64 = 64 * 1024;

const BODY_COLOR: [f32; 4] = [1.0, 1.0, 1.0, 1.0];
const HEADER_COLOR: [f32; 4] = [0.945, 0.953, 0.965, 1.0];
const ACTIVE_HEADER_COLOR: [f32; 4] = [0.84, 0.91, 1.0, 1.0];
const CORNER_COLOR: [f32; 4] = [0.89, 0.90, 0.92, 1.0];
const GRID_COLOR: [f32; 4] = [0.79, 0.81, 0.84, 1.0];
const HEADER_BORDER_COLOR: [f32; 4] = [0.62, 0.65, 0.69, 1.0];
const SELECTION_FILL_COLOR: [f32; 4] = [0.90, 0.95, 1.0, 1.0];
const SELECTION_BORDER_COLOR: [f32; 4] = [0.12, 0.42, 0.82, 1.0];
const CARET_COLOR: [f32; 4] = [0.08, 0.12, 0.18, 1.0];

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Vertex {
    position: [f32; 2],
    color: [f32; 4],
}

impl Vertex {
    const ATTRIBUTES: [wgpu::VertexAttribute; 2] =
        wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4];

    fn layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &Self::ATTRIBUTES,
        }
    }
}

/// Persistent grid pipeline and a vertex buffer that grows only when required.
pub(crate) struct GridRenderer {
    pipeline: wgpu::RenderPipeline,
    vertex_buffer: wgpu::Buffer,
    vertex_buffer_capacity: u64,
    vertices: Vec<Vertex>,
    base_vertex_count: u32,
    caret_vertex_count: u32,
}

impl GridRenderer {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("spreadsheet grid shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/grid.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("spreadsheet grid pipeline layout"),
            bind_group_layouts: &[],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("spreadsheet grid pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(Vertex::layout())],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let vertex_buffer = create_vertex_buffer(device, INITIAL_VERTEX_BUFFER_SIZE);

        Self {
            pipeline,
            vertex_buffer,
            vertex_buffer_capacity: INITIAL_VERTEX_BUFFER_SIZE,
            vertices: Vec::new(),
            base_vertex_count: 0,
            caret_vertex_count: 0,
        }
    }

    pub(crate) fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        sheet: &dyn SheetView,
        viewport: &Viewport,
        layout: &VisibleLayout,
        caret: Option<Rect>,
    ) {
        self.vertices.clear();
        self.base_vertex_count = 0;
        self.caret_vertex_count = 0;
        if viewport.width <= 0.0 || viewport.height <= 0.0 {
            return;
        }

        let body = grid_body_rect(viewport);
        let column_header_area = Rect {
            x: body.x,
            y: 0.0,
            width: body.width,
            height: body.y,
        };
        let row_header_area = Rect {
            x: 0.0,
            y: body.y,
            width: body.x,
            height: body.height,
        };
        let scale = (viewport.scale_factor as f32).max(0.25);
        let line_width = 1.0 / scale;
        let selection_width = 2.0 / scale;

        self.push_rect(body, BODY_COLOR, viewport);
        self.push_rect(column_header_area, HEADER_COLOR, viewport);
        self.push_rect(row_header_area, HEADER_COLOR, viewport);
        self.push_rect(corner_header_rect(), CORNER_COLOR, viewport);

        let active = sheet.active_cell();
        if let Some(rect) = row_header_rect(layout, active.row, viewport)
            .and_then(|rect| rect.intersection(row_header_area))
        {
            self.push_rect(rect, ACTIVE_HEADER_COLOR, viewport);
        }
        if let Some(rect) = column_header_rect(layout, active.column, viewport)
            .and_then(|rect| rect.intersection(column_header_area))
        {
            self.push_rect(rect, ACTIVE_HEADER_COLOR, viewport);
        }
        if let Some(rect) =
            cell_to_screen_rect(layout, active).and_then(|rect| rect.intersection(body))
        {
            self.push_rect(rect, SELECTION_FILL_COLOR, viewport);
        }

        let column_area = Rect {
            x: body.x,
            y: 0.0,
            width: body.width,
            height: viewport.height,
        };
        for column in &layout.columns {
            self.push_rect_clipped(
                Rect {
                    x: column.screen_end() - line_width * 0.5,
                    y: 0.0,
                    width: line_width,
                    height: viewport.height,
                },
                column_area,
                GRID_COLOR,
                viewport,
            );
        }

        let row_area = Rect {
            x: 0.0,
            y: body.y,
            width: viewport.width,
            height: body.height,
        };
        for row in &layout.rows {
            self.push_rect_clipped(
                Rect {
                    x: 0.0,
                    y: row.screen_end() - line_width * 0.5,
                    width: viewport.width,
                    height: line_width,
                },
                row_area,
                GRID_COLOR,
                viewport,
            );
        }

        self.push_rect(
            Rect {
                x: body.x - line_width,
                y: 0.0,
                width: line_width,
                height: viewport.height,
            },
            HEADER_BORDER_COLOR,
            viewport,
        );
        self.push_rect(
            Rect {
                x: 0.0,
                y: body.y - line_width,
                width: viewport.width,
                height: line_width,
            },
            HEADER_BORDER_COLOR,
            viewport,
        );

        if let Some(rect) =
            cell_to_screen_rect(layout, active).and_then(|rect| rect.intersection(body))
        {
            self.push_border(
                rect,
                selection_width,
                SELECTION_BORDER_COLOR,
                body,
                viewport,
            );
        }

        self.base_vertex_count = self.vertices.len().try_into().unwrap_or(u32::MAX);
        if let Some(caret) = caret.and_then(|caret| caret.intersection(body)) {
            self.push_rect(caret, CARET_COLOR, viewport);
        }
        let total_vertex_count = self.vertices.len().try_into().unwrap_or(u32::MAX);
        self.caret_vertex_count = total_vertex_count.saturating_sub(self.base_vertex_count);
        let bytes = bytemuck::cast_slice(&self.vertices);
        let required = bytes.len() as u64;
        if required > self.vertex_buffer_capacity {
            let capacity = required.next_power_of_two().max(INITIAL_VERTEX_BUFFER_SIZE);
            self.vertex_buffer = create_vertex_buffer(device, capacity);
            self.vertex_buffer_capacity = capacity;
        }
        if !bytes.is_empty() {
            queue.write_buffer(&self.vertex_buffer, 0, bytes);
        }
    }

    pub(crate) fn render<'pass>(&'pass self, pass: &mut wgpu::RenderPass<'pass>) {
        if self.base_vertex_count == 0 {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
        pass.draw(0..self.base_vertex_count, 0..1);
    }

    pub(crate) fn render_caret<'pass>(&'pass self, pass: &mut wgpu::RenderPass<'pass>) {
        if self.caret_vertex_count == 0 {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
        let start = self.base_vertex_count;
        pass.draw(start..start + self.caret_vertex_count, 0..1);
    }

    fn push_border(
        &mut self,
        rect: Rect,
        width: f32,
        color: [f32; 4],
        clip: Rect,
        viewport: &Viewport,
    ) {
        for edge in [
            Rect {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: width,
            },
            Rect {
                x: rect.x,
                y: rect.bottom() - width,
                width: rect.width,
                height: width,
            },
            Rect {
                x: rect.x,
                y: rect.y,
                width,
                height: rect.height,
            },
            Rect {
                x: rect.right() - width,
                y: rect.y,
                width,
                height: rect.height,
            },
        ] {
            self.push_rect_clipped(edge, clip, color, viewport);
        }
    }

    fn push_rect_clipped(&mut self, rect: Rect, clip: Rect, color: [f32; 4], viewport: &Viewport) {
        if let Some(rect) = rect.intersection(clip) {
            self.push_rect(rect, color, viewport);
        }
    }

    fn push_rect(&mut self, rect: Rect, color: [f32; 4], viewport: &Viewport) {
        if rect.width <= 0.0
            || rect.height <= 0.0
            || viewport.width <= 0.0
            || viewport.height <= 0.0
        {
            return;
        }

        let x0 = rect.x / viewport.width * 2.0 - 1.0;
        let x1 = rect.right() / viewport.width * 2.0 - 1.0;
        let y0 = 1.0 - rect.y / viewport.height * 2.0;
        let y1 = 1.0 - rect.bottom() / viewport.height * 2.0;
        self.vertices.extend_from_slice(&[
            Vertex {
                position: [x0, y0],
                color,
            },
            Vertex {
                position: [x0, y1],
                color,
            },
            Vertex {
                position: [x1, y1],
                color,
            },
            Vertex {
                position: [x0, y0],
                color,
            },
            Vertex {
                position: [x1, y1],
                color,
            },
            Vertex {
                position: [x1, y0],
                color,
            },
        ]);
    }
}

fn create_vertex_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("spreadsheet grid vertices"),
        size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ACTIVE_HEADER_COLOR, BODY_COLOR, CARET_COLOR, CORNER_COLOR, GRID_COLOR,
        HEADER_BORDER_COLOR, HEADER_COLOR, SELECTION_BORDER_COLOR, SELECTION_FILL_COLOR,
    };

    #[test]
    fn spreadsheet_palette_is_an_explicit_regression_contract() {
        assert_eq!(BODY_COLOR, [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(HEADER_COLOR, [0.945, 0.953, 0.965, 1.0]);
        assert_eq!(ACTIVE_HEADER_COLOR, [0.84, 0.91, 1.0, 1.0]);
        assert_eq!(CORNER_COLOR, [0.89, 0.90, 0.92, 1.0]);
        assert_eq!(GRID_COLOR, [0.79, 0.81, 0.84, 1.0]);
        assert_eq!(HEADER_BORDER_COLOR, [0.62, 0.65, 0.69, 1.0]);
        assert_eq!(SELECTION_FILL_COLOR, [0.90, 0.95, 1.0, 1.0]);
        assert_eq!(SELECTION_BORDER_COLOR, [0.12, 0.42, 0.82, 1.0]);
        assert_eq!(CARET_COLOR, [0.08, 0.12, 0.18, 1.0]);
    }
}
