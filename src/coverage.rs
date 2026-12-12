//! Sparse analytic coverage. Each instance is a horizontal run four pixels high.
//! Vello stores four vertical samples in one word per column. Interior runs
//! need no samples. CPU and GPU consume the same runs in PDF paint order.
use crate::build::{Op, Page};
use crate::device::{self, HINTED_SIZES, MIN_PATH_STROKE, UNITS_PER_EM};
use hayro_interpret::{DrawMode, font::HintingCache};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use std::collections::HashMap;
use vello::kurbo::{Affine, BezPath, Rect, Shape};
use vello::peniko::{Color, Fill};
use vello_common::{
    clip::ClipContext,
    fearless_simd::Level,
    geometry::RectU16,
    strip::visit_strip_fill_segments,
    strip_generator::{StripGenerator, StripStorage},
};

pub(crate) const SOLID: u32 = u32::MAX;

pub(crate) const ROWS: usize = 128;

#[derive(Default)]
pub(crate) struct Coverage {
    pub size: (u32, u32),
    pub complex: Vec<(usize, Rect)>,
    pub bands: Vec<Band>,
    previous: Option<(u32, f64, f64, bool)>,
    pub white: bool,
}

impl Coverage {
    // Anchor every band to the document. The very same floating-point coordinates
    // go into the rasterizer whether the view was reached by panning or a jump.
    pub fn reset(&mut self, request: &crate::build::Request) {
        let (w, h) = request.size;
        self.size = (w, h);
        self.complex.clear();
        let viewport = Rect::new(0., 0., w.into(), h.into());
        self.white = matches!(request.visible.as_slice(),[(_,sheet)] if sheet.intersect(viewport).area()>viewport.area()/2.);
        let key = (w, request.zoom, request.origin.x, self.white);
        let reusable = self.previous.replace(key) == Some(key);
        let mut old = std::mem::take(&mut self.bands);
        let first = (-request.origin.y / ROWS as f64).floor() * ROWS as f64;
        let offset = (first + request.origin.y) as i32;
        for i in 0..(h as usize + offset.unsigned_abs() as usize).div_ceil(ROWS) {
            let at = first + (i * ROWS) as f64;
            let top = offset + (i * ROWS) as i32;
            let found = old
                .iter()
                .position(|b| reusable && b.complete && b.at == at);
            let mut band = if let Some(i) = found {
                old.swap_remove(i)
            } else {
                Band::default()
            };
            band.at = at;
            band.top = top;
            band.cached = found.is_some();
            band.complete = top >= 0 && top + ROWS as i32 <= h as i32;
            self.bands.push(band);
        }
        for band in &mut self.bands {
            if !band.cached {
                if let Some(mut spare) = old.pop() {
                    spare.at = band.at;
                    spare.top = band.top;
                    spare.complete = band.complete;
                    spare.cached = false;
                    *band = spare;
                }
                band.reset(w, ROWS as u32);
            }
        }
    }
}

pub(crate) struct Band {
    pub top: i32,
    at: f64,
    cached: bool,
    complete: bool,
    pub size: (u32, u32),
    pub runs: Vec<[u32; 4]>,
    pub storage: StripStorage,
    generator: StripGenerator,
    clips: ClipContext,
}

impl Default for Band {
    fn default() -> Self {
        Self {
            top: 0,
            at: 0.,
            cached: false,
            complete: false,
            generator: StripGenerator::new(1, 1, Level::new()),
            clips: ClipContext::new(),
            size: (1, 1),
            runs: Vec::new(),
            storage: StripStorage::default(),
        }
    }
}

impl Band {
    pub fn reset(&mut self, w: u32, h: u32) {
        self.size = (w, h);
        self.runs.clear();
        self.storage.clear();
        self.generator.reset(w as u16, h as u16);
    }
    fn emit(&mut self, color: Color) {
        let rgba = u32::from_le_bytes(color.to_rgba8().to_u8_array());
        let (w, h) = self.size;
        let bounds = RectU16::new(0, 0, w.div_ceil(4) as u16, h.div_ceil(4) as u16);
        visit_strip_fill_segments(
            &self.storage.strips,
            bounds,
            &mut self.runs,
            |runs, s| {
                runs.push([
                    u32::from(s.x0()) | (u32::from(s.y()) << 16),
                    u32::from(s.x1() - s.x0()),
                    s.alpha_idx / 4,
                    rgba,
                ])
            },
            |runs, s| {
                runs.push([
                    u32::from(s.x0()) | (u32::from(s.y()) << 16),
                    u32::from(s.x1() - s.x0()),
                    SOLID,
                    rgba,
                ])
            },
        );
    }
}

struct Outline {
    path: BezPath,
    snap: bool,
    bounds: Rect,
}

#[derive(Default)]
pub(crate) struct Rasterizer {
    zoom: f64,
    fitted: HashMap<(usize, u32), Outline>,
}

enum Draw<'a> {
    Glyph {
        path: &'a BezPath,
        transform: Affine,
        color: Color,
        bounds: Rect,
    },
    Path(&'a crate::build::Path, Rect),
    Clip(&'a BezPath, Fill),
    Rect(Rect),
    Pop,
}

fn key(index: usize, horizontal: bool, transform: Affine, zoom: f64) -> (usize, u32) {
    let [_, b, _, d, _, _] = transform.as_coeffs();
    let size = d.abs() * UNITS_PER_EM * zoom;
    let ppem = if horizontal && b == 0. && HINTED_SIZES.contains(&size) {
        size as f32
    } else {
        0.
    };
    (index, ppem.to_bits())
}

impl Rasterizer {
    pub fn fit(&mut self, page: &Page, zoom: f64) {
        if zoom == self.zoom {
            return;
        }
        self.zoom = zoom;
        self.fitted.clear();
        let hints = HintingCache::new();
        for op in &page.ops {
            if let Op::Glyph {
                index,
                transform,
                horizontal,
                ..
            } = op
            {
                let k = key(*index, *horizontal, *transform, zoom);
                self.fitted.entry(k).or_insert_with(|| {
                    let glyph = &page.glyphs[*index];
                    let ppem = f32::from_bits(k.1);
                    let hinted = if ppem > 0. {
                        glyph.hinted_outline(ppem, &hints)
                    } else {
                        None
                    };
                    let snap = hinted.is_some();
                    let path = hinted.unwrap_or_else(|| glyph.outline());
                    let bounds = path.bounding_box();
                    Outline { path, bounds, snap }
                });
            }
        }
    }

    pub fn page(&mut self, out: &mut Coverage, page: &Page, paper: Rect, zoom: f64) {
        let (w, h) = out.size;
        let viewport = Rect::new(0., -(ROWS as f64), w.into(), f64::from(h) + ROWS as f64);
        let onto = Affine::translate(paper.origin().to_vec2()) * Affine::scale(zoom);
        let white = out.white;
        let needs_drawing = |band: &Band| {
            !band.cached
                && (white
                    || (paper.y1 > f64::from(band.top)
                        && paper.y0 < f64::from(band.top) + ROWS as f64))
        };
        if !out.bands.iter().any(needs_drawing) {
            return;
        }
        self.fit(page, zoom);
        let mut draws = Vec::with_capacity(page.ops.len());
        for op in &page.ops {
            draws.push(match op {
                Op::Glyph {
                    index,
                    transform,
                    color,
                    horizontal,
                } => {
                    let outline = &self.fitted[&key(*index, *horizontal, *transform, zoom)];
                    let [a, b, c, d, e, f] = (onto * *transform).as_coeffs();
                    let baseline = if outline.snap {
                        (transform.as_coeffs()[5] * zoom).round() + paper.y0
                    } else {
                        f
                    };
                    let transform = Affine::new([a, b, c, d, e, baseline]);
                    let bounds = transform.transform_rect_bbox(outline.bounds);
                    if bounds.intersect(viewport).is_zero_area() {
                        continue;
                    }
                    Draw::Glyph {
                        path: &outline.path,
                        transform,
                        color: *color,
                        bounds,
                    }
                }
                Op::Path(p) => {
                    let transform = onto * p.transform;
                    let mut bounds = transform.transform_rect_bbox(p.path.bounding_box());
                    if let DrawMode::Stroke(s) | DrawMode::FillAndStroke(_, s) = &p.mode {
                        let pen = device::stroke(s, p.transform, MIN_PATH_STROKE, zoom);
                        let reach = pen.width
                            * pen.miter_limit.max(2.)
                            * transform.as_coeffs()[..4]
                                .iter()
                                .map(|f| f.abs())
                                .sum::<f64>();
                        bounds = bounds.inflate(reach, reach);
                    }
                    if bounds.intersect(viewport).is_zero_area() {
                        continue;
                    }
                    Draw::Path(p, bounds)
                }
                Op::Clip(p, f) => Draw::Clip(p, *f),
                Op::Rect(r) => Draw::Rect(onto.transform_rect_bbox(*r)),
                Op::Pop => Draw::Pop,
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        let bands = out.bands.par_iter_mut();
        #[cfg(target_arch = "wasm32")]
        let bands = out.bands.iter_mut();
        bands.for_each(|band| {
            if !needs_drawing(band) {
                return;
            }
            let y = f64::from(band.top);
            let bottom = y + f64::from(band.size.1);

            let shift = Affine::translate((0., -y));
            let local = shift * onto;
            let sheet = shift.transform_rect_bbox(paper);
            band.clips.reset();
            if white {
                // Clear to paper white and shade just the exposed margins.
                let rect = Rect::new(0., 0., f64::from(w), ROWS as f64);
                if !sheet.contains_rect(rect) {
                    let cutout = rect.path_elements(0.).chain(sheet.path_elements(0.));
                    band.generator.generate_filled_path(
                        cutout,
                        Fill::EvenOdd,
                        Affine::IDENTITY,
                        None,
                        &mut band.storage,
                        None,
                    );
                    band.emit(Color::from_rgb8(82, 82, 82));
                }
            } else {
                band.generator
                    .generate_filled_rect_fast(&sheet, &mut band.storage, None);
                band.emit(Color::WHITE);
            }
            band.clips.push_clip_rect(&sheet, &mut band.generator);
            let mut depth = 0;
            for draw in &draws {
                match *draw {
                    Draw::Clip(path, rule) => {
                        band.clips
                            .push_clip_path(path, &mut band.generator, rule, local, None);
                        depth += 1;
                    }
                    Draw::Rect(rect) => {
                        band.clips
                            .push_clip_rect(&shift.transform_rect_bbox(rect), &mut band.generator);
                        depth += 1;
                    }
                    Draw::Pop => {
                        if depth > 0 {
                            band.clips.pop_clip();
                            depth -= 1;
                        }
                    }
                    Draw::Glyph {
                        path,
                        transform,
                        color,
                        bounds,
                    } => {
                        if bounds.y1 <= y || bounds.y0 >= bottom {
                            continue;
                        }
                        let clip = if depth == 0 && paper.contains_rect(bounds) {
                            None
                        } else {
                            band.clips.get().map(|c| c.path)
                        };
                        band.generator.generate_filled_path(
                            path,
                            Fill::NonZero,
                            shift * transform,
                            None,
                            &mut band.storage,
                            clip,
                        );
                        band.emit(color);
                    }
                    Draw::Path(p, bounds) => {
                        if bounds.y1 <= y || bounds.y0 >= bottom {
                            continue;
                        }
                        let transform = local * p.transform;
                        if let DrawMode::Fill(rule) | DrawMode::FillAndStroke(rule, _) = &p.mode {
                            band.generator.generate_filled_path(
                                &p.path,
                                device::fill_rule(*rule),
                                transform,
                                None,
                                &mut band.storage,
                                band.clips.get().map(|c| c.path),
                            );
                            band.emit(p.color);
                        }
                        if let DrawMode::Stroke(s) | DrawMode::FillAndStroke(_, s) = &p.mode {
                            let stroke = device::stroke(s, p.transform, MIN_PATH_STROKE, zoom);
                            band.generator.generate_stroked_path(
                                &p.path,
                                &stroke,
                                transform,
                                None,
                                &mut band.storage,
                                band.clips.get().map(|c| c.path),
                            );
                            band.emit(p.color);
                        }
                    }
                }
            }
        });
    }
}
