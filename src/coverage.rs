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

// The host may be waiting for the interpreter from every thread of its
// own Rayon pool. Never schedule the interpreter's work back onto that pool.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) static POOL: std::sync::LazyLock<Option<rayon::ThreadPool>> =
    std::sync::LazyLock::new(|| {
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(16);
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|i| format!("feuillet-{i}"))
            .build()
            .ok()
    });

#[derive(Default)]
pub(crate) struct Coverage {
    pub size: (u32, u32),
    pub complex: Vec<(usize, Rect, bool)>,
    pub bands: Vec<Band>,
    previous: Option<(u32, f64, f64, Option<usize>)>,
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
        // When paper is the clear color, a simple page paints the gap itself.
        // A complex page leaves those bands empty for the full renderer.
        let paper = match request.visible.as_slice() {
            [(i, sheet)] if sheet.intersect(viewport).area() > viewport.area() / 2. => Some(*i),
            _ => None,
        };
        self.white = paper.is_some();
        let key = (w, request.zoom, request.origin.x, paper);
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
    mask: Vec<f32>,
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
            mask: Vec::new(),
            size: (1, 1),
            runs: Vec::new(),
            storage: StripStorage::default(),
        }
    }
}

fn run_samples<'a>(alpha: &'a mut Vec<u8>, offset: &mut u32, width: u32) -> &'a mut [u8] {
    let len = width as usize * 4;
    if *offset == SOLID {
        *offset = (alpha.len() / 4) as u32;
        alpha.resize(alpha.len() + len, 255);
    }
    &mut alpha[*offset as usize * 4..][..len]
}

fn mask_sample(sample: &mut u8, coverage: &mut f32, opacity: f32) {
    if *coverage == 1. || *sample == 0 {
        return;
    }
    let a = f32::from(*sample) / 255. * opacity;
    *sample = (f32::from(*sample) * *coverage).round() as u8;
    *coverage *= (1. - a) / (1. - a * *coverage);
}

impl Band {
    pub fn reset(&mut self, w: u32, h: u32) {
        self.size = (w, h);
        self.runs.clear();
        self.storage.clear();
        self.generator.reset(w as u16, h as u16);
    }
    // Clip the composited group once. Walk the draws from front to back,
    // folding the clip into source-over weights. With remaining coverage m
    // and source alpha a, this draw contributes ma. The layers behind it
    // must contribute m(1-a) after attenuation by (1-ma).
    fn clip(&mut self, start: usize, shape: &Draw<'_>, parent: Rect, shift: Affine, local: Affine) {
        if self.runs.len() == start {
            return;
        }
        if let Draw::Rect(r) = shape {
            if r.contains_rect(parent) {
                return;
            }
            if r.intersect(parent).is_zero_area() {
                self.runs.truncate(start);
                return;
            }
            self.clip_rect(
                start,
                shift.transform_rect_bbox(r.intersect(parent)),
                shift.transform_rect_bbox(parent),
            );
        } else if let Draw::Clip(path, rule) = shape {
            self.clips.reset();
            self.clips
                .push_clip_path(*path, &mut self.generator, *rule, local, None);
            self.clip_path(start);
        }
        let mut i = start;
        for j in start..self.runs.len() {
            if self.runs[j][1] != 0 {
                self.runs[i] = self.runs[j];
                i += 1;
            }
        }
        self.runs.truncate(i);
    }

    // Rectangular form bounds are common in charts. Crop a run by adjusting
    // its position and length. Only the four edges need a coverage history.
    fn clip_rect(&mut self, start: usize, r: Rect, parent: Rect) {
        let (w, h) = self.size;
        self.mask.clear();
        self.mask.resize((2 * (w + h)) as usize, -1.);
        let left = r.x0.floor() as u32;
        let right = r.x1.ceil() as u32;
        for [pos, width, offset, color] in self.runs[start..].iter_mut().rev() {
            let x = *pos & 65535;
            let y = *pos >> 16;
            let x0 = x.max(left);
            let x1 = (x + *width).min(right);
            if x0 >= x1 || y + 4 <= r.y0 as u32 || f64::from(y) >= r.y1 {
                *width = 0;
                continue;
            }
            *pos += x0 - x;
            *width = x1 - x0;
            *offset = offset.saturating_add(x0 - x);
            if f64::from(x0) >= r.x0
                && f64::from(x1) <= r.x1
                && f64::from(y) >= r.y0
                && f64::from(y + 4) <= r.y1
            {
                continue;
            }
            let samples = run_samples(&mut self.storage.alphas, offset, *width);
            let opacity = (*color >> 24) as f32 / 255.;
            for (x, column) in (x0..x1).zip(samples.as_chunks_mut::<4>().0) {
                let dx = (r.x1.min(f64::from(x + 1)) - r.x0.max(f64::from(x))).max(0.);
                for (y, sample) in (y..y + 4).zip(column) {
                    let dy = (r.y1.min(f64::from(y + 1)) - r.y0.max(f64::from(y))).max(0.);
                    if dy == 0. {
                        *sample = 0;
                        continue;
                    }
                    let slot = if dx < 1. {
                        2 * y + u32::from(x != left)
                    } else if dy < 1. {
                        2 * h + 2 * x + u32::from(y != r.y0 as u32)
                    } else {
                        continue;
                    };
                    let m = &mut self.mask[slot as usize];
                    if *m < 0. {
                        // The parent will apply its share at its own pop.
                        // Account for shared fractional edges exactly once.
                        let pixel = Rect::new(x.into(), y.into(), (x + 1).into(), (y + 1).into());
                        let available = parent.intersect(pixel).area();
                        *m = (dx * dy / available).min(1.) as f32;
                    }
                    mask_sample(sample, m, opacity);
                }
            }
        }
    }

    fn clip_path(&mut self, start: usize) {
        let clip = self.clips.get().unwrap().path;
        if clip.strips.is_empty() {
            self.runs.truncate(start);
            return;
        }
        let (w, h) = self.size;
        let stride = w.next_multiple_of(4) as usize;
        let mask = &mut self.mask;
        mask.clear();
        mask.resize(stride * h as usize, 0.);
        let pos = |x: u16, y: u16| y as usize * stride + x as usize * 4;
        visit_strip_fill_segments(
            clip.strips,
            RectU16::new(0, 0, w.div_ceil(4) as u16, h.div_ceil(4) as u16),
            mask,
            |mask, s| {
                let dst = &mut mask[pos(s.x0(), s.y())..pos(s.x1(), s.y())];
                let alpha = &clip.alphas[s.alpha_idx as usize..][..dst.len()];
                for (v, &a) in dst.iter_mut().zip(alpha) {
                    *v = f32::from(a) / 255.;
                }
            },
            |mask, s| mask[pos(s.x0(), s.y())..pos(s.x1(), s.y())].fill(1.),
        );
        let alpha = &mut self.storage.alphas;
        for [xy, width, offset, color] in self.runs[start..].iter_mut().rev() {
            let at = pos(*xy as u16, (*xy >> 16) as u16);
            let m = &mut mask[at..at + *width as usize * 4];
            if m.iter().all(|&x| x == 1.) {
                continue;
            }
            if m.iter().all(|&x| x == 0.) {
                *width = 0;
                continue;
            }
            let opacity = (*color >> 24) as f32 / 255.;
            for (sample, coverage) in run_samples(alpha, offset, *width).iter_mut().zip(m) {
                mask_sample(sample, coverage, opacity);
            }
        }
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
        let draw_band = |band: &mut Band| {
            if !needs_drawing(band) {
                return;
            }
            let y = f64::from(band.top);
            let bottom = y + f64::from(band.size.1);

            let shift = Affine::translate((0., -y));
            let local = shift * onto;
            let sheet = shift.transform_rect_bbox(paper);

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
            let first = band.runs.len();
            let mut clips = Vec::new();
            let band_bounds = Rect::new(0., y, w.into(), bottom);
            let mut outer = band_bounds.intersect(paper);
            let mut crosses_sheet = false;
            for draw in &draws {
                match *draw {
                    Draw::Clip(..) | Draw::Rect(_) => {
                        clips.push((band.runs.len(), draw, outer));
                        if let Draw::Rect(rect) = *draw {
                            outer = outer.intersect(rect);
                        }
                    }
                    Draw::Pop => {
                        if let Some((start, shape, parent)) = clips.pop() {
                            outer = parent;
                            band.clip(start, shape, parent, shift, local);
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
                        crosses_sheet |= !paper.contains_rect(bounds);
                        band.generator.generate_filled_path(
                            path,
                            Fill::NonZero,
                            shift * transform,
                            None,
                            &mut band.storage,
                            None,
                        );
                        band.emit(color);
                    }
                    Draw::Path(p, bounds) => {
                        if bounds.y1 <= y || bounds.y0 >= bottom {
                            continue;
                        }
                        crosses_sheet |= !paper.contains_rect(bounds);
                        let transform = local * p.transform;
                        if let DrawMode::Fill(rule) | DrawMode::FillAndStroke(rule, _) = &p.mode {
                            band.generator.generate_filled_path(
                                &p.path,
                                device::fill_rule(*rule),
                                transform,
                                None,
                                &mut band.storage,
                                None,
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
                                None,
                            );
                            band.emit(p.color);
                        }
                    }
                }
            }
            for (start, shape, parent) in clips.into_iter().rev() {
                band.clip(start, shape, parent, shift, local);
            }
            if crosses_sheet && !sheet.contains_rect(Rect::new(0., 0., w.into(), ROWS as f64)) {
                band.clip(first, &Draw::Rect(paper), band_bounds, shift, local);
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = POOL.as_ref() {
            pool.install(|| out.bands.par_iter_mut().for_each(draw_band));
            return;
        }
        out.bands.iter_mut().for_each(draw_band);
    }
}
