# feuillet

A PDF viewer that draws with wgpu, made to be embedded in other apps.

Pages are interpreted by [hayro](https://github.com/LaurenzV/hayro) and drawn as vector scenes by [vello](https://github.com/linebender/vello) 0.12 on wgpu 30. Text and line art stay sharp at any zoom, and zooming does not re-read the PDF.

The host app owns the wgpu device and the window. feuillet lays the pages out in a scrolling column, draws the part in view into a texture, and hands that texture back. Input, the swapchain and everything around the page are the host's.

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
    // An Rgba8Unorm texture the size of the viewport: sample it or copy from it.
    let _ = texture;
    Ok(())
}
```

`Viewer` also has `go_to(page)`, `page()` (the page at the middle of the viewport), `open(document)` and `document()`. Zoom is in pixels per point, so on a high-density display multiply by the window's scale factor.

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
- The whole file is held in memory, and a page is interpreted inside `render` on the calling thread the first time it comes into view, so a heavy page delays that frame.
- vello's wgpu renderer needs compute shaders. On the web that means WebGPU; WebGL2 will not work.
- The library builds for `wasm32-unknown-unknown` and CI checks that, but there are no JavaScript bindings and it has not been run in a browser.
- The layout is one column of pages, centered, on a fixed gray background with a fixed gap. There is no facing-pages or one-page-at-a-time mode. Zoom is clamped to 0.05 through 64 pixels per point.
- Images and mesh or function shadings are rasterized, at most 4096 pixels a side, and are redone only once the zoom has changed by a factor of two, so they can look soft in between.
- Some of the PDF transparency model is left out: transfer functions of soft masks are not applied, and the isolated and knockout flags of transparency groups are ignored.
- A tiling pattern that would need more than 20,000 copies of its cell is not painted.
- `page_size` and `page_scene` panic on a page index past the end.

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
