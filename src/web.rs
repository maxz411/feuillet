//! JavaScript bindings for a WebGPU canvas. The host owns layout, input and frame scheduling.

use wasm_bindgen::prelude::*;
use web_sys::{HtmlCanvasElement, OffscreenCanvas};

use crate::kurbo::{Point, Vec2};
use crate::{Document, LoadPdfError, wgpu};

pub(crate) fn document(bytes: Vec<u8>, password: Option<String>) -> Result<Document, JsError> {
    Document::new_with_password(bytes, password.as_deref().unwrap_or_default()).map_err(|err| {
        match err {
            LoadPdfError::Decryption(reason) => JsError::from(reason),
            LoadPdfError::Invalid => JsError::from(err),
        }
    })
}

// Worker TypeScript libraries intentionally omit window-only constructors.
#[wasm_bindgen(typescript_custom_section)]
const CANVAS_TYPES: &str = r#"
type WindowInstance<K extends string> = typeof globalThis extends Record<K, { prototype: infer T }> ? T : never;
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "WindowInstance<'HTMLCanvasElement'> | OffscreenCanvas")]
    pub type Canvas;
}

/// A PDF viewer for an HTML canvas or an OffscreenCanvas in a worker.
#[wasm_bindgen]
pub struct Viewer {
    viewer: crate::Viewer,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    blitter: wgpu::util::TextureBlitter,
}

fn check_size(device: &wgpu::Device, width: u32, height: u32) -> Result<(), JsError> {
    let max = device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 || width.max(height) > max {
        return Err(JsError::new(&format!(
            "Canvas dimensions must be in 1..={max}"
        )));
    }
    Ok(())
}

#[wasm_bindgen]
impl Viewer {
    /// Attach to a canvas, using its current backing dimensions in physical pixels.
    pub async fn create(
        canvas: Canvas,
        bytes: Vec<u8>,
        password: Option<String>,
    ) -> Result<Viewer, JsError> {
        let document = document(bytes, password)?;
        // Acquiring a WebGPU context permanently selects the canvas's context
        // type. Keep it available to Canvas 2D if no GPU device can be opened.
        let instance = wgpu::Instance::default();
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_limits: adapter.limits(),
                ..Default::default()
            })
            .await?;
        let (width, height, target) = if let Some(el) = canvas.dyn_ref::<HtmlCanvasElement>() {
            (
                el.width(),
                el.height(),
                wgpu::SurfaceTarget::Canvas(el.clone()),
            )
        } else if let Some(el) = canvas.dyn_ref::<OffscreenCanvas>() {
            (
                el.width(),
                el.height(),
                wgpu::SurfaceTarget::OffscreenCanvas(el.clone()),
            )
        } else {
            return Err(JsError::new(
                "Expected an HTMLCanvasElement or OffscreenCanvas",
            ));
        };
        check_size(&device, width, height)?;
        let surface = instance.create_surface(target)?;
        let config = surface
            .get_default_config(&adapter, width, height)
            .ok_or_else(|| JsError::new("No compatible WebGPU canvas format"))?;
        surface.configure(&device, &config);
        let blitter = wgpu::util::TextureBlitter::new(&device, config.format);
        let mut viewer = crate::Viewer::new(&device, document)?;
        viewer.resize(width, height);
        Ok(Self {
            viewer,
            device,
            queue,
            surface,
            config,
            blitter,
        })
    }

    /// Replace the PDF, keeping the canvas, device and current zoom.
    pub fn open(&mut self, bytes: Vec<u8>, password: Option<String>) -> Result<(), JsError> {
        self.viewer.open(document(bytes, password)?);
        Ok(())
    }

    /// Set the canvas backing size and viewport together, in physical pixels.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), JsError> {
        check_size(&self.device, width, height)?;
        if (width, height) != (self.config.width, self.config.height) {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
            self.viewer.resize(width, height);
        }
        Ok(())
    }

    #[wasm_bindgen(getter, js_name = pageCount)]
    pub fn page_count(&self) -> usize {
        self.viewer.page_count()
    }

    /// Zero-based index of the page at the center of the viewport.
    #[wasm_bindgen(getter)]
    pub fn page(&self) -> usize {
        self.viewer.page()
    }

    /// Scroll to a zero-based page index.
    #[wasm_bindgen(js_name = goTo)]
    pub fn go_to(&mut self, page: usize) -> Result<(), JsError> {
        if page >= self.viewer.page_count() {
            return Err(JsError::new("Page index out of range"));
        }
        self.viewer.go_to(page);
        Ok(())
    }

    /// Scroll in physical pixels. Positive deltas move right and down.
    #[wasm_bindgen(js_name = scrollBy)]
    pub fn scroll_by(&mut self, dx: f64, dy: f64) -> Result<(), JsError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(JsError::new("Invalid scroll distance"));
        }
        self.viewer.scroll_by(Vec2::new(dx, dy));
        Ok(())
    }

    /// Physical pixels per PDF point.
    #[wasm_bindgen(getter)]
    pub fn zoom(&self) -> f64 {
        self.viewer.zoom()
    }

    /// Zoom about a point in canvas pixels.
    #[wasm_bindgen(js_name = zoomTo)]
    pub fn zoom_to(&mut self, zoom: f64, x: f64, y: f64) -> Result<(), JsError> {
        if !zoom.is_finite() || zoom <= 0.0 || !x.is_finite() || !y.is_finite() {
            return Err(JsError::new("Invalid zoom or anchor point"));
        }
        self.viewer.zoom_to(zoom, Point::new(x, y));
        Ok(())
    }

    #[wasm_bindgen(js_name = fitWidth)]
    pub fn fit_width(&mut self) {
        self.viewer.fit_width();
    }

    /// Submit a frame at the requested zoom. Returns false if the host should retry next frame.
    pub fn render(&mut self) -> Result<bool, JsError> {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(false);
            }
            status => return Err(JsError::new(&format!("WebGPU canvas error: {status:?}"))),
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
        Ok(true)
    }
}
