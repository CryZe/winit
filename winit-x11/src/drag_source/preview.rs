//! A click-through override-redirect window for the drag image. Retaining a
//! background pixmap lets the X server repaint it without waking the application.

use std::sync::Arc;

use winit_core::event_loop::DragIcon;
use winit_core::icon::RgbaIcon;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{self as x, ConnectionExt as _};
use x11rb::wrapper::ConnectionExt as _;

use crate::atoms;
use crate::event_loop::X11Error;
use crate::xdisplay::XConnection;

#[derive(Debug)]
pub(super) struct Preview {
    conn: Arc<XConnection>,
    window: x::Window,
    dx: i32,
    dy: i32,
}

impl Preview {
    pub(super) fn new(
        conn: Arc<XConnection>,
        icon: DragIcon,
        x: i16,
        y: i16,
    ) -> Result<Self, X11Error> {
        let image = icon
            .icon
            .cast_ref::<RgbaIcon>()
            .ok_or(X11Error::UnexpectedNull("Expected an RGBA drag icon"))?;
        let width = u16::try_from(image.width())
            .map_err(|_| X11Error::UnexpectedNull("XDND image too wide"))?;
        let height = u16::try_from(image.height())
            .map_err(|_| X11Error::UnexpectedNull("XDND image too tall"))?;
        if width == 0 || height == 0 {
            return Err(X11Error::UnexpectedNull("Empty XDND image"));
        }
        let xcb = conn.xcb_connection();
        let screen = conn.default_root();
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| &d.visuals)
            .find(|v| {
                v.class == x::VisualClass::TRUE_COLOR
                    && v.red_mask == 0xff0000
                    && v.green_mask == 0xff00
                    && v.blue_mask == 0xff
            })
            .ok_or(X11Error::NoArgb32Format)?;
        let pixmap = x::PixmapWrapper::create_pixmap(xcb, 32, screen.root, width, height)?;
        let gc = x::GcontextWrapper::create_gc(xcb, pixmap.pixmap(), &Default::default())?;
        // XRender consumes premultiplied ARGB in server byte order.
        let mut pixels = Vec::with_capacity(image.buffer().len());
        for rgba in image.buffer().chunks_exact(4) {
            let (r, g, b, a) = (rgba[0], rgba[1], rgba[2], rgba[3]);
            let premul = |v: u8| (u32::from(v) * u32::from(a) + 127) / 255;
            let mut pixel = (u32::from(a) << 24) | (premul(r) << 16) | (premul(g) << 8) | premul(b);
            if conn.needs_endian_swap() {
                pixel = pixel.swap_bytes();
            }
            pixels.extend_from_slice(&pixel.to_ne_bytes());
        }
        let stride = usize::from(width) * 4;
        let rows = (xcb.maximum_request_bytes().saturating_sub(32) / stride).max(1);
        for (i, data) in pixels.chunks(rows * stride).enumerate() {
            xcb.put_image(
                x::ImageFormat::Z_PIXMAP,
                pixmap.pixmap(),
                gc.gcontext(),
                width,
                (data.len() / stride) as u16,
                0,
                (i * rows) as i16,
                0,
                32,
                data,
            )?
            .check()?;
        }
        let cmap = x::ColormapWrapper::create_colormap(
            xcb,
            x::ColormapAlloc::NONE,
            screen.root,
            visual.visual_id,
        )?;
        let window = xcb.generate_id()?;
        let attrs = x::CreateWindowAux::new()
            .override_redirect(1)
            .background_pixmap(pixmap.pixmap())
            .border_pixel(0)
            .colormap(cmap.colormap());
        xcb.create_window(
            32,
            window,
            screen.root,
            x,
            y,
            width,
            height,
            0,
            x::WindowClass::INPUT_OUTPUT,
            visual.visual_id,
            &attrs,
        )?
        .check()?;
        let preview = Self { conn: conn.clone(), window, dx: icon.offset_x, dy: icon.offset_y };
        xcb.shape_rectangles(SO::SET, SK::INPUT, x::ClipOrdering::UNSORTED, window, 0, 0, &[])?
            .check()?;
        let atoms = conn.atoms();
        xcb.change_property32(
            x::PropMode::REPLACE,
            window,
            atoms[atoms::_NET_WM_WINDOW_TYPE],
            x::AtomEnum::ATOM,
            &[atoms[atoms::_NET_WM_WINDOW_TYPE_DND]],
        )?
        .check()?;
        preview.position(x, y)?;
        xcb.map_window(window)?.check()?;
        Ok(preview)
    }

    pub(super) fn position(&self, x: i16, y: i16) -> Result<(), X11Error> {
        self.conn
            .xcb_connection()
            .configure_window(
                self.window,
                &x::ConfigureWindowAux::new().x(i32::from(x) + self.dx).y(i32::from(y) + self.dy),
            )?
            .ignore_error();
        Ok(())
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Ok(cookie) = self.conn.xcb_connection().destroy_window(self.window) {
            cookie.ignore_error();
        }
    }
}
