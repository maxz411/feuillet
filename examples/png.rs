//! Renders one page of a PDF to a PNG, without a window.
//!
//! cargo run --release --example png -- paper.pdf page.png [page] [pixels per point]

use std::error::Error;
use std::fs::File;

use feuillet::kurbo::Affine;
use feuillet::vello::{
    AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene, peniko::Color,
};
use feuillet::{Document, wgpu};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(pdf), Some(png)) = (args.next(), args.next()) else {
        return Err("usage: png <file.pdf> <out.png> [page] [pixels per point]".into());
    };
    let mut document = Document::new(std::fs::read(pdf)?)?;
    let page = args
        .next()
        .map_or(Ok(1), |page| page.parse::<usize>())?
        .checked_sub(1)
        .filter(|&index| index < document.page_count())
        .ok_or("page number outside the document")?;
    let scale = args.next().map_or(Ok(2.0), |scale| scale.parse::<f64>())?;
    let size = document.page_size(page) * scale;
    let (width, height) = (size.width.round() as u32, size.height.round() as u32);

    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: adapter.limits(),
        ..Default::default()
    }))?;

    let limits = device.limits();
    if width.min(height) == 0 || width.max(height) > limits.max_texture_dimension_2d {
        return Err("invalid scale or page too large for the GPU".into());
    }
    let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let bytes = u64::from(stride) * u64::from(height);
    if bytes > limits.max_buffer_size {
        return Err("page too large for the GPU readback buffer".into());
    }

    // Use the selected page's own origin, even if another page is wider.
    let frame = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let mut scene = Scene::new();
    scene.append(
        &document.page_scene(page, scale),
        Some(Affine::scale(scale)),
    );
    let mut renderer = Renderer::new(
        &device,
        RendererOptions {
            antialiasing_support: AaSupport::area_only(),
            ..Default::default()
        },
    )?;
    renderer.render_to_texture(
        &device,
        &queue,
        &scene,
        &frame.create_view(&Default::default()),
        &RenderParams {
            width,
            height,
            base_color: Color::WHITE,
            antialiasing_method: AaConfig::Area,
        },
    )?;

    // Rows of a texture copied to a buffer are padded to a multiple of 256 bytes.
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        frame.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        frame.size(),
    );
    queue.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::PollType::wait_indefinitely())?;

    let padded = buffer.slice(..).get_mapped_range()?;
    let pixels: Vec<u8> = padded
        .chunks(stride as usize)
        .flat_map(|row| &row[..width as usize * 4])
        .copied()
        .collect();
    let mut encoder = png::Encoder::new(File::create(png)?, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header()?.write_image_data(&pixels)?;
    Ok(())
}
