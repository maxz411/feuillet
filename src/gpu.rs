//! Draw the sparse coverage as one instanced quad per run.
use crate::coverage::Coverage;
use vello::wgpu::*;

pub(crate) struct Compositor {
    pipeline: RenderPipeline,
    viewport: Buffer,
    samples: Buffer,
    runs: Buffer,
    quads: Vec<[u32; 4]>,
    alpha: Vec<u8>,
}

fn buffer(device: &Device, usage: BufferUsages, size: u64) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some("feuillet coverage"),
        size,
        usage: usage | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn upload(device: &Device, queue: &Queue, target: &mut Buffer, data: &[u8]) {
    let size = data.len() as u64;
    if size > target.size() {
        *target = buffer(device, target.usage(), size.next_power_of_two());
    }
    if !data.is_empty() {
        queue.write_buffer(target, 0, data);
    }
}

impl Compositor {
    pub fn new(device: &Device) -> Self {
        let shader = device.create_shader_module(include_wgsl!("coverage.wgsl"));
        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("feuillet strips"),
            layout: None,
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[Some(VertexBufferLayout {
                    array_stride: 16,
                    step_mode: VertexStepMode::Instance,
                    attributes: &vertex_attr_array![0=>Uint32x4],
                })],
            },
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format: TextureFormat::Rgba8Unorm,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
            }),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            pipeline,
            quads: Vec::new(),
            alpha: Vec::new(),
            viewport: buffer(device, BufferUsages::UNIFORM, 8),
            samples: buffer(device, BufferUsages::STORAGE, 4),
            runs: buffer(device, BufferUsages::VERTEX, 16),
        }
    }

    pub fn draw(
        &mut self,
        device: &Device,
        queue: &Queue,
        target: &TextureView,
        data: &Coverage,
        clear: bool,
    ) -> Result<(), crate::RenderError> {
        self.quads.clear();
        self.alpha.clear();
        for band in &data.bands {
            let y = (band.top + crate::coverage::ROWS as i32) as u32;
            let base = (self.alpha.len() / 4) as u32;
            self.alpha.extend_from_slice(&band.storage.alphas);
            self.quads.extend(
                band.runs.iter().map(|&[pos, w, offset, c]| {
                    [pos + (y << 16), w, offset.saturating_add(base), c]
                }),
            );
        }
        if !clear && self.quads.is_empty() {
            return Ok(());
        }
        let limits = device.limits();
        if (self.alpha.len() as u64).next_power_of_two() > limits.max_storage_buffer_binding_size
            || (self.quads.len() as u64 * 16).next_power_of_two() > limits.max_buffer_size
        {
            return Err(crate::RenderError::Coverage);
        }
        let (w, h) = data.size;
        queue.write_buffer(
            &self.viewport,
            0,
            bytemuck::cast_slice(&[w as f32, h as f32]),
        );
        upload(device, queue, &mut self.samples, &self.alpha);
        upload(
            device,
            queue,
            &mut self.runs,
            bytemuck::cast_slice(&self.quads),
        );
        let group = device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: self.viewport.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: self.samples.as_entire_binding(),
                },
            ],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let gray = if data.white { 1. } else { 82. / 255. };
        let load = if clear {
            LoadOp::Clear(Color {
                r: gray,
                g: gray,
                b: gray,
                a: 1.,
            })
        } else {
            LoadOp::Load
        };
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("feuillet"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load,
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_vertex_buffer(0, self.runs.slice(..));
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..4, 0..self.quads.len() as u32);
        }
        queue.submit([encoder.finish()]);
        Ok(())
    }
}
