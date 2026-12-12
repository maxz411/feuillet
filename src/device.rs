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
use vello::kurbo::{Affine, BezPath, Dashes, Rect, Shape, Stroke};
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
pub(crate) const MIN_PATH_STROKE: f64 = 1.0;
const MIN_TEXT_STROKE: f64 = 0.25;
/// The sizes of text, in pixels per em, that are fitted to the pixel grid: smaller has no
/// detail to fit, larger shows no difference.
pub(crate) const HINTED_SIZES: std::ops::RangeInclusive<f64> = 4.0..=128.0;
/// The units per em of the glyph outlines hayro hands out.
pub(crate) const UNITS_PER_EM: f64 = 1000.0;

/// What outlives one page's scene: glyph outlines, and the pixels of images that some scene
/// still shows.
#[derive(Default)]
pub(crate) struct Cache {
    outlines: HashMap<u128, Arc<BezPath>>,
    /// Outlines fitted to the pixel grid at `hinted_scale`, by glyph and size in pixels per em.
    /// `None` is a glyph whose font cannot be fitted.
    hinted: HashMap<(u128, u32), Option<Arc<BezPath>>>,
    hinted_scale: f64,
    /// Hayro's key only identifies the stream. The draw's color space and transfer
    /// function affect the pixels, so always verify those before reusing an atlas slot.
    images: HashMap<(u128, u32, u32), WeakBlob<u8>>,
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
        self.images.retain(|_, image| image.upgrade().is_some());
        if self.hinted_scale != scale {
            self.hinted.clear();
            self.hinted_scale = scale;
        }
    }

    fn picture(
        &mut self,
        stream: u128,
        (w, h): (u32, u32),
        interpolate: bool,
        scale: (f32, f32),
        sample: impl Fn(u32, u32) -> [u8; 4],
    ) -> Picture {
        // Some filters ignore Hayro's target dimensions. Bound the *decoded* texture,
        // preserving the original mapping even when only one axis has to shrink.
        let width = w.min(MAX_TEXTURE as u32);
        let height = h.min(MAX_TEXTURE as u32);
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        if (width, height) == (w, h) {
            for y in 0..height {
                for x in 0..width {
                    data.extend(sample(x, y));
                }
            }
        } else {
            for y in 0..height {
                for x in 0..width {
                    data.extend(box_sample(&sample, (w, h), (width, height), (x, y)));
                }
            }
        }

        let key = (stream, width, height);
        let pixels = self
            .images
            .get(&key)
            .and_then(WeakBlob::upgrade)
            .filter(|cached| cached.data() == data)
            .unwrap_or_else(|| {
                let pixels = Blob::new(Arc::new(data));
                self.images.insert(key, pixels.downgrade());
                pixels
            });
        let quality = if interpolate {
            ImageQuality::Medium
        } else {
            ImageQuality::Low
        };
        Picture {
            image: brush(pixels, width, height, quality),
            scale: Affine::scale_non_uniform(
                f64::from(scale.0) * f64::from(w) / f64::from(width),
                f64::from(scale.1) * f64::from(h) / f64::from(height),
            ),
        }
    }
}

/// Integrate each texel's overlap in premultiplied color, then restore straight alpha.
/// Coordinates are integer multiples of 1/destination_size in source pixel space.
fn box_sample(
    sample: &impl Fn(u32, u32) -> [u8; 4],
    (w, h): (u32, u32),
    (width, height): (u32, u32),
    (x, y): (u32, u32),
) -> [u8; 4] {
    let coverage = |at: u32, src: u32, dst: u32| {
        let start = u64::from(at) * u64::from(src);
        let end = start + u64::from(src);
        let unit = u64::from(dst);
        (start / unit..end.div_ceil(unit))
            .map(move |i| (i as u32, end.min((i + 1) * unit) - start.max(i * unit)))
    };
    let mut rgb = [0u64; 3];
    let mut alpha = 0;
    for (row, dy) in coverage(y, h, height) {
        for (col, dx) in coverage(x, w, width) {
            let pixel = sample(col, row);
            let weight = dx * dy * u64::from(pixel[3]);
            alpha += weight;
            for i in 0..3 {
                rgb[i] += u64::from(pixel[i]) * weight;
            }
        }
    }
    if alpha == 0 {
        return [0; 4];
    }
    let area = u64::from(w) * u64::from(h);
    let [r, g, b] = rgb.map(|sum| ((sum + alpha / 2) / alpha) as u8);
    [r, g, b, ((alpha + area / 2) / area) as u8]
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

struct Clip {
    bounds: Rect,
    path: Option<Box<PathClip>>,
}

struct PathClip {
    rule: Fill,
    outline: BezPath,
    parent: Scene,
    blend: Option<BlendMode>,
}

pub(crate) struct SceneDevice<'s, 'a> {
    scene: &'s mut Scene,
    cache: &'s mut Cache,
    /// Pixels per unit of the scene's space, for whatever depends on resolution.
    scale: f64,
    hinting: HintingCache,
    /// Everything drawn lies inside this rectangle of the scene's space.
    bounds: Rect,
    clips: Vec<Clip>,
    /// Clips opened inside the current transparency group start here.
    clip_start: usize,
    /// The soft mask of each open transparency group.
    groups: Vec<(Option<SoftMask<'a>>, usize)>,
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
            clip_start: 0,
            groups: Vec::new(),
        }
    }

    /// The part of something covering `area` that the bounds and the rectangular clip paths
    /// leave to see, and whether that is less than all of it.
    fn visible(&self, area: Rect) -> (Rect, bool) {
        let inside = self.clips.last().map_or(self.bounds, |clip| clip.bounds);
        let visible = area.intersect(inside);
        (visible, visible != area)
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
        let start = self.clip_start;
        self.clip_start = self.clips.len();
        mask.interpret(self);
        self.clip_start = start;
        self.scene.pop_layer();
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

        let mask = props.soft_mask.as_ref();
        let layer = self.push_layer(props.blend_mode, mask.is_some(), area, cut);
        match &props.paint {
            Paint::Color(paint) => {
                self.paint(path, transform, style, color(&paint.to_rgba()).into(), None);
            }
            Paint::Pattern(pattern) => match pattern.as_ref() {
                Pattern::Shading(shading) => self.shade(path, transform, style, shading, area),
                Pattern::Tiling(tiling) => self.tile(path, transform, style, tiling, area),
            },
        }
        if let Some(mask) = mask {
            self.apply_mask(mask);
        }
        if layer {
            self.scene.pop_layer();
        }
    }

    /// Mask each draw separately, then blend the masked source into its actual backdrop.
    /// Keep the layer's own edges outside the antialiased outline, except at a real clip.
    fn push_layer(&mut self, blend: BlendMode, masked: bool, area: Rect, cut: bool) -> bool {
        self.record_blend(blend);
        if !masked && blend == BlendMode::Normal && !cut {
            return false;
        }
        let bounds = self.clips.last().map_or(self.bounds, |clip| clip.bounds);
        let layer = area
            .inflate(1.0 / self.scale, 1.0 / self.scale)
            .intersect(bounds);
        if masked || blend != BlendMode::Normal {
            self.scene
                .push_layer(Fill::NonZero, mix(blend), 1., Affine::IDENTITY, &layer);
        } else {
            self.scene
                .push_clip_layer(Fill::NonZero, Affine::IDENTITY, &layer);
        }
        true
    }

    // Composite a clip once even when the PDF changes paint halfway through.
    // A single draw can pass its mode straight through. Multiply and Screen
    // are associative, so repeated draws can use that same mode as a group.
    // For mixed operations keep the individual blends inside one source-over group.
    fn record_blend(&mut self, mode: BlendMode) {
        if let Some(path) = self.clips[self.clip_start..]
            .iter_mut()
            .rev()
            .find_map(|clip| clip.path.as_mut())
        {
            path.blend = Some(match path.blend {
                None => mode,
                Some(previous)
                    if previous == mode
                        && matches!(mode, BlendMode::Multiply | BlendMode::Screen) =>
                {
                    mode
                }
                _ => BlendMode::Normal,
            });
        }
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
        if rows == 0 || columns == 0 || columns.saturating_mul(rows) > MAX_TILES {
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

        self.scene
            .push_layer(style, Mix::Normal, tiling.opacity, transform, path);
        let from_pattern = tiling.matrix.inverse();
        for row in first_row..=first_row.saturating_add(rows - 1) {
            for column in first_column..=first_column.saturating_add(columns - 1) {
                let offset = Affine::translate((column as f64 * x_step, row as f64 * y_step));
                self.scene
                    .append(&cell, Some(tiling.matrix * offset * from_pattern));
            }
        }
        self.scene.pop_layer();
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
        let mut picture = None;
        raster.with_rgba(
            |image, alpha| {
                picture = Some(self.cache.picture(
                    raster.cache_key(),
                    (image.width(), image.height()),
                    image.interpolate(),
                    image.scale_factors(),
                    |x, y| rgba(&image, alpha.as_ref(), x, y),
                ));
            },
            Some(target),
        );
        picture
    }

    /// A stencil as an image of one color, opaque where the stencil paints.
    fn stencil(&mut self, stream: u128, stencil: &LumaData, [r, g, b, a]: [u8; 4]) -> Picture {
        self.cache.picture(
            stream,
            (stencil.width, stencil.height),
            stencil.interpolate,
            stencil.scale_factors,
            |x, y| {
                let cover = stencil.data[y as usize * stencil.width as usize + x as usize];
                [r, g, b, (u16::from(cover) * u16::from(a) / 255) as u8]
            },
        )
    }
}

// Form XObjects pass their transformed BBox as a path. Accept exactly one
// contour with four alternating nonzero edges, including reversed winding.
pub(crate) fn rectangle(path: &BezPath) -> Option<Rect> {
    use vello::kurbo::PathEl::{ClosePath, LineTo, MoveTo};
    let [MoveTo(a), LineTo(b), LineTo(c), LineTo(d), end @ ..] = path.elements() else {
        return None;
    };
    if !matches!(end, [ClosePath]) && !matches!(end,[LineTo(p)] | [LineTo(p),ClosePath] if p==a) {
        return None;
    }
    let horizontal = a.y == b.y && b.x == c.x && c.y == d.y && d.x == a.x;
    let vertical = a.x == b.x && b.y == c.y && c.x == d.x && d.y == a.y;
    (a.x != c.x && a.y != c.y && (horizontal || vertical)).then(|| Rect::from_points(*a, *c))
}

impl<'a> Device<'a> for SceneDevice<'_, 'a> {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        let (fill, stroke_props) = match draw_mode {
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
        if let Some(stroke_props) = stroke_props {
            let stroke = stroke(stroke_props, props.transform, MIN_PATH_STROKE, self.scale);
            self.draw(path, props.transform, &props, &Style::Stroke(stroke));
        }
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        if let Some(rect) = rectangle(&clip_path.path) {
            self.push_clip_rect(&rect);
            return;
        }
        let inside = self.clips.last().map_or(self.bounds, |clip| clip.bounds);
        self.clips.push(Clip {
            bounds: inside,
            path: Some(Box::new(PathClip {
                rule: fill_rule(clip_path.fill),
                outline: clip_path.path.clone(),
                parent: std::mem::take(self.scene),
                blend: None,
            })),
        });
    }

    // Hayro distinguishes a single rectangular contour from a general path. Two
    // disjoint closed lines can also have four axis-aligned edges but enclose nothing.
    fn push_clip_rect(&mut self, rect: &Rect) {
        // Keep the original backdrop accessible to Multiply and other blends.
        // Vello clip layers isolate these draws, even at fully covered pixels.
        let inside = self.clips.last().map_or(self.bounds, |clip| clip.bounds);
        self.clips.push(Clip {
            bounds: inside.intersect(*rect),
            path: None,
        });
    }

    fn pop_clip(&mut self) {
        if let Some(Clip {
            path: Some(path), ..
        }) = self.clips.pop()
        {
            let PathClip {
                parent,
                blend,
                rule,
                outline,
            } = *path;
            let source = std::mem::replace(self.scene, parent);
            let Some(mode) = blend else {
                return;
            };
            self.record_blend(mode);
            if mode == BlendMode::Normal {
                // Preserve the destination on interior tiles for mixed operations.
                self.scene.push_clip_layer(rule, Affine::IDENTITY, &outline);
            } else {
                // On boundary tiles a plain Vello clip discards the backdrop
                // (vello#1198). Blend the clipped source with the parent there.
                self.scene
                    .push_layer(rule, mix(mode), 1., Affine::IDENTITY, &outline);
            }
            self.scene.append(&source, None);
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
        self.record_blend(blend_mode);
        self.scene.push_layer(
            Fill::NonZero,
            mix(blend_mode),
            opacity,
            Affine::IDENTITY,
            &self.bounds,
        );
        self.groups.push((mask, self.clip_start));
        self.clip_start = self.clips.len();
    }

    fn pop_transparency_group(&mut self) {
        if let Some((mask, start)) = self.groups.pop() {
            if let Some(mask) = mask {
                self.apply_mask(&mask);
            }
            self.clip_start = start;
            self.scene.pop_layer();
        }
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let (fill, stroke_props) = match draw_mode {
            DrawMode::Fill(_) => (true, None),
            DrawMode::Stroke(stroke) => (false, Some(stroke)),
            DrawMode::FillAndStroke(_, stroke) => (true, Some(stroke)),
            DrawMode::Invisible => return,
        };
        // Hayro may deliver the fill and the stroke in separate callbacks. Fit both
        // to the same outline and baseline, independent of which paint was requested.
        let fit = glyph_run.writing_mode() == WritingMode::Horizontal;
        for glyph in glyph_run.glyphs() {
            match &**glyph {
                Glyph::Outline(outline) => {
                    let original = props.transform * glyph.transform();
                    let (outline, transform) = if fit {
                        self.fitted(outline, original)
                    } else {
                        (self.outline(outline), original)
                    };
                    if fill {
                        self.draw(&outline, transform, &props, &Style::Fill(Fill::NonZero));
                    }
                    if let Some(stroke_props) = stroke_props {
                        // The line width is measured in text space, not in the glyph's.
                        let stroke =
                            stroke(stroke_props, props.transform, MIN_TEXT_STROKE, self.scale);
                        let offset = transform.translation() - original.translation();
                        self.draw(
                            &(glyph.transform() * (*outline).clone()),
                            Affine::translate(offset) * props.transform,
                            &props,
                            &Style::Stroke(stroke),
                        );
                    }
                }
                Glyph::Type3(type3) => {
                    type3.interpret(self, props.transform, glyph.transform(), &props.paint);
                }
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

        let mask = props.soft_mask.as_ref();
        let layer = self.push_layer(props.blend_mode, mask.is_some(), area, cut);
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
                                soft_mask: None,
                                blend_mode: BlendMode::Normal,
                            };
                            let start = self.clip_start;
                            self.clip_start = self.clips.len();
                            self.draw(
                                &frame.to_path(0.1),
                                props.transform,
                                &pattern,
                                &Style::Fill(Fill::NonZero),
                            );
                            self.clip_start = start;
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
        if let Some(mask) = mask {
            self.apply_mask(mask);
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

/// Sample color and an optional alpha plane, which can have a different resolution.
fn rgba(image: &ImageData, alpha: Option<&LumaData>, x: u32, y: u32) -> [u8; 4] {
    let at = y as usize * image.width() as usize + x as usize;
    let alpha = alpha.map_or(255, |alpha| {
        let row = u64::from(y) * u64::from(alpha.height) / u64::from(image.height());
        let col = u64::from(x) * u64::from(alpha.width) / u64::from(image.width());
        alpha.data[(row * u64::from(alpha.width) + col) as usize]
    });
    match image {
        ImageData::Rgb(rgb) => {
            let i = 3 * at;
            [rgb.data[i], rgb.data[i + 1], rgb.data[i + 2], alpha]
        }
        ImageData::Luma(luma) => {
            let gray = luma.data[at];
            [gray, gray, gray, alpha]
        }
    }
}

pub(crate) fn stroke(props: &StrokeProps, transform: Affine, min_width: f64, scale: f64) -> Stroke {
    let (x, y) = x_y_advances(&transform);
    let pixels_per_unit = x.length().max(y.length()) * scale;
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

pub(crate) fn color(color: &hayro_interpret::color::AlphaColor) -> Color {
    Color::new(color.components())
}

pub(crate) fn fill_rule(rule: FillRule) -> Fill {
    match rule {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

pub(crate) fn mix(blend_mode: BlendMode) -> Mix {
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
