use std::collections::HashMap;

use vello::kurbo::{Affine, Point, Rect, Size, Vec2};
use vello::peniko::{Color, Fill};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene, wgpu};

use crate::Document;
use crate::device::resolution;

/// The space between two pages, in points.
const GAP: f64 = 12.0;
const MIN_ZOOM: f64 = 0.05;
const MAX_ZOOM: f64 = 64.0;
const BACKGROUND: Color = Color::from_rgb8(0x52, 0x52, 0x52);

/// A page's scene, and the zoom it was drawn for.
struct PageScene {
    scene: Scene,
    scale: f64,
}

/// Shows a [`Document`] as a column of pages that scrolls and zooms, drawn into a texture.
pub struct Viewer {
    document: Document,
    /// Where each page sits in the column, in points.
    pages: Vec<Rect>,
    /// The size of the whole column, in points.
    extent: Size,
    /// The scenes of the pages in view.
    scenes: HashMap<usize, PageScene>,
    renderer: Renderer,
    scene: Scene,
    target: Option<(wgpu::Texture, wgpu::TextureView)>,
    size: (u32, u32),
    /// Pixels per point.
    zoom: f64,
    /// The zoom and the column's place in the last frame.
    shown: (f64, Vec2),
    /// Whether the last frame showed every page as drawn for the current zoom.
    sharp: bool,
    /// The viewport's top left corner within the zoomed column, in pixels.
    scroll: Vec2,
}

impl Viewer {
    pub fn new(device: &wgpu::Device, document: Document) -> Result<Self, vello::Error> {
        let renderer = Renderer::new(
            device,
            RendererOptions {
                antialiasing_support: AaSupport::area_only(),
                ..Default::default()
            },
        )?;
        let mut viewer = Self {
            document,
            pages: Vec::new(),
            extent: Size::ZERO,
            scenes: HashMap::new(),
            renderer,
            scene: Scene::new(),
            target: None,
            size: (1, 1),
            zoom: 1.0,
            shown: (1.0, Vec2::ZERO),
            sharp: false,
            scroll: Vec2::ZERO,
        };
        viewer.lay_out();
        Ok(viewer)
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    /// Shows another document from its first page, at the same zoom.
    pub fn open(&mut self, document: Document) {
        self.document = document;
        self.scenes.clear();
        self.sharp = false;
        self.scroll = Vec2::ZERO;
        self.lay_out();
    }

    /// Sets the size of the viewport, and so of the rendered texture, in pixels.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.size = (width.max(1), height.max(1));
        self.clamp_scroll();
    }

    /// Pixels per point.
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// Zooms so that what is under `anchor`, a point of the viewport in pixels, stays there.
    pub fn zoom_to(&mut self, zoom: f64, anchor: Point) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let under_anchor = (anchor.to_vec2() - self.origin()) / self.zoom;
        self.sharp &= zoom == self.zoom;
        self.zoom = zoom;
        self.scroll = under_anchor * zoom - anchor.to_vec2();
        self.clamp_scroll();
    }

    /// Zooms so that the widest page fills the viewport's width.
    pub fn fit_width(&mut self) {
        if self.extent.width > 0.0 {
            self.zoom_to(f64::from(self.size.0) / self.extent.width, Point::ZERO);
        }
    }

    /// Scrolls by a distance in pixels.
    pub fn scroll_by(&mut self, delta: Vec2) {
        self.scroll += delta;
        self.clamp_scroll();
    }

    /// The page at the middle of the viewport.
    pub fn page(&self) -> usize {
        let middle = (f64::from(self.size.1) / 2.0 - self.origin().y) / self.zoom;
        self.pages
            .partition_point(|page| page.y1 < middle)
            .min(self.pages.len().saturating_sub(1))
    }

    /// Scrolls a page's top edge to the top of the viewport.
    pub fn go_to(&mut self, page: usize) {
        if let Some(page) = self.pages.get(page) {
            self.scroll.y = page.y0 * self.zoom;
            self.clamp_scroll();
        }
    }

    /// Whether the last frame shows every page as drawn for the current zoom. After a zoom,
    /// pages are shown as drawn for an earlier one, with their text not yet fitted to the
    /// pixels, and are redrawn one a frame once the view rests. A host that draws on demand
    /// should [render](Self::render) again until this holds.
    pub fn is_sharp(&self) -> bool {
        self.sharp
    }

    /// Draws the viewport and returns it as an `Rgba8Unorm` texture, which the host can sample
    /// or copy from.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<&wgpu::Texture, vello::Error> {
        let (width, height) = self.size;
        let origin = self.origin();
        let visible = Rect::from_origin_size(
            (-origin / self.zoom).to_point(),
            Size::new(f64::from(width), f64::from(height)) / self.zoom,
        );
        let in_view = |page: &Rect| page.y1 > visible.y0 && page.y0 < visible.y1;

        // Text is fitted to the pixels of one zoom, and drawing a page takes a frame's time
        // or more. So after a zoom a page is shown as it was last drawn, as long as its images
        // have the pixels for it, and the pages are redrawn one a frame once a frame has
        // passed with nothing moving, when a late frame goes unseen.
        let mut redraw = self.shown == (self.zoom, origin);
        self.shown = (self.zoom, origin);
        self.sharp = true;
        self.scenes.retain(|page, _| in_view(&self.pages[*page]));
        self.scene.reset();
        for (index, page) in self.pages.iter().enumerate().filter(|(_, page)| in_view(page)) {
            let stale = match self.scenes.get(&index).map(|drawn| drawn.scale) {
                None => true,
                Some(scale) if scale == self.zoom => false,
                Some(scale) => {
                    !(scale / 2.0..=resolution(scale)).contains(&self.zoom)
                        || std::mem::take(&mut redraw)
                }
            };
            if stale {
                let drawn = PageScene {
                    scene: self.document.page_scene(index, self.zoom),
                    scale: self.zoom,
                };
                self.scenes.insert(index, drawn);
            }
            self.sharp &= self.scenes[&index].scale == self.zoom;
            // Pages start on whole pixels, like the text fitted to pixels within them.
            let place = Affine::translate(origin + (page.origin().to_vec2() * self.zoom).round())
                * Affine::scale(self.zoom);
            let paper = Rect::from_origin_size(Point::ZERO, page.size());
            self.scene
                .fill(Fill::NonZero, place, Color::WHITE, None, &paper);
            self.scene.append(&self.scenes[&index].scene, Some(place));
        }

        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        if self
            .target
            .as_ref()
            .is_none_or(|(texture, _)| texture.size() != size)
        {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("feuillet viewport"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.target = Some((texture, view));
        }
        let (texture, view) = self.target.as_ref().expect("created above");
        self.renderer.render_to_texture(
            device,
            queue,
            &self.scene,
            view,
            &RenderParams {
                base_color: BACKGROUND,
                width,
                height,
                antialiasing_method: AaConfig::Area,
            },
        )?;
        Ok(texture)
    }

    /// Stacks the pages in a column, each centered on the widest.
    fn lay_out(&mut self) {
        let sizes: Vec<Size> = (0..self.document.page_count())
            .map(|page| self.document.page_size(page))
            .collect();
        let width = sizes.iter().map(|size| size.width).fold(0.0, f64::max);
        let mut y = 0.0;
        self.pages = sizes
            .iter()
            .map(|size| {
                let page = Rect::from_origin_size(((width - size.width) / 2.0, y), *size);
                y = page.y1 + GAP;
                page
            })
            .collect();
        self.extent = Size::new(width, (y - GAP).max(0.0));
        self.clamp_scroll();
    }

    /// Where the column's top left corner falls in the viewport, in whole pixels so that
    /// text keeps its edges. A column smaller than the viewport is centered in it.
    fn origin(&self) -> Vec2 {
        let along = |viewport: u32, content: f64, scroll: f64| {
            let viewport = f64::from(viewport);
            if content <= viewport {
                ((viewport - content) / 2.0).round()
            } else {
                -scroll.round()
            }
        };
        let content = self.extent * self.zoom;
        Vec2::new(
            along(self.size.0, content.width, self.scroll.x),
            along(self.size.1, content.height, self.scroll.y),
        )
    }

    fn clamp_scroll(&mut self) {
        let content = self.extent * self.zoom;
        let furthest = |viewport: u32, content: f64| (content - f64::from(viewport)).max(0.0);
        self.scroll.x = self
            .scroll
            .x
            .clamp(0.0, furthest(self.size.0, content.width));
        self.scroll.y = self
            .scroll
            .y
            .clamp(0.0, furthest(self.size.1, content.height));
    }
}
