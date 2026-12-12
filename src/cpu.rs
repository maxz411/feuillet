//! Software rendering without a wgpu adapter.
use crate::{
    Document, Viewport,
    coverage::{Band, Coverage, ROWS, SOLID},
};
use hayro::vello_cpu::{PixmapMut, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro_interpret::util::TransformExt;
use std::ops::{Deref, DerefMut};
use vello::kurbo::Affine;
use vello::peniko::Color;

/// A viewer that draws directly to an RGBA pixel buffer on the CPU.
pub struct CpuViewer {
    view: Viewport,
    coverage: Coverage,
    pixels: Vec<[u8; 4]>,
}

impl Deref for CpuViewer {
    type Target = Viewport;
    fn deref(&self) -> &Viewport {
        &self.view
    }
}
impl DerefMut for CpuViewer {
    fn deref_mut(&mut self) -> &mut Viewport {
        &mut self.view
    }
}

impl CpuViewer {
    pub fn new(document: Document) -> Self {
        Self {
            view: Viewport::new(document),
            coverage: Coverage::default(),
            pixels: Vec::new(),
        }
    }
    pub fn open(&mut self, document: Document) {
        self.coverage = Coverage::default();
        self.view.replace(document);
    }

    /// Returns tightly packed, opaque RGBA8 rows, from the top left.
    pub fn render(&mut self) -> Result<&[u8], crate::RenderError> {
        if !self.view.is_final() {
            #[cfg(target_arch = "wasm32")]
            let was_simple = self.coverage.complex.is_empty();
            self.view.prepare(&mut self.coverage)?;
            let (width, height) = self.view.size;
            self.pixels.resize(width as usize * height as usize, [0; 4]);
            let clear = self.coverage.complex.is_empty();
            #[cfg(not(target_arch = "wasm32"))]
            let dirty = 0..height as usize;
            #[cfg(target_arch = "wasm32")]
            let mut dirty = 0..height as usize;
            #[cfg(target_arch = "wasm32")]
            if clear
                && was_simple
                && let Some(shift) = self.view.row_shift()
            {
                // Move only complete, pixel-aligned rows. The retained bands are
                // anchored to the document, so drawing them again is identical.
                let rows = shift.unsigned_abs() as usize;
                let offset = rows * width as usize;
                let end = self.pixels.len();
                if shift > 0 {
                    self.pixels.copy_within(..end - offset, offset);
                    dirty.end = rows;
                } else {
                    self.pixels.copy_within(offset.., 0);
                    dirty.start = height as usize - rows;
                }
            }
            if !clear {
                let mut ctx = RenderContext::new(width as u16, height as u16);
                let cache = hayro::RenderCache::new();
                for &(i, paper) in &self.coverage.complex {
                    let page = &self.view.document.pdf.pages()[i];
                    ctx.take_current_state();
                    ctx.reset_mask();
                    ctx.set_paint(Color::WHITE);
                    ctx.fill_rect(&paper);
                    let transform = Affine::translate(paper.origin().to_vec2())
                        * Affine::scale(self.view.zoom())
                        * page.initial_transform(true).to_kurbo();
                    hayro::render_into(
                        page,
                        &cache,
                        &Default::default(),
                        &Default::default(),
                        &mut ctx,
                        transform,
                    );
                }
                ctx.flush();
                ctx.render_with(
                    PixmapMut::new(
                        width as u16,
                        height as u16,
                        bytemuck::cast_slice_mut(&mut self.pixels),
                    )
                    .unwrap(),
                    &mut Resources::new(),
                    RasterizerSettings {
                        target_init: TargetInit::Clear(Color::from_rgb8(82, 82, 82)),
                        ..Default::default()
                    },
                );
            }
            #[cfg(not(target_arch = "wasm32"))]
            use rayon::prelude::*;
            #[cfg(not(target_arch = "wasm32"))]
            let chunks = self.pixels.par_chunks_mut(width as usize * ROWS);
            #[cfg(target_arch = "wasm32")]
            let chunks = self.pixels.chunks_mut(width as usize * ROWS);
            let bands = &self.coverage.bands;
            chunks.enumerate().for_each(|(i, pixels)| {
                let first = i * ROWS;
                let start = first.max(dirty.start);
                let end = (first + pixels.len() / width as usize).min(dirty.end);
                if end <= start {
                    return;
                }
                let pixels =
                    &mut pixels[(start - first) * width as usize..(end - first) * width as usize];
                if clear {
                    if self.coverage.white {
                        bytemuck::cast_slice_mut::<_, u8>(pixels).fill(255);
                    } else {
                        pixels.fill([82, 82, 82, 255]);
                    }
                }
                let y = start as i32;
                for band in bands[i..].iter().take(2) {
                    compose(band, pixels, y);
                }
            });
            self.view.finish();
        }
        Ok(bytemuck::cast_slice(&self.pixels))
    }
}

#[inline]
fn blend(pixel: &mut [u8; 4], color: [u8; 4], alpha: u8) {
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        *pixel = [color[0], color[1], color[2], 255];
        return;
    }
    let a = u16::from(alpha);
    for i in 0..3 {
        pixel[i] = ((u16::from(pixel[i]) * (255 - a) + u16::from(color[i]) * a + 127) / 255) as u8;
    }
}

fn compose(data: &Band, pixels: &mut [[u8; 4]], top: i32) {
    let w = data.size.0 as usize;
    let h = (pixels.len() / w) as i32;
    for &[pos, width, offset, rgba] in &data.runs {
        let x = (pos & 65535) as usize;
        let y = (pos >> 16) as i32 + data.top - top;
        if y + 4 <= 0 || y >= h {
            continue;
        }
        let color = rgba.to_le_bytes();
        let width = (width as usize).min(w - x);
        for row in (-y).max(0)..4.min(h - y) {
            let start = (y + row) as usize * w + x;
            let row = row as usize;
            let dst = &mut pixels[start..start + width];
            if offset == SOLID {
                if color[3] == 255 {
                    dst.fill(color);
                } else {
                    for pixel in dst {
                        blend(pixel, color, color[3]);
                    }
                }
            } else {
                let start = offset as usize * 4;
                let samples = &data.storage.alphas[start..start + width * 4];
                let it = dst.iter_mut().zip(samples.as_chunks::<4>().0);
                // Black text on unmarked paper needs no per-channel multiplication.
                // For overprinting and colored backgrounds use the general blend.
                if color == [0, 0, 0, 255] {
                    for (pixel, sample) in it {
                        let a = sample[row];
                        if *pixel == [255; 4] {
                            *pixel = [255 - a, 255 - a, 255 - a, 255];
                        } else {
                            blend(pixel, color, a);
                        }
                    }
                    continue;
                }
                for (pixel, sample) in it {
                    let alpha = ((u16::from(sample[row]) * u16::from(color[3]) + 127) / 255) as u8;
                    blend(pixel, color, alpha);
                }
            }
        }
    }
}
