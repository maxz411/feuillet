use std::collections::HashMap;

use vello::kurbo::{Affine, Point, Rect, Size, Vec2};
use vello::peniko::{Color, Fill};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene, wgpu};

use crate::Document;
use crate::build::{Builder, Job};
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
    /// Whether the picture has yet to show it.
    fresh: bool,
}

/// Shows a [`Document`] as a column of pages that scrolls and zooms, drawn into a texture.
///
/// The texture keeps the picture of the viewport from one frame to the next. Scrolling moves
/// the picture and draws only the band that comes into view; a frame in which nothing changes
/// draws nothing.
pub struct Viewer {
    builder: Builder,
    /// Where each page sits in the column, in points.
    pages: Vec<Rect>,
    /// The size of the whole column, in points.
    extent: Size,
    /// The scenes of the pages in view and of the one before and after them.
    scenes: HashMap<usize, PageScene>,
    renderer: Renderer,
    scene: Scene,
    /// The picture of the viewport, and a second texture to draw into.
    frames: Option<[(wgpu::Texture, wgpu::TextureView); 2]>,
    size: (u32, u32),
    /// Pixels per point.
    zoom: f64,
    /// The zoom and the column's place in the picture, if there is one.
    shown: Option<(f64, Vec2)>,
    /// Whether the picture shows every page in view as drawn for the current zoom.
    complete: bool,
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
        let (pages, extent) = column(&document);
        Ok(Self {
            builder: Builder::new(document),
            pages,
            extent,
            scenes: HashMap::new(),
            renderer,
            scene: Scene::new(),
            frames: None,
            size: (1, 1),
            zoom: 1.0,
            shown: None,
            complete: false,
            scroll: Vec2::ZERO,
        })
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Shows another document from its first page, at the same zoom.
    pub fn open(&mut self, document: Document) {
        (self.pages, self.extent) = column(&document);
        self.builder = Builder::new(document);
        self.scenes.clear();
        self.shown = None;
        self.complete = false;
        self.scroll = Vec2::ZERO;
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
        self.complete &= zoom == self.zoom;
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

    /// Whether the last frame is the final picture of what is in view: every page drawn, with
    /// its text fitted to the pixels of the current zoom. A page is read on another thread
    /// where there are threads, and its paper is blank until that is done; and while the zoom
    /// changes, pages are shown as read for an earlier zoom, and are read again once the view
    /// rests. A host that draws on demand should [render](Self::render) again until this holds.
    pub fn is_final(&self) -> bool {
        self.complete
    }

    /// Draws the viewport and returns it as an `Rgba8Unorm` texture, which the host can sample
    /// or copy from. It is one of two textures, and not always the same one as the last time.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<&wgpu::Texture, vello::Error> {
        let (width, height) = self.size;
        let (zoom, origin) = (self.zoom, self.origin());
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        if self
            .frames
            .as_ref()
            .is_none_or(|[(picture, _), _]| picture.size() != size)
        {
            self.frames = Some([frame(device, size), frame(device, size)]);
            self.shown = None;
        }
        let [picture, spare] = self.frames.as_mut().expect("created above");

        let viewport = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        let pages = &self.pages;
        // Pages start on whole pixels, like the text fitted to pixels within them.
        let place = |page: &Rect| {
            let corner = origin + (page.origin().to_vec2() * zoom).round();
            Rect::from_origin_size(corner.to_point(), page.size() * zoom)
        };
        let visible = pages.partition_point(|page| place(page).y1 <= 0.0)
            ..pages.partition_point(|page| place(page).y0 < viewport.y1);
        let kept = visible.start.saturating_sub(1)..(visible.end + 1).min(pages.len());

        // Text is fitted to the pixels of one zoom, and reading a page takes a frame's time or
        // more. So after a zoom a page is shown as it was last read, as long as its images
        // have the pixels for it, and is read again once a frame has passed with nothing
        // moving. The pages in view come first, then their neighbors, ready to scroll to.
        let rested = self.shown == Some((zoom, origin));
        let scenes = &mut self.scenes;
        scenes.retain(|page, _| kept.contains(page));
        let wanted: Vec<Job> = visible
            .clone()
            .chain(kept.clone())
            .filter(|page| match scenes.get(page).map(|drawn| drawn.scale) {
                None => true,
                Some(scale) => {
                    scale != zoom && (rested || !(scale / 2.0..=resolution(scale)).contains(&zoom))
                }
            })
            .map(|page| (page, zoom))
            .collect();
        if let Some(((page, scale), scene)) = self.builder.build(&wanted)
            && kept.contains(&page)
            && scenes.get(&page).is_none_or(|drawn| drawn.scale != zoom)
        {
            let drawn = PageScene {
                scene,
                scale,
                fresh: true,
            };
            scenes.insert(page, drawn);
        }
        self.complete = visible
            .clone()
            .all(|page| scenes.get(&page).is_some_and(|drawn| drawn.scale == zoom));

        // What the picture lacks: the bands that scrolling brings into view, all of it after
        // a zoom, and the pages that have been read since. The rest of it is moved to its new
        // place, unless so little is left that drawing the whole viewport at once is cheaper.
        let moved = self
            .shown
            .take()
            .and_then(|(shown, at)| (shown == zoom).then_some(origin - at));
        let still = moved
            .map(|moved| viewport.intersect(viewport + moved))
            .filter(|still| !still.is_zero_area())
            .unwrap_or(Rect::ZERO);
        let mut stale = vec![
            Rect::new(0.0, 0.0, viewport.x1, still.y0),
            Rect::new(0.0, still.y1, viewport.x1, viewport.y1),
            Rect::new(0.0, still.y0, still.x0, still.y1),
            Rect::new(still.x1, still.y0, viewport.x1, still.y1),
        ];
        stale.extend(
            visible
                .clone()
                .filter(|page| scenes.get(page).is_some_and(|drawn| drawn.fresh))
                .map(|page| place(&pages[page]).expand().intersect(viewport)),
        );
        stale.retain(|area| !area.is_zero_area());
        if stale.iter().map(Rect::area).sum::<f64>() > viewport.area() / 2.0 {
            stale = vec![viewport];
        } else if let Some(moved) = moved
            && moved != Vec2::ZERO
        {
            copy(
                device,
                queue,
                picture,
                (still - moved).origin(),
                spare,
                still,
            );
            std::mem::swap(picture, spare);
        }
        for drawn in scenes.values_mut() {
            drawn.fresh = false;
        }

        for area in stale {
            self.scene.reset();
            for page in visible.clone() {
                let paper = place(&pages[page]);
                if paper.intersect(area).is_zero_area() {
                    continue;
                }
                let onto = Affine::translate(paper.origin() - area.origin()) * Affine::scale(zoom);
                let sheet = Rect::from_origin_size(Point::ZERO, pages[page].size());
                self.scene
                    .fill(Fill::NonZero, onto, Color::WHITE, None, &sheet);
                if let Some(drawn) = scenes.get(&page) {
                    self.scene.append(&drawn.scene, Some(onto));
                }
            }
            // vello draws from a texture's corner, so a part of the picture is drawn into the
            // spare texture and copied to its place.
            self.renderer.render_to_texture(
                device,
                queue,
                &self.scene,
                &spare.1,
                &RenderParams {
                    base_color: BACKGROUND,
                    width: area.width() as u32,
                    height: area.height() as u32,
                    antialiasing_method: AaConfig::Area,
                },
            )?;
            if area == viewport {
                std::mem::swap(picture, spare);
            } else {
                copy(device, queue, spare, Point::ZERO, picture, area);
            }
        }
        self.shown = Some((zoom, origin));
        Ok(&picture.0)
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

/// Stacks the pages in a column, each centered on the widest: where each sits and the size of
/// the whole, in points.
fn column(document: &Document) -> (Vec<Rect>, Size) {
    let sizes: Vec<Size> = (0..document.page_count())
        .map(|page| document.page_size(page))
        .collect();
    let width = sizes.iter().map(|size| size.width).fold(0.0, f64::max);
    let mut y = 0.0;
    let pages = sizes
        .iter()
        .map(|size| {
            let page = Rect::from_origin_size(((width - size.width) / 2.0, y), *size);
            y = page.y1 + GAP;
            page
        })
        .collect();
    (pages, Size::new(width, (y - GAP).max(0.0)))
}

fn frame(device: &wgpu::Device, size: wgpu::Extent3d) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("feuillet viewport"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// Copies the pixels of one texture, from `from` on, onto the area `to` of another.
fn copy(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    source: &(wgpu::Texture, wgpu::TextureView),
    from: Point,
    target: &(wgpu::Texture, wgpu::TextureView),
    to: Rect,
) {
    let at = |texture, corner: Point| wgpu::TexelCopyTextureInfo {
        texture,
        mip_level: 0,
        origin: wgpu::Origin3d {
            x: corner.x as u32,
            y: corner.y as u32,
            z: 0,
        },
        aspect: wgpu::TextureAspect::All,
    };
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_texture(
        at(&source.0, from),
        at(&target.0, to.origin()),
        wgpu::Extent3d {
            width: to.width() as u32,
            height: to.height() as u32,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
}
