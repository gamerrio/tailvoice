use crate::config::OverlayCorner;
use crate::overlay::OverlayShared;
use egui::{Color32, ColorImage, Context, TextureHandle, TextureOptions, Vec2, ViewportBuilder, ViewportId};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Cross-platform corner overlay via egui deferred viewport (used on Windows and X11;
/// on Linux Wayland the native zwlr_layer_shell_v1 backend is used instead).
pub fn render_viewport_overlay(
    ctx: &Context,
    shared: &OverlayShared,
    tex_cache: &mut HashMap<([u8; 32], usize), TextureHandle>,
) {
    shared.prune_expired();
    let (wayland_active, toasts, settings) = {
        let inner = shared.inner.lock().unwrap();
        (
            inner.wayland_active,
            inner.toasts.clone(),
            inner.settings.clone(),
        )
    };

    if wayland_active || !settings.enabled || toasts.is_empty() {
        return;
    }

    let size = settings.size.clamp(96, 360) as f32;
    let card_w = size + 24.0;
    let card_h = (size + 36.0) * (toasts.len() as f32);
    let margin = settings.margin as f32;

    let screen = ctx.input(|i| i.viewport().monitor_size).unwrap_or(Vec2::new(1920.0, 1080.0));
    let pos = match settings.corner {
        OverlayCorner::TopLeft => egui::pos2(margin, margin),
        OverlayCorner::TopRight => egui::pos2((screen.x - card_w - margin).max(0.0), margin),
        OverlayCorner::BottomLeft => egui::pos2(margin, (screen.y - card_h - margin).max(0.0)),
        OverlayCorner::BottomRight => egui::pos2(
            (screen.x - card_w - margin).max(0.0),
            (screen.y - card_h - margin).max(0.0),
        ),
    };

    let vp_id = ViewportId::from_hash_of("tailvoice_corner_overlay");
    let builder = ViewportBuilder::default()
        .with_title("TailVoice Sticker Overlay")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_mouse_passthrough(true)
        .with_taskbar(false)
        .with_inner_size([card_w, card_h])
        .with_position(pos);

    let now = Instant::now();
    ctx.show_viewport_immediate(vp_id, builder, |ov_ctx, _class| {
        let frame_style = egui::Frame::NONE.fill(Color32::TRANSPARENT);
        egui::CentralPanel::default()
            .frame(frame_style)
            .show(ov_ctx, |ui| {
                for toast in &toasts {
                    let alpha = toast.alpha(now);
                    let bg_alpha = (195.0 * alpha) as u8;
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(16, 18, 26, bg_alpha))
                        .corner_radius(12.0)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(&toast.sender_name)
                                    .strong()
                                    .size(13.0)
                                    .color(Color32::from_rgba_unmultiplied(235, 240, 255, (255.0 * alpha) as u8)),
                            );
                            if let Some(frame) = toast.current_frame(now) {
                                // Find frame index for cache key
                                let frames = &toast.sticker.frames;
                                let frame_idx = frames
                                    .iter()
                                    .position(|f| std::ptr::eq(f, frame))
                                    .unwrap_or(0);
                                let key = (toast.sticker.hash, frame_idx);
                                let tex = tex_cache.entry(key).or_insert_with(|| {
                                    let img = ColorImage::from_rgba_unmultiplied(
                                        [frame.width as usize, frame.height as usize],
                                        &frame.rgba,
                                    );
                                    ov_ctx.load_texture(
                                        format!("ov_{frame_idx}"),
                                        img,
                                        TextureOptions::LINEAR,
                                    )
                                });
                                let scale = (size - 16.0)
                                    / (frame.width.max(frame.height).max(1) as f32);
                                let disp = Vec2::new(
                                    frame.width as f32 * scale,
                                    frame.height as f32 * scale,
                                );
                                ui.add(
                                    egui::Image::new(&*tex)
                                        .fit_to_exact_size(disp)
                                        .tint(Color32::from_rgba_unmultiplied(
                                            255,
                                            255,
                                            255,
                                            (255.0 * alpha) as u8,
                                        )),
                                );
                            }
                        });
                    ui.add_space(6.0);
                }
            });
        ov_ctx.request_repaint_after(Duration::from_millis(33));
    });
    ctx.request_repaint_after(Duration::from_millis(33));
}
