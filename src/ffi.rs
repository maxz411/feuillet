//! C entry points for native hosts. Handles and buffers must satisfy include/feuillet.h.
use crate::{Document, Snapshot, kurbo::Rect};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::null_mut,
};

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_open(bytes: *const u8, length: usize) -> *mut Document {
    if bytes.is_null() || length > isize::MAX as usize {
        return null_mut();
    }
    catch_unwind(|| {
        // SAFETY: the caller supplies a readable buffer for this call.
        let data = unsafe { std::slice::from_raw_parts(bytes, length) };
        Document::new(data.to_vec())
            .ok()
            .map(Box::new)
            .map(Box::into_raw)
    })
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_close(doc: *mut Document) {
    if !doc.is_null() {
        drop(unsafe { Box::from_raw(doc) });
    }
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_count(doc: Option<&Document>) -> usize {
    doc.map_or(0, Document::page_count)
}

#[repr(C)]
#[derive(Default)]
struct FeuilletSize {
    width: f64,
    height: f64,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_page_size(doc: Option<&Document>, page: usize) -> FeuilletSize {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc.filter(|doc| page < doc.page_count())?;
        let size = doc.page_size(page);
        (size.width.is_finite() && size.height.is_finite() && size.width > 0.0 && size.height > 0.0)
            .then_some(FeuilletSize {
                width: size.width,
                height: size.height,
            })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_snapshot(
    doc: Option<&Document>,
    page: usize,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    edge: u16,
) -> *mut Snapshot {
    catch_unwind(AssertUnwindSafe(|| {
        let doc = doc?;
        if page >= doc.page_count() {
            return None;
        }
        let size = doc.page_size(page);
        let region = Rect::new(
            left * size.width,
            top * size.height,
            right * size.width,
            bottom * size.height,
        );
        doc.snapshot(page, region, edge)
            .map(Box::new)
            .map(Box::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_width(image: Option<&Snapshot>) -> u16 {
    image.map_or(0, |image| image.width)
}
#[unsafe(no_mangle)]
extern "C" fn feuillet_height(image: Option<&Snapshot>) -> u16 {
    image.map_or(0, |image| image.height)
}
#[unsafe(no_mangle)]
extern "C" fn feuillet_rgba(image: Option<&Snapshot>) -> *const u8 {
    image.map_or(std::ptr::null(), |image| image.pixels.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn feuillet_release(image: *mut Snapshot) {
    if !image.is_null() {
        drop(unsafe { Box::from_raw(image) });
    }
}

// The callback borrows each UTF-8 slice only until it returns.
type LineVisitor = extern "C" fn(*mut std::ffi::c_void, *const u8, usize, f64, f64, f64, f64);

#[unsafe(no_mangle)]
extern "C" fn feuillet_text_lines(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<LineVisitor>,
) -> usize {
    feuillet_text_layer(doc, page, context, visit).lines
}

#[repr(C)]
#[derive(Default)]
struct FeuilletTextLayer {
    lines: usize,
    image_fraction: f64,
}

#[unsafe(no_mangle)]
extern "C" fn feuillet_text_layer(
    doc: Option<&Document>,
    page: usize,
    context: *mut std::ffi::c_void,
    visit: Option<LineVisitor>,
) -> FeuilletTextLayer {
    catch_unwind(AssertUnwindSafe(|| {
        let visit = visit?;
        let doc = doc.filter(|doc| page < doc.page_count())?;
        let size = doc.page_size(page);
        if !size.is_finite() || size.width <= 0. || size.height <= 0. {
            return None;
        }
        let layer = doc.text_layer(page);
        for line in &layer.lines {
            let b = line.bounds;
            visit(
                context,
                line.text.as_ptr(),
                line.text.len(),
                b.x0 / size.width,
                b.y0 / size.height,
                b.x1 / size.width,
                b.y1 / size.height,
            );
        }
        Some(FeuilletTextLayer {
            lines: layer.lines.len(),
            image_fraction: layer.image_fraction,
        })
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}
