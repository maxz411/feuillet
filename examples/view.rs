//! Opens a PDF in a window.
//!
//! cargo run --release --example view -- paper.pdf
//!
//! Scroll with the wheel, the arrow keys, Page Up and Page Down, Home and End. Zoom with
//! Ctrl and the wheel or with + and -; 0 fits the page to the window's width.

use std::error::Error;
use std::sync::Arc;

use feuillet::kurbo::{Point, Vec2};
use feuillet::{Document, Viewer, wgpu};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

/// How far one notch of the wheel or one press of an arrow key scrolls, in pixels.
const STEP: f64 = 60.0;

struct Gpu {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    blitter: wgpu::util::TextureBlitter,
    viewer: Viewer,
}

struct App {
    document: Option<Document>,
    gpu: Option<Gpu>,
    cursor: Point,
    modifiers: ModifiersState,
}

impl Gpu {
    fn new(window: Arc<Window>, document: Document) -> Result<Self, Box<dyn Error>> {
        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            // A machine with two GPUs would otherwise draw on the slower one.
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_limits: adapter.limits(),
                ..Default::default()
            }))?;
        let size = window.inner_size();
        let config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or("the window cannot be drawn to by this GPU")?;
        surface.configure(&device, &config);
        let blitter = wgpu::util::TextureBlitter::new(&device, config.format);
        let mut viewer = Viewer::new(&device, document)?;
        viewer.resize(config.width, config.height);
        viewer.fit_width();
        Ok(Self {
            window,
            surface,
            config,
            device,
            queue,
            blitter,
            viewer,
        })
    }

    fn draw(&mut self) -> Result<(), Box<dyn Error>> {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            _ => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return Ok(());
            }
        };
        let page = self.viewer.render(&self.device, &self.queue)?;
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.blitter.copy(
            &self.device,
            &mut encoder,
            &page.create_view(&Default::default()),
            &frame.texture.create_view(&Default::default()),
        );
        self.queue.submit([encoder.finish()]);
        self.queue.present(frame);
        if !self.viewer.is_final() {
            self.window.request_redraw();
        }
        Ok(())
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Some(document) = self.document.take() else {
            return;
        };
        let attributes = Window::default_attributes().with_title("feuillet");
        let gpu = event_loop
            .create_window(attributes)
            .map_err(Into::into)
            .and_then(|window| Gpu::new(Arc::new(window), document));
        match gpu {
            Ok(gpu) => self.gpu = Some(gpu),
            Err(error) => {
                eprintln!("{error}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let viewer = &mut gpu.viewer;
        let page = f64::from(gpu.config.height) - STEP;
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                gpu.config.width = size.width.max(1);
                gpu.config.height = size.height.max(1);
                gpu.surface.configure(&gpu.device, &gpu.config);
                viewer.resize(gpu.config.width, gpu.config.height);
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Point::new(position.x, position.y);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let delta = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        Vec2::new(f64::from(x), f64::from(y)) * STEP
                    }
                    MouseScrollDelta::PixelDelta(PhysicalPosition { x, y }) => Vec2::new(x, y),
                };
                if self.modifiers.control_key() {
                    viewer.zoom_to(viewer.zoom() * (delta.y / 400.0).exp(), self.cursor);
                } else {
                    viewer.scroll_by(-delta);
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let center = Point::new(
                    f64::from(gpu.config.width) / 2.0,
                    f64::from(gpu.config.height) / 2.0,
                );
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::ArrowDown) => viewer.scroll_by(Vec2::new(0.0, STEP)),
                    Key::Named(NamedKey::ArrowUp) => viewer.scroll_by(Vec2::new(0.0, -STEP)),
                    Key::Named(NamedKey::ArrowRight) => viewer.scroll_by(Vec2::new(STEP, 0.0)),
                    Key::Named(NamedKey::ArrowLeft) => viewer.scroll_by(Vec2::new(-STEP, 0.0)),
                    Key::Named(NamedKey::PageDown | NamedKey::Space) => {
                        viewer.scroll_by(Vec2::new(0.0, page));
                    }
                    Key::Named(NamedKey::PageUp) => viewer.scroll_by(Vec2::new(0.0, -page)),
                    Key::Named(NamedKey::Home) => viewer.go_to(0),
                    Key::Named(NamedKey::End) => {
                        viewer.go_to(viewer.page_count().saturating_sub(1));
                    }
                    Key::Character("+" | "=") => viewer.zoom_to(viewer.zoom() * 1.25, center),
                    Key::Character("-") => viewer.zoom_to(viewer.zoom() / 1.25, center),
                    Key::Character("0") => viewer.fit_width(),
                    _ => return,
                }
            }
            WindowEvent::RedrawRequested => {
                if let Err(error) = gpu.draw() {
                    eprintln!("{error}");
                    event_loop.exit();
                }
                return;
            }
            _ => return,
        }
        gpu.window.set_title(&format!(
            "feuillet: page {} of {}",
            gpu.viewer.page() + 1,
            gpu.viewer.page_count()
        ));
        gpu.window.request_redraw();
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("usage: view <file.pdf>")?;
    let mut app = App {
        document: Some(Document::new(std::fs::read(path)?)?),
        gpu: None,
        cursor: Point::ZERO,
        modifiers: ModifiersState::empty(),
    };
    EventLoop::new()?.run_app(&mut app)?;
    Ok(())
}
