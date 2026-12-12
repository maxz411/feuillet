//! Measure completed 4K frames, including all visible artwork and GPU work.
//! cargo run --release --example frames -- paper.pdf [cpu|gpu] [page] [pixels-per-point]

use feuillet::kurbo::{Point, Vec2};
use feuillet::{CpuViewer, Document, Viewer, Viewport, wgpu};
use std::ops::DerefMut;
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let document = Document::new(std::fs::read(args.next().ok_or("missing PDF path")?)?)?;
    let backend = args.next().unwrap_or_else(|| "cpu".into());
    let page = args.next().map_or(Ok(1), |s| s.parse::<usize>())?;
    let zoom = args.next().map_or(Ok(6.), |s| s.parse::<f64>())?;
    if !(1..=document.page_count()).contains(&page) {
        return Err("invalid page".into());
    }
    match backend.as_str() {
        "cpu" => measure(
            CpuViewer::new(document),
            |v| {
                std::hint::black_box(v.render().unwrap());
            },
            page - 1,
            zoom,
        ),
        "gpu" => {
            let instance = wgpu::Instance::default();
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    ..Default::default()
                }))?;
            println!("{}", adapter.get_info().name);
            let (device, queue) =
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    required_limits: adapter.limits(),
                    ..Default::default()
                }))?;
            measure(
                Viewer::new(&device, document)?,
                |v| {
                    v.render(&device, &queue).unwrap();
                    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                },
                page - 1,
                zoom,
            );
        }
        _ => return Err("choose cpu or gpu".into()),
    }
    Ok(())
}

fn measure<V: DerefMut<Target = Viewport>>(
    mut v: V,
    mut render: impl FnMut(&mut V),
    page: usize,
    zoom: f64,
) {
    const BUDGET: Duration = Duration::from_nanos(8_333_333);
    v.resize(3840, 2160);
    v.zoom_to(zoom, Point::ZERO);
    v.go_to(page);
    let cold = Instant::now();
    render(&mut v);
    println!("First frame {:?}", cold.elapsed());
    let mut next = Instant::now();
    let mut frame = |v: &mut V| {
        while Instant::now() < next {
            std::hint::spin_loop()
        }
        let start = Instant::now();
        next = start + BUDGET;
        render(v);
        start.elapsed()
    };
    for _ in 0..20 {
        frame(&mut v);
    }
    let center = Point::new(1920., 1080.);
    for (label, frames, scroll, factor) in [
        ("scroll", 300, 40., 1.),
        ("page down", 40, 2100., 1.),
        ("zoom in", 120, 0., 1.01),
        ("zoom out", 120, 0., 1. / 1.01),
    ] {
        if factor >= 1. {
            v.go_to(page);
            frame(&mut v);
        }
        let mut times = Vec::new();
        for _ in 0..frames {
            if scroll != 0. {
                v.scroll_by(Vec2::new(0., scroll));
            } else {
                let z = v.zoom() * factor;
                v.zoom_to(z, center);
            }
            if v.is_final() {
                break;
            }
            let elapsed = frame(&mut v);
            if elapsed > BUDGET && std::env::var_os("VERBOSE").is_some() {
                eprintln!(
                    "{label} late frame {} on page {} at {:.2} px/pt: {:.2?}",
                    times.len(),
                    v.page() + 1,
                    v.zoom(),
                    elapsed
                );
            }
            times.push(elapsed);
        }
        times.sort_unstable();
        let n = times.len();
        if n > 0 {
            let missed = times.iter().filter(|&&d| d > BUDGET).count();
            println!(
                "{label:10} {n} frames, median {:.2?}, p95 {:.2?}, max {:.2?}, late {missed}",
                times[n / 2],
                times[n * 95 / 100],
                times[n - 1]
            );
        }
    }
}
