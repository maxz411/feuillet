//! Renders one page of a PDF to a PNG, without a window.
//!
//! cargo run --release --example png -- paper.pdf page.png [page] [pixels per point]

use std::error::Error;
use std::fs::File;

use feuillet::{Document, Viewer, wgpu};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(pdf), Some(png)) = (args.next(), args.next()) else {
        return Err("usage: png <file.pdf> <out.png> [page] [pixels per point]".into());
    };
    let page = args.next().map_or(Ok(1), |page| page.parse::<usize>())? - 1;
    let scale = args.next().map_or(Ok(2.0), |scale| scale.parse::<f64>())?;

    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: adapter.limits(),
        ..Default::default()
    }))?;

    let document = Document::new(std::fs::read(pdf)?)?;
    let size = document.page_size(page) * scale;
    let (width, height) = (size.width.round() as u32, size.height.round() as u32);
    let mut viewer = Viewer::new(&device, document)?;
    viewer.resize(width, height);
    viewer.zoom_to(scale, Default::default());
    viewer.go_to(page);
    // The page is read on another thread, and is blank until that is done.
    while !viewer.is_final() {
        viewer.render(&device, &queue)?;
    }
    let frame = viewer.render(&device, &queue)?;

    // Rows of a texture copied to a buffer are padded to a multiple of 256 bytes.
    let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(stride) * u64::from(height),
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
