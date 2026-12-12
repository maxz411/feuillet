//! Turns the drawing instructions of a PDF page into a vello scene.

use std::collections::HashMap;
use std::sync::Arc;

use hayro_interpret::encode::EncodedShadingType;
use hayro_interpret::font::{Glyph, GlyphRun, HintingCache, OutlineGlyph};
use hayro_interpret::gradient::SvgGradientKind;
use hayro_interpret::hayro_cmap::WritingMode;
use hayro_interpret::pattern::{Pattern, ShadingPattern, TilingPattern};
use hayro_interpret::util::x_y_advances;
use hayro_interpret::{
    BlendMode, CacheKey, ClipPath, Device, DrawMode, DrawProps, FillRule, Image, ImageData,
    ImageDrawProps, LumaData, MaskType, Paint, RasterImage, SoftMask, StrokeProps,
};
use vello::Scene;
use vello::kurbo::{Affine, BezPath, Dashes, Line, PathSeg, Rect, Shape, Stroke};
use vello::peniko::color::DynamicColor;
use vello::peniko::{
    self, Blob, BrushRef, Color, ColorStop, Compose, Extend, Fill, Gradient, ImageAlphaType,
    ImageBrush, ImageFormat, ImageQuality, Mix, Style, WeakBlob,
};

/// The largest side of anything rasterized for the scene, well inside vello's image atlas.
const MAX_TEXTURE: f64 = 4096.0;
/// A tiling pattern needing more copies than this is left unpainted.
const MAX_TILES: i64 = 20_000;
/// The thinnest a stroked path and a stroked glyph may get, in pixels.
const MIN_PATH_STROKE: f64 = 1.0;
const MIN_TEXT_STROKE: f64 = 0.25;
/// The sizes of text, in pixels per em, that are fitted to the pixel grid: smaller has no
/// detail to fit, larger shows no difference.
const HINTED_SIZES: std::ops::RangeInclusive<f64> = 4.0..=128.0;
/// The units per em of the glyph outlines hayro hands out.
const UNITS_PER_EM: f64 = 1000.0;

/// What outlives one page's scene: glyph outlines, and the pixels of images that some scene
/// still shows.
#[derive(Default)]
pub(crate) struct Cache {
    outlines: HashMap<u128, Arc<BezPath>>,
    /// Outlines fitted to the pixel grid at `hinted_scale`, by glyph and size in pixels per em.
    /// `None` is a glyph whose font cannot be fitted.
    hinted: HashMap<(u128, u32), Option<Arc<BezPath>>>,
    hinted_scale: f64,
    images: HashMap<ImageKey, CachedImage>,
}

/// The image stream, the size it was decoded for, and for a stencil the color it is painted in.
type ImageKey = (u128, (u32, u32), [u8; 4]);

/// An image's pixels are owned by the scenes drawing it and go away with them.
struct CachedImage {
    pixels: WeakBlob<u8>,
    width: u32,
    height: u32,
    quality: ImageQuality,
    scale: Affine,
}

/// A decoded image and the scale that makes it cover the frame the PDF gives it.
struct Picture {
    image: ImageBrush,
    scale: Affine,
}

impl Cache {
    /// Drops what no scene drawn at `scale` will use: the pixels of images no scene shows
    /// any more, and outlines fitted to another scale's pixels.
    pub(crate) fn prepare(&mut self, scale: f64) {
        self.images
            .retain(|_, image| image.pixels.upgrade().is_some());
        if self.hinted_scale != scale {
            self.hinted.clear();
            self.hinted_scale = scale;
        }
    }

    fn picture(&self, key: &ImageKey) -> Option<Picture> {
        let cached = self.images.get(key)?;
        Some(Picture {
            image: brush(
                cached.pixels.upgrade()?,
                cached.width,
                cached.height,
                cached.quality,
            ),
            scale: cached.scale,
        })
    }

    fn keep(
        &mut self,
        key: ImageKey,
        pixels: Vec<u8>,
        (width, height): (u32, u32),
        interpolate: bool,
        scale: (f32, f32),
    ) -> Picture {
        let pixels = Blob::new(Arc::new(pixels));
        let quality = if interpolate {
            ImageQuality::Medium
        } else {
            ImageQuality::Low
        };
        let scale = Affine::scale_non_uniform(f64::from(scale.0), f64::from(scale.1));
        self.images.insert(
            key,
            CachedImage {
                pixels: pixels.downgrade(),
                width,
                height,
                quality,
                scale,
            },
        );
        Picture {
            image: brush(pixels, width, height, quality),
            scale,
        }
    }
}

fn brush(pixels: Blob<u8>, width: u32, height: u32, quality: ImageQuality) -> ImageBrush {
    ImageBrush::new(peniko::ImageData {
        data: pixels,
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width,
        height,
    })
    .with_quality(quality)
}

pub(crate) struct SceneDevice<'s, 'a> {
    scene: &'s mut Scene,
    cache: &'s mut Cache,
    /// Pixels per unit of the scene's space, for whatever depends on resolution.
    scale: f64,
    hinting: HintingCache,
    /// Everything drawn lies inside this rectangle of the scene's space.
    bounds: Rect,
    /// For each open clip path, the part of the bounds inside the rectangular ones so far, and
    /// whether this one is a rectangle. A layer costs every pixel it covers, so a rectangle
    /// gets none: only what is drawn across its edges is clipped, each to its own extent.
    clips: Vec<(Rect, bool)>,
    /// The soft mask of the drawing operations so far, whose layer is still open: consecutive
    /// operations under one mask share one layer.
    mask: Option<SoftMask<'a>>,
    /// The soft mask of each open transparency group.
    groups: Vec<Option<SoftMask<'a>>>,
}

impl<'s, 'a> SceneDevice<'s, 'a> {
    pub(crate) fn new(
        scene: &'s mut Scene,
        cache: &'s mut Cache,
        scale: f64,
        bounds: Rect,
    ) -> Self {
        Self {
            scene,
            cache,
            scale,
            hinting: HintingCache::new(),
            bounds,
            clips: Vec::new(),
            mask: None,
            groups: Vec::new(),
        }
    }

    pub(crate) fn finish(&mut self) {
        self.close_mask();
    }

    /// The part of something covering `area` that the bounds and the rectangular clip paths
    /// leave to see, and whether that is less than all of it.
    fn visible(&self, area: Rect) -> (Rect, bool) {
        let inside = self.clips.last().map_or(self.bounds, |clip| clip.0);
        let visible = area.intersect(inside);
        (visible, visible != area)
    }

    fn set_mask(&mut self, mask: Option<&SoftMask<'a>>) {
        if self.mask.as_ref() == mask {
            return;
        }
        self.close_mask();
        if let Some(mask) = mask {
            self.scene.push_layer(
                Fill::NonZero,
                Mix::Normal,
                1.0,
                Affine::IDENTITY,
                &self.bounds,
            );
            self.mask = Some(mask.clone());
        }
    }

    /// Must run before anything that opens or closes a layer, to keep layers nested.
    fn close_mask(&mut self) {
        if let Some(mask) = self.mask.take() {
            self.apply_mask(&mask);
            self.scene.pop_layer();
        }
    }

    /// Masks what the current layer holds so far. Transfer functions are not applied.
    fn apply_mask(&mut self, mask: &SoftMask<'a>) {
        match mask.mask_type() {
            MaskType::Luminosity => {
                self.scene.push_luminance_mask_layer(
                    Fill::NonZero,
                    1.0,
                    Affine::IDENTITY,
                    &self.bounds,
                );
                let backdrop = color(&mask.background_color().to_rgba());
                self.scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    backdrop,
                    None,
                    &self.bounds,
                );
            }
            MaskType::Alpha => self.scene.push_layer(
                Fill::NonZero,
                peniko::BlendMode::new(Mix::Normal, Compose::DestIn),
                1.0,
                Affine::IDENTITY,
                &self.bounds,
            ),
        }
        mask.interpret(self);
        self.close_mask();
        self.scene.pop_layer();
    }

    /// Runs drawing instructions of their own (a Type 3 glyph) inside the current operation,
    /// keeping its soft mask layer open around them.
    fn nested(&mut self, draw: impl FnOnce(&mut Self)) {
        let outer = self.mask.take();
        draw(self);
        self.close_mask();
        self.mask = outer;
    }

    fn draw(&mut self, path: &BezPath, transform: Affine, props: &DrawProps<'a>, style: &Style) {
        let mut area = transform.transform_rect_bbox(path.bounding_box());
        if let Style::Stroke(stroke) = style {
            let (x, y) = x_y_advances(&transform);
            let reach =
                x.length().max(y.length()) * stroke.width / 2.0 * stroke.miter_limit.max(2.0);
            area = area.inflate(reach, reach);
        }
        let (area, cut) = self.visible(area);
        if area.is_zero_area() {
            return;
        }

        self.set_mask(props.soft_mask.as_ref());
        let layer = self.push_layer(props.blend_mode, area, cut);
        match &props.paint {
            Paint::Color(paint) => {
                self.paint(path, transform, style, color(&paint.to_rgba()).into(), None);
            }
            Paint::Pattern(pattern) => match pattern.as_ref() {
                Pattern::Shading(shading) => self.shade(path, transform, style, shading, area),
                Pattern::Tiling(tiling) => self.tile(path, transform, style, tiling, area),
            },
        }
        if layer {
            self.scene.pop_layer();
        }
    }

    /// Opens a layer over `area` if what is drawn next is blended or has to be cut to it, and
    /// tells whether it did.
    fn push_layer(&mut self, blend_mode: BlendMode, area: Rect, cut: bool) -> bool {
        if blend_mode != BlendMode::Normal {
            self.scene
                .push_layer(Fill::NonZero, mix(blend_mode), 1.0, Affine::IDENTITY, &area);
        } else if cut {
            self.scene
                .push_clip_layer(Fill::NonZero, Affine::IDENTITY, &area);
        }
        blend_mode != BlendMode::Normal || cut
    }

    fn paint(
        &mut self,
        path: &BezPath,
        transform: Affine,
        style: &Style,
        brush: BrushRef<'_>,
        brush_transform: Option<Affine>,
    ) {
        match style {
            Style::Fill(fill) => self
                .scene
                .fill(*fill, transform, brush, brush_transform, path),
            Style::Stroke(stroke) => {
                self.scene
                    .stroke(stroke, transform, brush, brush_transform, path);
            }
        }
    }

    fn shade(
        &mut self,
        path: &BezPath,
        transform: Affine,
        style: &Style,
        shading: &ShadingPattern,
        area: Rect,
    ) {
        let clip = shading.shading.clip_path.as_ref();
        if let Some(clip) = clip {
            self.scene
                .push_clip_layer(Fill::NonZero, Affine::IDENTITY, clip);
        }
        let encoded = shading.encode();
        let to_path = transform.inverse();
        if let EncodedShadingType::RadialAxial(gradient) = &encoded.shading_type
            && let Some(native) = gradient.as_svg_gradient(&encoded, 0.01)
        {
            let stops: Vec<ColorStop> = native
                .stops
                .iter()
                .map(|stop| ColorStop {
                    offset: stop.offset,
                    color: DynamicColor::from_alpha_color(Color::new(stop.color)),
                })
                .collect();
            let gradient = match native.kind {
                SvgGradientKind::Linear { start, end } => Gradient::new_linear(start, end),
                SvgGradientKind::Radial {
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                } => Gradient::new_two_point_radial(
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                ),
            }
            .with_extend(Extend::Pad)
            .with_stops(stops.as_slice());
            self.paint(
                path,
                transform,
                style,
                (&gradient).into(),
                Some(to_path * native.transform),
            );
        } else {
            // Mesh and function shadings have no vector form: rasterize the part in view.
            let resolution =
                resolution(self.scale).min(MAX_TEXTURE / area.width().max(area.height()));
            let texture = encoded.render_texture(area, resolution as f32);
            let image = brush(
                Blob::new(Arc::new(texture.data)),
                texture.width,
                texture.height,
                ImageQuality::Medium,
            );
            self.paint(
                path,
                transform,
                style,
                (&image).into(),
                Some(to_path * texture.transform),
            );
        }
        if clip.is_some() {
            self.scene.pop_layer();
        }
    }

    /// Paints a tiling pattern as vectors: the cell is drawn once and repeated over the path.
    fn tile(
        &mut self,
        path: &BezPath,
        transform: Affine,
        style: &Style,
        tiling: &TilingPattern<'a>,
        area: Rect,
    ) {
        let visible = tiling.matrix.inverse().transform_rect_bbox(area);
        let x_step = f64::from(tiling.x_step.abs());
        let y_step = f64::from(tiling.y_step.abs());
        let (first_column, columns) = copies(
            visible.x0,
            visible.x1,
            tiling.bbox.x0,
            tiling.bbox.x1,
            x_step,
        );
        let (first_row, rows) = copies(
            visible.y0,
            visible.y1,
            tiling.bbox.y0,
            tiling.bbox.y1,
            y_step,
        );
        if columns.saturating_mul(rows) > MAX_TILES {
            return;
        }

        let mut cell = Scene::new();
        let mut device = SceneDevice::new(
            &mut cell,
            self.cache,
            self.scale,
            tiling.matrix.transform_rect_bbox(tiling.bbox),
        );
        tiling.interpret(&mut device, tiling.matrix);
        device.finish();

        self.scene
            .push_layer(style, Mix::Normal, tiling.opacity, transform, path);
        let from_pattern = tiling.matrix.inverse();
        for row in first_row..first_row + rows {
            for column in first_column..first_column + columns {
                let offset = Affine::translate((column as f64 * x_step, row as f64 * y_step));
                self.scene
                    .append(&cell, Some(tiling.matrix * offset * from_pattern));
            }
        }
        self.scene.pop_layer();
    }

    fn stroke(&self, props: &StrokeProps, transform: Affine, min_width: f64) -> Stroke {
        let (x, y) = x_y_advances(&transform);
        let pixels_per_unit = x.length().max(y.length()) * self.scale;
        let mut width = f64::from(props.line_width);
        if pixels_per_unit > 0.0 && width * pixels_per_unit < min_width {
            width = min_width / pixels_per_unit;
        }
        // A dash pattern far below a pixel is solid to the eye and endless to dash.
        let period: f32 = props.dash_array.iter().map(|dash| dash.abs()).sum();
        let dash_pattern = if f64::from(period) * pixels_per_unit >= 0.1 {
            props
                .dash_array
                .iter()
                .map(|dash| f64::from(*dash))
                .collect()
        } else {
            Dashes::new()
        };
        Stroke {
            width,
            join: props.line_join,
            miter_limit: f64::from(props.miter_limit),
            start_cap: props.line_cap,
            end_cap: props.line_cap,
            dash_pattern,
            dash_offset: f64::from(props.dash_offset),
        }
    }

    fn outline(&mut self, glyph: &OutlineGlyph) -> Arc<BezPath> {
        self.cache
            .outlines
            .entry(glyph.identifier().glyph_key())
            .or_insert_with(|| Arc::new(glyph.outline()))
            .clone()
    }

    /// The outline to fill a glyph with and where to place it. Upright text is fitted to the
    /// pixel grid: its outline is hinted for its size in pixels and its baseline moved onto a
    /// pixel row, which keeps horizontal strokes crisp and x-heights even. Only heights are
    /// fitted, so glyphs keep the widths and positions the PDF gives them.
    fn fitted(&mut self, glyph: &OutlineGlyph, transform: Affine) -> (Arc<BezPath>, Affine) {
        let [a, b, c, d, e, f] = transform.as_coeffs();
        let size = d.abs() * UNITS_PER_EM * self.scale;
        if b == 0.0 && HINTED_SIZES.contains(&size) {
            let size = size as f32;
            let hinted = self
                .cache
                .hinted
                .entry((glyph.identifier().glyph_key(), size.to_bits()))
                .or_insert_with(|| glyph.hinted_outline(size, &self.hinting).map(Arc::new));
            if let Some(hinted) = hinted {
                let baseline = (f * self.scale).round() / self.scale;
                return (hinted.clone(), Affine::new([a, b, c, d, e, baseline]));
            }
        }
        (self.outline(glyph), transform)
    }

    fn raster(&mut self, raster: &RasterImage<'_>, target: (u32, u32)) -> Option<Picture> {
        let key = (raster.cache_key(), target, [0; 4]);
        if let Some(picture) = self.cache.picture(&key) {
            return Some(picture);
        }
        let mut picture = None;
        raster.with_rgba(
            |image, alpha| {
                picture = Some(self.cache.keep(
                    key,
                    rgba(&image, alpha.as_ref()),
                    (image.width(), image.height()),
                    image.interpolate(),
                    image.scale_factors(),
                ));
            },
            Some(target),
        );
        picture
    }

    /// A stencil as an image of one color, opaque where the stencil paints.
    fn stencil(&mut self, stream: u128, stencil: &LumaData, [r, g, b, a]: [u8; 4]) -> Picture {
        let key = (stream, (stencil.width, stencil.height), [r, g, b, a]);
        if let Some(picture) = self.cache.picture(&key) {
            return picture;
        }
        let pixels = stencil
            .data
            .iter()
            .flat_map(|cover| [r, g, b, (u16::from(*cover) * u16::from(a) / 255) as u8])
            .collect();
        self.cache.keep(
            key,
            pixels,
            (stencil.width, stencil.height),
            stencil.interpolate,
            stencil.scale_factors,
        )
    }
}

impl<'a> Device<'a> for SceneDevice<'_, 'a> {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        let (fill, stroke) = match draw_mode {
            DrawMode::Fill(rule) => (Some(rule), None),
            DrawMode::Stroke(stroke) => (None, Some(stroke)),
            DrawMode::FillAndStroke(rule, stroke) => (Some(rule), Some(stroke)),
            DrawMode::Invisible => (None, None),
        };
        if let Some(rule) = fill {
            self.draw(
                path,
                props.transform,
                &props,
                &Style::Fill(fill_rule(*rule)),
            );
        }
        if let Some(stroke) = stroke {
            let stroke = self.stroke(stroke, props.transform, MIN_PATH_STROKE);
            self.draw(path, props.transform, &props, &Style::Stroke(stroke));
        }
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        self.close_mask();
        let sides = clip_path.path.segments();
        let rectangle = sides.clone().count() == 4
            && sides.clone().all(|side| match side {
                PathSeg::Line(Line { p0, p1 }) => p0.x == p1.x || p0.y == p1.y,
                _ => false,
            });
        let mut inside = self.clips.last().map_or(self.bounds, |clip| clip.0);
        if rectangle {
            inside = inside.intersect(clip_path.path.bounding_box());
        } else {
            self.scene.push_clip_layer(
                fill_rule(clip_path.fill),
                Affine::IDENTITY,
                &clip_path.path,
            );
        }
        self.clips.push((inside, rectangle));
    }

    fn pop_clip(&mut self) {
        self.close_mask();
        if let Some((_, false)) = self.clips.pop() {
            self.scene.pop_layer();
        }
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
        _isolated: bool,
        _knockout: bool,
    ) {
        self.close_mask();
        self.scene.push_layer(
            Fill::NonZero,
            mix(blend_mode),
            opacity,
            Affine::IDENTITY,
            &self.bounds,
        );
        self.groups.push(mask);
    }

    fn pop_transparency_group(&mut self) {
        self.close_mask();
        if let Some(Some(mask)) = self.groups.pop() {
            self.apply_mask(&mask);
        }
        self.scene.pop_layer();
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let (fill, stroke) = match draw_mode {
            DrawMode::Fill(_) => (true, None),
            DrawMode::Stroke(stroke) => (false, Some(stroke)),
            DrawMode::FillAndStroke(_, stroke) => (true, Some(stroke)),
            DrawMode::Invisible => return,
        };
        // A stroke follows the unfitted outline, so text that is also stroked is not fitted.
        let fit = stroke.is_none() && glyph_run.writing_mode() == WritingMode::Horizontal;
        for glyph in glyph_run.glyphs() {
            match &**glyph {
                Glyph::Outline(outline) => {
                    let transform = props.transform * glyph.transform();
                    if fit {
                        let (outline, transform) = self.fitted(outline, transform);
                        self.draw(&outline, transform, &props, &Style::Fill(Fill::NonZero));
                        continue;
                    }
                    let outline = self.outline(outline);
                    if fill {
                        self.draw(&outline, transform, &props, &Style::Fill(Fill::NonZero));
                    }
                    if let Some(stroke) = stroke {
                        // The line width is measured in text space, not in the glyph's.
                        let stroke = self.stroke(stroke, props.transform, MIN_TEXT_STROKE);
                        self.draw(
                            &(glyph.transform() * (*outline).clone()),
                            props.transform,
                            &props,
                            &Style::Stroke(stroke),
                        );
                    }
                }
                Glyph::Type3(type3) => self.nested(|device| {
                    type3.interpret(device, props.transform, glyph.transform(), &props.paint);
                }),
            }
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let frame = Rect::new(
            0.0,
            0.0,
            f64::from(image.width()),
            f64::from(image.height()),
        );
        let (area, cut) = self.visible(props.transform.transform_rect_bbox(frame));
        if area.is_zero_area() {
            return;
        }
        // Decode no more pixels than the image may come to cover on screen.
        let (x, y) = x_y_advances(&props.transform);
        let resolution = resolution(self.scale);
        let target = (
            pixels(x.length() * frame.width() * resolution),
            pixels(y.length() * frame.height() * resolution),
        );

        self.set_mask(props.soft_mask.as_ref());
        let layer = self.push_layer(props.blend_mode, area, cut);
        match image {
            Image::Raster(raster) => {
                if let Some(picture) = self.raster(&raster, target) {
                    self.scene
                        .draw_image(&picture.image, props.transform * picture.scale);
                }
            }
            Image::Stencil(stencil) => {
                let stream = stencil.cache_key();
                stencil.with_stencil(
                    |cover, paint| match paint {
                        Paint::Color(paint) => {
                            let picture = self.stencil(stream, &cover, paint.to_rgba().to_rgba8());
                            self.scene
                                .draw_image(&picture.image, props.transform * picture.scale);
                        }
                        Paint::Pattern(_) => {
                            // Paint the pattern over the frame, then keep it where the
                            // stencil paints.
                            self.scene.push_layer(
                                Fill::NonZero,
                                Mix::Normal,
                                1.0,
                                Affine::IDENTITY,
                                &area,
                            );
                            let pattern = DrawProps {
                                transform: props.transform,
                                paint: paint.clone(),
                                soft_mask: props.soft_mask.clone(),
                                blend_mode: BlendMode::Normal,
                            };
                            self.draw(
                                &frame.to_path(0.1),
                                props.transform,
                                &pattern,
                                &Style::Fill(Fill::NonZero),
                            );
                            self.scene.push_layer(
                                Fill::NonZero,
                                peniko::BlendMode::new(Mix::Normal, Compose::DestIn),
                                1.0,
                                Affine::IDENTITY,
                                &area,
                            );
                            let picture = self.stencil(stream, &cover, [0, 0, 0, 255]);
                            self.scene
                                .draw_image(&picture.image, props.transform * picture.scale);
                            self.scene.pop_layer();
                            self.scene.pop_layer();
                        }
                    },
                    Some(target),
                );
            }
        }
        if layer {
            self.scene.pop_layer();
        }
    }
}

/// The first copy of a pattern cell that reaches the visible span, and how many do.
fn copies(
    visible_start: f64,
    visible_end: f64,
    cell_start: f64,
    cell_end: f64,
    step: f64,
) -> (i64, i64) {
    let first = ((visible_start - cell_end) / step).ceil() as i64;
    let last = ((visible_end - cell_start) / step).floor() as i64;
    (first, last.saturating_sub(first).saturating_add(1).max(0))
}

/// The pixels per unit that what a scene drawn for `scale` rasterizes (images, mesh shadings)
/// is sharp up to: the next power of two, so that a scene can be shown somewhat larger than
/// it was drawn for, and scenes drawn for nearby scales share their decoded images.
pub(crate) fn resolution(scale: f64) -> f64 {
    scale.log2().ceil().exp2()
}

fn pixels(length: f64) -> u32 {
    length.ceil().clamp(1.0, MAX_TEXTURE) as u32
}

/// Interleaves an image's color with its alpha, which may be stored at another resolution.
fn rgba(image: &ImageData, alpha: Option<&LumaData>) -> Vec<u8> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let at = y * width + x;
            let rgb = match image {
                ImageData::Rgb(rgb) => rgb.data.get(at * 3..at * 3 + 3),
                ImageData::Luma(luma) => luma.data.get(at..at + 1),
            };
            let alpha = alpha.map_or(255, |alpha| {
                let row = y * alpha.height as usize / height;
                let column = x * alpha.width as usize / width;
                alpha
                    .data
                    .get(row * alpha.width as usize + column)
                    .copied()
                    .unwrap_or(255)
            });
            match rgb {
                Some([r, g, b]) => pixels.extend([*r, *g, *b, alpha]),
                Some([gray]) => pixels.extend([*gray, *gray, *gray, alpha]),
                _ => pixels.extend([0; 4]),
            }
        }
    }
    pixels
}

fn color(color: &hayro_interpret::color::AlphaColor) -> Color {
    Color::new(color.components())
}

fn fill_rule(rule: FillRule) -> Fill {
    match rule {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

fn mix(blend_mode: BlendMode) -> Mix {
    match blend_mode {
        BlendMode::Normal => Mix::Normal,
        BlendMode::Multiply => Mix::Multiply,
        BlendMode::Screen => Mix::Screen,
        BlendMode::Overlay => Mix::Overlay,
        BlendMode::Darken => Mix::Darken,
        BlendMode::Lighten => Mix::Lighten,
        BlendMode::ColorDodge => Mix::ColorDodge,
        BlendMode::ColorBurn => Mix::ColorBurn,
        BlendMode::HardLight => Mix::HardLight,
        BlendMode::SoftLight => Mix::SoftLight,
        BlendMode::Difference => Mix::Difference,
        BlendMode::Exclusion => Mix::Exclusion,
        BlendMode::Hue => Mix::Hue,
        BlendMode::Saturation => Mix::Saturation,
        BlendMode::Color => Mix::Color,
        BlendMode::Luminosity => Mix::Luminosity,
    }
}
