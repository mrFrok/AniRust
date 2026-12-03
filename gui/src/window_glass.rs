// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking the compositor to blur what shows through a see-through window.
//!
//! The window itself needs no help: Slint's OpenGL surface is created with an
//! alpha channel wherever the driver offers one, so a clear window background
//! really is clear and each pixel of the interface keeps its own alpha. What a
//! client cannot do is blur what is *behind* the window — that picture belongs
//! to the compositor. KWin exposes a protocol to ask for exactly that, and it
//! is asked for here when the person chose the blur.
//!
//! X11 has no equivalent request; the theme simply stays sharp there. On
//! Windows and macOS nothing is needed or possible either, so this module is
//! only compiled on Linux.

use std::sync::Arc;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use slint::winit_030::winit::window::Window;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::{
    Connection, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_surface::WlSurface},
};
use wayland_protocols_plasma::blur::client::{
    org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
};

pub struct Glass {
    connection: Connection,
    surface: WlSurface,
    queue: QueueHandle<WaylandEvents>,
    /// Present only on a compositor that offers the KDE blur protocol.
    manager: Option<OrgKdeKwinBlurManager>,
    /// The effect currently attached, if blur is on.
    effect: Option<OrgKdeKwinBlur>,
    // Drop the guest connection and its proxies before releasing the native handles.
    _window: Arc<Window>,
}

struct WaylandEvents;
impl wayland_client::Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandEvents {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(WaylandEvents: ignore OrgKdeKwinBlurManager);
delegate_noop!(WaylandEvents: ignore OrgKdeKwinBlur);

impl Glass {
    /// Hooks the window's surface, if it is a Wayland one.
    pub fn new(window: Arc<Window>) -> Option<Self> {
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit supplies the libwayland handles on this thread. The window
        // keeps both live until after the guest connection and its proxies drop.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast()) }
                .ok()?;
        let connection = Connection::from_backend(backend);
        let surface = WlSurface::from_id(&connection, id).ok()?;
        let (globals, queue) = registry_queue_init::<WaylandEvents>(&connection).ok()?;
        let queue = queue.handle();
        // A compositor that does not implement it leaves the theme sharp rather
        // than failing: the background is still see-through either way.
        let manager = globals.bind(&queue, 1..=1, ()).ok();
        Some(Self {
            connection,
            surface,
            queue,
            manager,
            effect: None,
            _window: window,
        })
    }

    /// Whether this compositor can be asked to blur behind the window.
    #[must_use]
    pub fn can_blur(&self) -> bool {
        self.manager.is_some()
    }

    /// Attaches or releases the blur behind the window.
    pub fn set_blur(&mut self, on: bool) {
        let Some(manager) = &self.manager else {
            return;
        };
        if on && self.effect.is_none() {
            // An empty region on an attached blur object means the whole window.
            let effect = manager.create(&self.surface, &self.queue, ());
            effect.commit();
            self.effect = Some(effect);
        } else if !on && let Some(effect) = self.effect.take() {
            manager.unset(&self.surface);
            effect.release();
        }
        // Slint's upcoming redraw commits the state with its buffer. A separate
        // wl_surface.commit here could take over pending winit or EGL state.
        if let Err(error) = self.connection.flush() {
            tracing::debug!(%error, "could not flush the window's blur request");
        }
    }
}
