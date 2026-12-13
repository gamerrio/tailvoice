use crate::config::OverlayCorner;
use crate::overlay::{OverlayShared, StickerToast};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
    Connection, QueueHandle,
};

pub fn spawn_wayland_overlay(shared: Arc<OverlayShared>) {
    thread::Builder::new()
        .name("wayland-overlay".into())
        .spawn(move || {
            if let Err(err) = run_wayland_overlay(Arc::clone(&shared)) {
                let mut inner = shared.inner.lock().unwrap();
                inner.wayland_active = false;
                inner.wayland_error = Some(err);
            }
        })
        .expect("spawn wayland-overlay");
}

fn anchor_for_corner(corner: OverlayCorner) -> Anchor {
    match corner {
        OverlayCorner::TopRight => Anchor::TOP | Anchor::RIGHT,
        OverlayCorner::TopLeft => Anchor::TOP | Anchor::LEFT,
        OverlayCorner::BottomRight => Anchor::BOTTOM | Anchor::RIGHT,
        OverlayCorner::BottomLeft => Anchor::BOTTOM | Anchor::LEFT,
    }
}

fn run_wayland_overlay(shared: Arc<OverlayShared>) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
    let (globals, mut event_queue) =
        registry_queue_init(&conn).map_err(|e| format!("Wayland registry failed: {e}"))?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|e| format!("zwlr_layer_shell_v1 unavailable: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm unavailable: {e}"))?;

    let surface = compositor.create_surface(&qh);
    // Empty input region => 100% click-through to games underneath.
    if let Ok(empty_region) = Region::new(&compositor) {
        surface.set_input_region(Some(empty_region.wl_region()));
    }

    let settings = shared.inner.lock().unwrap().settings.clone();
    let card_w = settings.size.clamp(96, 360) + 24;
    let max_h = (settings.size.clamp(96, 360) + 34) * 3 + 16;

    let layer = layer_shell.create_layer_surface(
        &qh,
        surface,
        Layer::Overlay,
        Some("tailvoice-sticker-overlay"),
        None,
    );
    layer.set_anchor(anchor_for_corner(settings.corner));
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_exclusive_zone(-1);
    layer.set_margin(
        settings.margin,
        settings.margin,
        settings.margin,
        settings.margin,
    );
    layer.set_size(card_w, max_h);
    layer.commit();

    let pool = SlotPool::new((card_w * max_h * 4) as usize, &shm)
        .map_err(|e| format!("SlotPool failed: {e}"))?;

    {
        let mut inner = shared.inner.lock().unwrap();
        inner.wayland_active = true;
        inner.wayland_error = None;
    }

    let mut state = WaylandOverlay {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer,
        width: card_w,
        height: max_h,
        configured: false,
        closed: false,
        last_corner: settings.corner,
        last_size: settings.size,
        last_margin: settings.margin,
        last_drawn_empty: true,
    };

    loop {
        let _ = event_queue.dispatch_pending(&mut state);
        let _ = conn.flush();
        if let Some(guard) = event_queue.prepare_read() {
            let _ = guard.read();
            let _ = event_queue.dispatch_pending(&mut state);
        }

        if state.closed {
            break;
        }

        if !state.configured {
            thread::sleep(Duration::from_millis(16));
            continue;
        }

        shared.prune_expired();
        let (toasts, cur_settings) = {
            let inner = shared.inner.lock().unwrap();
            (inner.toasts.clone(), inner.settings.clone())
        };

        // Reconfigure anchor/size if settings changed
        let desired_w = cur_settings.size.clamp(96, 360) + 24;
        let desired_h = (cur_settings.size.clamp(96, 360) + 34) * 3 + 16;
        if cur_settings.corner != state.last_corner
            || cur_settings.size != state.last_size
            || cur_settings.margin != state.last_margin
        {
            state.last_corner = cur_settings.corner;
            state.last_size = cur_settings.size;
            state.last_margin = cur_settings.margin;
            state.width = desired_w;
            state.height = desired_h;
            state
                .layer
                .set_anchor(anchor_for_corner(cur_settings.corner));
            state.layer.set_margin(
                cur_settings.margin,
                cur_settings.margin,
                cur_settings.margin,
                cur_settings.margin,
            );
            state.layer.set_size(desired_w, desired_h);
            state.layer.commit();
        }

        if toasts.is_empty() || !cur_settings.enabled {
            if !state.last_drawn_empty {
                state.draw_empty();
                let _ = conn.flush();
                state.last_drawn_empty = true;
            }
            // Sleep until woken by a new sticker or 150ms for wayland events
            let guard = shared.inner.lock().unwrap();
            let _ = shared
                .wakeup
                .wait_timeout(guard, Duration::from_millis(150));
        } else {
            state.draw_toasts(&toasts, cur_settings.corner, cur_settings.size);
            let _ = conn.flush();
            state.last_drawn_empty = false;
            thread::sleep(Duration::from_millis(24)); // ~40 FPS for smooth fade & GIF animation
        }
    }

    Ok(())
}

struct WaylandOverlay {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: LayerSurface,
    width: u32,
    height: u32,
    configured: bool,
    closed: bool,
    last_corner: OverlayCorner,
    last_size: u32,
    last_margin: i32,
    last_drawn_empty: bool,
}

impl WaylandOverlay {
    fn draw_empty(&mut self) {
        let w = self.width.max(1);
        let h = self.height.max(1);
        let stride = w as i32 * 4;
        if let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        {
            canvas.fill(0);
            self.layer
                .wl_surface()
                .damage_buffer(0, 0, w as i32, h as i32);
            if buffer.attach_to(self.layer.wl_surface()).is_ok() {
                self.layer.commit();
            }
        }
    }

    fn draw_toasts(&mut self, toasts: &[StickerToast], corner: OverlayCorner, size: u32) {
        let w = self.width.max(1);
        let h = self.height.max(1);
        let stride = w as i32 * 4;
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };

        canvas.fill(0);
        let now = Instant::now();
        let card_size = size.clamp(96, 360);
        let slot_h = card_size + 34;

        let bottom_up = matches!(
            corner,
            OverlayCorner::BottomLeft | OverlayCorner::BottomRight
        );

        for (idx, toast) in toasts.iter().enumerate() {
            let alpha = toast.alpha(now);
            if alpha <= 0.01 {
                continue;
            }
            let y_base = if bottom_up {
                h.saturating_sub((idx as u32 + 1) * slot_h)
            } else {
                (idx as u32) * slot_h
            };
            let x_base = 12_u32;

            // Draw subtle dark rounded card backdrop
            draw_rounded_rect(
                canvas,
                w,
                h,
                x_base,
                y_base,
                card_size,
                slot_h - 8,
                14,
                [16, 18, 26, (185.0 * alpha) as u8],
            );

            // Draw sender pill badge at top of card
            let badge_text = if toast.sender_name.len() > 14 {
                format!("{}..", &toast.sender_name[..12])
            } else {
                toast.sender_name.clone()
            };
            draw_text_2x(
                canvas,
                w,
                h,
                x_base + 10,
                y_base + 7,
                &badge_text,
                [235, 240, 255, (245.0 * alpha) as u8],
            );

            // Draw sticker image centered below badge
            if let Some(frame) = toast.current_frame(now) {
                let img_area = card_size.saturating_sub(12);
                let img_top = y_base + 26;
                blit_scaled_rgba(
                    canvas,
                    w,
                    h,
                    x_base + 6,
                    img_top,
                    img_area,
                    img_area,
                    &frame.rgba,
                    frame.width,
                    frame.height,
                    alpha,
                );
            }
        }

        self.layer
            .wl_surface()
            .damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(self.layer.wl_surface()).is_ok() {
            self.layer.commit();
        }
    }
}

/// Premultiply and alpha-blend a straight RGBA pixel onto an Argb8888 little-endian canvas `[B, G, R, A]`.
#[inline]
fn blend_pixel(canvas: &mut [u8], cw: u32, ch: u32, x: u32, y: u32, r: u8, g: u8, b: u8, a: u8) {
    if x >= cw || y >= ch || a == 0 {
        return;
    }
    let idx = ((y * cw + x) * 4) as usize;
    if idx + 3 >= canvas.len() {
        return;
    }
    let af = a as f32 / 255.0;
    let inv = 1.0 - af;
    let dst_b = canvas[idx] as f32;
    let dst_g = canvas[idx + 1] as f32;
    let dst_r = canvas[idx + 2] as f32;
    let dst_a = canvas[idx + 3] as f32;

    // Premultiplied output for Wayland wl_shm::Format::Argb8888
    canvas[idx] = ((b as f32 * af) + dst_b * inv).min(255.0) as u8;
    canvas[idx + 1] = ((g as f32 * af) + dst_g * inv).min(255.0) as u8;
    canvas[idx + 2] = ((r as f32 * af) + dst_r * inv).min(255.0) as u8;
    canvas[idx + 3] = ((a as f32) + dst_a * inv).min(255.0) as u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_rect(
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    radius: u32,
    rgba: [u8; 4],
) {
    let r = radius.min(w / 2).min(h / 2) as i32;
    for dy in 0..h {
        for dx in 0..w {
            let cx = if (dx as i32) < r {
                r - dx as i32
            } else if (dx as i32) >= (w as i32 - r) {
                dx as i32 - (w as i32 - r - 1)
            } else {
                0
            };
            let cy = if (dy as i32) < r {
                r - dy as i32
            } else if (dy as i32) >= (h as i32 - r) {
                dy as i32 - (h as i32 - r - 1)
            } else {
                0
            };
            if cx * cx + cy * cy <= r * r {
                blend_pixel(
                    canvas,
                    cw,
                    ch,
                    x + dx,
                    y + dy,
                    rgba[0],
                    rgba[1],
                    rgba[2],
                    rgba[3],
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_scaled_rgba(
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    dst_x: u32,
    dst_y: u32,
    box_w: u32,
    box_h: u32,
    src: &[u8],
    sw: u32,
    sh: u32,
    alpha_mul: f32,
) {
    if sw == 0 || sh == 0 || box_w == 0 || box_h == 0 {
        return;
    }
    let scale = (box_w as f32 / sw as f32).min(box_h as f32 / sh as f32);
    let draw_w = ((sw as f32 * scale).round() as u32).max(1);
    let draw_h = ((sh as f32 * scale).round() as u32).max(1);
    let off_x = dst_x + (box_w.saturating_sub(draw_w)) / 2;
    let off_y = dst_y + (box_h.saturating_sub(draw_h)) / 2;

    for dy in 0..draw_h {
        let sy = ((dy as f32 / draw_h as f32) * sh as f32) as u32;
        let sy = sy.min(sh - 1);
        for dx in 0..draw_w {
            let sx = ((dx as f32 / draw_w as f32) * sw as f32) as u32;
            let sx = sx.min(sw - 1);
            let si = ((sy * sw + sx) * 4) as usize;
            if si + 3 < src.len() {
                let a = ((src[si + 3] as f32) * alpha_mul) as u8;
                blend_pixel(
                    canvas,
                    cw,
                    ch,
                    off_x + dx,
                    off_y + dy,
                    src[si],
                    src[si + 1],
                    src[si + 2],
                    a,
                );
            }
        }
    }
}

/// Minimal crisp 5x7 ASCII bitmap font drawn at 2x scale.
fn draw_text_2x(
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    mut x: u32,
    y: u32,
    text: &str,
    rgba: [u8; 4],
) {
    for ch_val in text.chars() {
        let glyph = glyph_5x7(ch_val);
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 == 1 {
                    for sy in 0..2 {
                        for sx in 0..2 {
                            blend_pixel(
                                canvas,
                                cw,
                                ch,
                                x + (col as u32) * 2 + sx,
                                y + (row as u32) * 2 + sy,
                                rgba[0],
                                rgba[1],
                                rgba[2],
                                rgba[3],
                            );
                        }
                    }
                }
            }
        }
        x += 12;
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
    }
}

impl CompositorHandler for WaylandOverlay {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandOverlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for WaylandOverlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if configure.new_size.0 > 0 {
            self.width = configure.new_size.0;
        }
        if configure.new_size.1 > 0 {
            self.height = configure.new_size.1;
        }
        self.configured = true;
        self.draw_empty();
        self.last_drawn_empty = true;
    }
}

impl ShmHandler for WaylandOverlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(WaylandOverlay);
delegate_output!(WaylandOverlay);
delegate_shm!(WaylandOverlay);
delegate_layer!(WaylandOverlay);
delegate_registry!(WaylandOverlay);

impl ProvidesRegistryState for WaylandOverlay {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}
