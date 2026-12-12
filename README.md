# feuillet

A PDF viewer that draws with wgpu, made to be embedded in other apps.

Pages are interpreted by [hayro](https://github.com/LaurenzV/hayro) and drawn as vector scenes by [vello](https://github.com/linebender/vello) 0.12 on wgpu 30. Every pixel shown was drawn for the place and zoom it is shown at: nothing is ever scaled or resampled, so text and line art are sharp while scrolling and while zooming.

The host app owns the wgpu device and the window. feuillet lays the pages out in a scrolling column, keeps a picture of the part in view in a texture, and hands that texture back. Scrolling moves the picture and draws only the band that comes into view, a zoom draws the viewport again, and a frame in which nothing changes draws nothing. Pages are read on a thread of their own. Input, the swapchain and everything around the page are the host's.

## Usage

```toml
[dependencies]
feuillet = { git = "https://github.com/maxz411/feuillet" }
```

feuillet re-exports the `wgpu`, `kurbo` and `vello` it was built with. It does not turn on any wgpu backend, so the host also depends on `wgpu` 30 with the backends it wants.

```rust
use feuillet::kurbo::{Point, Vec2};
use feuillet::{Document, Viewer, wgpu};

fn open(device: &wgpu::Device, bytes: Vec<u8>) -> Result<Viewer, Box<dyn std::error::Error>> {
    let mut viewer = Viewer::new(device, Document::new(bytes)?)?;
    viewer.resize(1280, 800); // the viewport, in pixels
    viewer.fit_width();
    Ok(viewer)
}

fn frame(viewer: &mut Viewer, device: &wgpu::Device, queue: &wgpu::Queue) -> Result<(), feuillet::vello::Error> {
    viewer.scroll_by(Vec2::new(0.0, 60.0)); // pixels
    viewer.zoom_to(viewer.zoom() * 1.25, Point::new(640.0, 400.0)); // keeps that pixel still
    let texture = viewer.render(device, queue)?;
    // An Rgba8Unorm texture the size of the viewport: sample it or copy from it. It is one
    // of two textures, so do not keep a view or a bind group of it from frame to frame.
    let _ = texture;
    if !viewer.is_final() {
        // A page is still being read: draw another frame, even with no input.
    }
    Ok(())
}
```

`Viewer` also has `go_to(page)`, `page()` (the page at the middle of the viewport), `page_count()` and `open(document)`. Zoom is in pixels per point, so on a high-density display multiply by the window's scale factor.

`render` never waits for a page. One that has not been read yet is blank paper, and during a zoom pages are drawn from what was read for an earlier zoom, with text not yet fitted to the new pixels; `is_final()` tells when the picture is the final one. The pages before and after those in view are read ahead of time.

On a machine with two GPUs, ask wgpu for `PowerPreference::HighPerformance` when requesting the adapter, as the examples do: the default takes whichever adapter comes first. At 3840x2160, drawing the whole viewport takes about 2 ms on a GeForce RTX 4090 and 6 to 9 ms on the integrated Radeon next to it; scrolling takes 1 to 1.5 ms and 4 to 5 ms.

To draw pages yourself, skip `Viewer`: `Document::page_scene(page, scale)` returns a `vello::Scene` of one page, measured in points, and `Document::page_size(page)` gives its size.

## Examples

Open a PDF in a winit window. Scroll with the wheel, the arrow keys, Page Up, Page Down, Home and End; zoom with Ctrl and the wheel or with + and -; 0 fits the page to the window's width.

```
cargo run --release --example view -- paper.pdf
```

Render one page to a PNG without a window. The page defaults to 1 and the scale to 2 pixels per point.

```
cargo run --release --example png -- paper.pdf page.png [page] [pixels per point]
```

## Limitations

- It only draws. There is no text selection, search, link following, outline or form filling, and no way to give a password.
- The whole file is held in memory.
- Scrolling by most of a viewport in one frame and every frame of a zoom draw the whole viewport, which is as fast as vello is on the GPU: an integrated GPU at 3840x2160 takes about a 120 Hz frame for it, and sometimes a little more.
- A page that is jumped to is blank until it has been read, a few milliseconds for a page of text.
- On `wasm32` there are no threads: a page is read inside `render`, one a frame.
- vello's wgpu renderer needs compute shaders. On the web that means WebGPU; WebGL2 will not work.
- The library builds for `wasm32-unknown-unknown` and CI checks that, but there are no JavaScript bindings and it has not been run in a browser.
- The layout is one column of pages, centered, on a fixed gray background with a fixed gap. There is no facing-pages or one-page-at-a-time mode. Zoom is clamped to 0.05 through 64 pixels per point.
- Images and mesh or function shadings are rasterized, at most 4096 pixels a side, for the next power of two above the zoom, and vello samples them from there.
- What a rectangular clip path or the page's edge cuts is cut one drawing at a time, so where two drawings overlap on a cut edge that falls between pixels, the lower one shows through slightly in that row of pixels.
- Some of the PDF transparency model is left out: transfer functions of soft masks are not applied, and the isolated and knockout flags of transparency groups are ignored.
- A tiling pattern that would need more than 20,000 copies of its cell is not painted.
- `page_size` and `page_scene` panic on a page index past the end.

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
