//! Compare the very first frame of a gesture with a cold rendering of that view.
//! Include an odd viewport, fractional zooms, band boundaries and a page transition.
use feuillet::{
    CpuViewer, Document, Viewer, Viewport,
    kurbo::{Point, Vec2},
    wgpu,
};
use std::ops::DerefMut;

fn document() -> Document {
    let mut page = String::from("0.22 0.4 0.6 rg 12 13 590 780 re f 1 g ");
    for i in 0..54 {
        page.push_str(&format!(
            "BT /F 11.7 Tf 24 {}.3 Td (Hinted type, row {i}.) Tj ET\n",
            i * 14 + 24
        ));
    }
    page.push_str("1 0 0 RG 0.4 w 0 7 m 90 320 12 628 345 743 c S");
    let mut pdf = "%PDF-1.7\n".to_string();
    let objects=[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 612 812] /Resources << /Font << /F 6 0 R >> >> >>".into(),
        "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 405 812] /Contents 5 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{page}\nendstream",page.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    let mut xref = "xref\n0 7\n0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        pdf.len()
    ));
    Document::new(pdf.into_bytes()).unwrap()
}

const MOTION: &[(f64, f64)] = &[
    (1.37, 39.),
    (1.37, 130.),
    (1.37, 77.),
    (1.37, -19.),
    (1.37, 575.),
    (1.37, 129.),
    (1.37, -57.),
    (2.613, 0.),
    (1.001, 0.),
    (1.37, 0.),
];
fn step(viewer: &mut Viewport, (zoom, scroll): (f64, f64)) {
    viewer.zoom_to(zoom, Point::ZERO);
    viewer.scroll_by(Vec2::new(0., scroll));
}

fn compare<V: DerefMut<Target = Viewport>>(
    mut viewer: V,
    mut reference: V,
    mut open: impl FnMut(&mut V),
    mut render: impl FnMut(&mut V) -> Vec<u8>,
) {
    viewer.resize(711, 513);
    reference.resize(711, 513);
    for (i, &motion) in MOTION.iter().enumerate() {
        step(&mut viewer, motion);
        let moving = render(&mut viewer);
        assert!(viewer.is_final());
        assert!(
            moving
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[2] > 130 && p[0] < 80)
        );
        open(&mut reference);
        reference.zoom_to(1., Point::ZERO);
        for &m in &MOTION[..=i] {
            step(&mut reference, m);
        }
        let fresh = render(&mut reference);
        let differences = moving.iter().zip(&fresh).filter(|(a, b)| a != b).count();
        assert_eq!(differences, 0, "at step {i} after {motion:?}");
    }
}

#[test]
fn software_frames() {
    compare(
        CpuViewer::new(document()),
        CpuViewer::new(document()),
        |v| v.open(document()),
        |v| v.render().unwrap().to_vec(),
    );
}

#[test]
#[ignore = "requires a GPU"]
fn gpu_frames() {
    let adapter = pollster::block_on(wgpu::Instance::default().request_adapter(
        &wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            ..Default::default()
        },
    ))
    .unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .unwrap();
    let viewer = || Viewer::new(&device, document()).unwrap();
    compare(
        viewer(),
        viewer(),
        |v| v.open(document()),
        |v| {
            let texture = v.render(&device, &queue).unwrap();
            let stride = (texture.width() * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(stride) * u64::from(texture.height()),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: None,
                    },
                },
                texture.size(),
            );
            queue.submit([encoder.finish()]);
            buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, |r| r.unwrap());
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let pixels = buffer.slice(..).get_mapped_range().unwrap();
            pixels
                .chunks(stride as usize)
                .flat_map(|row| &row[..texture.width() as usize * 4])
                .copied()
                .collect()
        },
    );
}
