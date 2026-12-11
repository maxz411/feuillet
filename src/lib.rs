//! A PDF viewer that draws with wgpu, made to be embedded in other apps.
//!
//! Pages are interpreted by [hayro](https://github.com/LaurenzV/hayro) and drawn as vector
//! scenes by [vello](https://github.com/linebender/vello), so text and line art stay sharp at
//! any zoom. Text is hinted and set on whole pixel rows for the zoom it is shown at; a page
//! is read again for that only once a zoom has come to rest.
//!
//! The host owns the wgpu device. A [`Viewer`] lays the pages of a [`Document`] out in a
//! scrolling column, and [`Viewer::render`] returns a texture the host shows however it likes:
//!
//! ```no_run
//! # fn show(device: &feuillet::wgpu::Device, queue: &feuillet::wgpu::Queue, bytes: Vec<u8>)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! let mut viewer = feuillet::Viewer::new(device, feuillet::Document::new(bytes)?)?;
//! viewer.resize(1280, 800);
//! viewer.fit_width();
//! let frame = viewer.render(device, queue)?;
//! # Ok(()) }
//! ```

mod device;
mod document;
mod viewer;

pub use document::Document;
pub use hayro_interpret::hayro_syntax::LoadPdfError;
pub use vello;
pub use vello::{kurbo, wgpu};
pub use viewer::Viewer;
