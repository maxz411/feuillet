use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{Context, InterpreterCache, InterpreterSettings, interpret_page};
use vello::Scene;
use vello::kurbo::{Affine, Rect, Size};
use vello::peniko::Fill;

use crate::device::{Cache, SceneDevice};

/// A PDF file whose pages can be turned into vello scenes.
pub struct Document {
    pdf: Pdf,
    cache: Cache,
}

impl Document {
    /// Reads a PDF from its bytes.
    pub fn new(data: Vec<u8>) -> Result<Self, LoadPdfError> {
        Ok(Self {
            pdf: Pdf::new(data)?,
            cache: Cache::default(),
        })
    }

    pub fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// The size of a page in points, as it is shown (after its rotation).
    pub fn page_size(&self, page: usize) -> Size {
        let (width, height) = self.pdf.pages()[page].render_dimensions();
        Size::new(f64::from(width), f64::from(height))
    }

    /// Draws a page into a scene measured in points, with the page's top left corner at the
    /// origin and y pointing down. The paper itself is not drawn.
    ///
    /// The scene is vector and can be shown at any size, but it is drawn for `scale` pixels
    /// per point: text is fitted to that pixel grid, hairlines are a pixel wide there, and
    /// what has to be rasterized (images, mesh shadings) is sharp up to the next power of two.
    /// For the fitted text to stay sharp, show the scene at `scale` and a whole pixel offset.
    pub fn page_scene(&mut self, page: usize, scale: f64) -> Scene {
        let page = &self.pdf.pages()[page];
        let (width, height) = page.render_dimensions();
        let bounds = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        let interpreter_cache = InterpreterCache::new();
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            bounds,
            &interpreter_cache,
            page.xref(),
            InterpreterSettings::default(),
        );

        let mut scene = Scene::new();
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &bounds);
        self.cache.prepare(scale);
        let mut device = SceneDevice::new(&mut scene, &mut self.cache, scale, bounds);
        interpret_page(page, &mut context, &mut device);
        device.finish();
        scene.pop_layer();
        scene
    }
}
