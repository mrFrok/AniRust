// SPDX-License-Identifier: GPL-3.0-or-later

//! Drawing frames into a caller-owned OpenGL framebuffer.
//!
//! mpv's render API does not create or own a GL context: the caller supplies
//! one, tells mpv how to resolve GL function pointers, and then asks for a
//! frame whenever it wants one. That fits a UI toolkit which already owns the
//! context and decides when to paint.
//!
//! This module deliberately stops at the framebuffer. It hands back the id it
//! was given and the size it rendered, and says nothing about textures,
//! images, or any toolkit type — wrapping the result is the caller's job, and
//! keeping that boundary here is what lets the crate stay UI-agnostic.
//!
//! # Threading
//!
//! [`RenderContext::render`] must run on the thread that owns the GL context.
//! [`Renderer::set_update_callback`] fires on an mpv thread instead, so the
//! callback may only wake the UI thread — never touch GL and never call back
//! into mpv.

use std::ffi::c_void;

use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};

use crate::{Player, Result};

/// Where a frame should be drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// Framebuffer object id. `0` is the default framebuffer.
    pub fbo: i32,
    pub width: u32,
    pub height: u32,
    /// Whether to flip vertically.
    ///
    /// OpenGL's origin is bottom-left while most UI toolkits treat it as
    /// top-left, so a toolkit-owned framebuffer usually wants this on. Getting
    /// it wrong shows an upside-down picture rather than an error.
    pub flip_y: bool,
}

impl Target {
    /// A target with the flip most UI toolkits expect.
    #[must_use]
    pub fn new(fbo: i32, width: u32, height: u32) -> Self {
        Self {
            fbo,
            width,
            height,
            flip_y: true,
        }
    }

    #[must_use]
    pub fn flip_y(mut self, flip: bool) -> Self {
        self.flip_y = flip;
        self
    }

    /// Whether the target has any area to draw into.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Renders frames from a [`Player`] into framebuffers the caller provides.
///
/// Borrows the player, so the player outlives every renderer made from it —
/// mpv's render context must not survive the mpv instance it belongs to.
pub struct Renderer<'player> {
    context: RenderContext<'player>,
}

impl<'player> Renderer<'player> {
    /// Creates a renderer against a live OpenGL context.
    ///
    /// `get_proc_address` resolves GL entry points by name; it is whatever the
    /// windowing layer provides (`eglGetProcAddress`, `glXGetProcAddress`, or
    /// the toolkit's own wrapper). `gl_context` is handed back to that
    /// function untouched, and both are stored in the render context, so mpv
    /// may resolve entry points for as long as the renderer lives.
    ///
    /// This is a raw pointer API in everything but spelling: a context, a
    /// resolver and a native display are exactly the things the type system
    /// cannot check for validity, and mpv takes pointers, not references. The
    /// obligation is therefore the caller's, and it is the whole reason this
    /// function is `unsafe`.
    ///
    /// # Safety
    ///
    /// The caller must guarantee all of:
    ///
    /// * the GL context `gl_context` belongs to is current on the calling
    ///   thread, and is current on whichever thread calls [`Self::render`]
    ///   and [`Self::report_swap`];
    /// * that context stays alive for at least as long as the returned
    ///   renderer: mpv creates GL objects in it and releases them when the
    ///   renderer is dropped, which needs the context to still exist;
    /// * `get_proc_address` resolves names to entry points of *that* context —
    ///   a loader for another context, another client API or another
    ///   windowing system hands mpv addresses that are invalid here;
    /// * a [`NativeDisplay`] passed in names a live handle of the stated kind,
    ///   from the windowing system this context was made with, and that
    ///   handle outlives the renderer.
    ///
    /// Violating any of these is undefined behaviour inside mpv or the GL
    /// driver, not an error this function can report. The returned renderer
    /// borrows `player`, so it can never outlive the mpv instance it belongs
    /// to.
    pub unsafe fn new<C: 'static>(
        player: &'player Player,
        gl_context: C,
        get_proc_address: fn(&C, &str) -> *mut c_void,
        display: NativeDisplay,
    ) -> Result<Self> {
        let mut params = vec![
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address,
                ctx: gl_context,
            }),
            // Lets mpv time frames against the display rather than drawing
            // whenever asked, which is what keeps playback smooth. It requires
            // the client to keep asking for frames: a UI that only repaints
            // when told will stall, so the caller must drive a repaint loop of
            // its own. See the timer in the GUI's video bridge.
        ];
        // VA-API hands frames to OpenGL through the windowing system's
        // display, and mpv cannot find that display on its own inside a
        // render context. Without it, hardware decoding on AMD and Intel
        // falls back to software without a word. NVIDIA's decoder goes
        // through CUDA and needs none of this, which is why it worked.
        match display {
            NativeDisplay::Wayland(display) => params.push(RenderParam::WaylandDisplay(display)),
            NativeDisplay::X11(display) => params.push(RenderParam::X11Display(display)),
            NativeDisplay::None => {}
        }
        let context = player.mpv().create_render_context(params)?;

        Ok(Self { context })
    }

    /// Draws the current frame into `target`.
    ///
    /// Must be called on the thread owning the GL context, with that context
    /// current. A target with no area is skipped rather than passed to mpv,
    /// which would reject it.
    pub fn render(&self, target: Target) -> Result<()> {
        if target.is_empty() {
            return Ok(());
        }

        // The flip is an argument to render, not a context parameter:
        // set_parameter rejects it, which surfaces as every frame failing.
        self.context.render::<()>(
            target.fbo,
            i32::try_from(target.width).unwrap_or(i32::MAX),
            i32::try_from(target.height).unwrap_or(i32::MAX),
            target.flip_y,
        )?;
        Ok(())
    }

    /// Tells mpv the frame was presented.
    ///
    /// Call after the buffer swap. mpv uses the timing to keep audio and video
    /// in step; skipping it degrades interpolation and frame pacing.
    pub fn report_swap(&self) {
        self.context.report_swap();
    }

    /// Whether mpv has something new to draw.
    ///
    /// Lets a UI skip a repaint when nothing changed. Errors are reported as
    /// "redraw needed": a spurious repaint is cheaper than a frozen picture.
    pub fn needs_redraw(&self) -> bool {
        match self.context.update() {
            // MpvRenderUpdate is a plain bit field, not a bitflags type.
            Ok(update) => update & libmpv2::render::mpv_render_update::Frame != 0,
            Err(error) => {
                tracing::debug!(%error, "render update query failed; redrawing anyway");
                true
            }
        }
    }

    /// Registers a callback fired when a new frame is ready.
    ///
    /// Runs on an mpv thread. It must not call into mpv or touch GL — the only
    /// safe thing to do is wake the UI thread, which then calls
    /// [`Self::render`].
    pub fn set_update_callback<F: Fn() + Send + 'static>(&mut self, callback: F) {
        self.context.set_update_callback(callback);
    }
}

/// The windowing system's display, which hardware decoding on Linux needs
/// to hand frames to OpenGL.
///
/// These are raw handles: constructing one is safe, but the pointer is only
/// meaningful to the renderer it is given to. See [`Renderer::new`] for what
/// the caller must guarantee — the handle has to be live, of the stated kind,
/// from the windowing system the GL context was made with, and it has to
/// outlive the renderer. A toolkit's display, which lives as long as the
/// program, is the intended source.
#[derive(Debug, Clone, Copy)]
pub enum NativeDisplay {
    None,
    /// A `wl_display*`.
    Wayland(*const c_void),
    /// An Xlib `Display*`.
    X11(*const c_void),
}

impl Player {
    /// Convenience wrapper over [`Renderer::new`].
    ///
    /// # Safety
    ///
    /// Everything [`Renderer::new`] requires of its caller: a current, live
    /// GL context, a resolver agreeing with it, and a display handle that
    /// outlives the renderer.
    pub unsafe fn renderer<C: 'static>(
        &self,
        gl_context: C,
        get_proc_address: fn(&C, &str) -> *mut c_void,
        display: NativeDisplay,
    ) -> Result<Renderer<'_>> {
        // SAFETY: the caller's contract is this function's contract; it is
        // passed through unchanged.
        unsafe { Renderer::new(self, gl_context, get_proc_address, display) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_default_to_the_flip_toolkits_expect() {
        let target = Target::new(3, 1920, 1080);
        assert!(target.flip_y);
        assert_eq!((target.fbo, target.width, target.height), (3, 1920, 1080));
    }

    #[test]
    fn flip_can_be_turned_off() {
        assert!(!Target::new(0, 640, 360).flip_y(false).flip_y);
    }

    #[test]
    fn a_zero_sized_target_is_empty() {
        assert!(Target::new(0, 0, 1080).is_empty());
        assert!(Target::new(0, 1920, 0).is_empty());
        assert!(!Target::new(0, 1920, 1080).is_empty());
    }
}
