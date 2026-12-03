//! The icon every window carries. `assets/icon/openstream.svg` is the source; the README beside it
//! says how the raw pixels are made.

use egui::emath::GuiRounding as _;
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
#[cfg(windows)]
use winit::platform::windows::WindowAttributesExtWindows;
use winit::window::{Icon, WindowAttributes};

#[cfg(target_os = "linux")]
use crate::handler::APP_ID;

/// Raw because winit takes RGBA, and decoding a PNG would add a dependency for this one call.
const WINDOW_ICON_RGBA: &[u8] = include_bytes!("../assets/icon/openstream-64.rgba");
const WINDOW_ICON_SIZE: u32 = 64;

fn window_icon() -> Option<Icon> {
    Icon::from_rgba(
        WINDOW_ICON_RGBA.to_vec(),
        WINDOW_ICON_SIZE,
        WINDOW_ICON_SIZE,
    )
    .inspect_err(|error| tracing::warn!(%error, "could not load the window icon"))
    .ok()
}

/// Gives a window the app's icon on every platform that lets a window choose one.
pub fn with_app_icon(attributes: WindowAttributes) -> WindowAttributes {
    // Wayland has no per-window icon: the compositor reads it from the desktop entry this id names.
    #[cfg(target_os = "linux")]
    let attributes = attributes.with_name(APP_ID, APP_ID);
    // On Windows `with_window_icon` only covers the title bar; the taskbar takes its own.
    #[cfg(windows)]
    let attributes = attributes.with_taskbar_icon(window_icon());
    attributes.with_window_icon(window_icon())
}

/// The mark's geometry in `openstream.svg`'s own units: an outline with two rings and a quarter arc
/// cut out of it. Painted rather than loaded so the mark stays sharp at any display scale.
const MARK_OUTLINE: [(f32, f32); 8] = [
    (183.0, 35.0),
    (393.0, 76.0),
    (393.0, 174.0),
    (454.0, 221.0),
    (301.0, 368.0),
    (112.0, 316.0),
    (100.0, 121.0),
    (186.0, 78.0),
];
const MARK_RINGS: [(f32, f32); 2] = [(209.0, 204.0), (294.0, 161.0)];
const MARK_RING_RADIUS: f32 = 42.0;
const MARK_ARC_CENTRE: (f32, f32) = (294.0, 246.0);
const MARK_ARC_RADIUS: f32 = 31.0;
const MARK_CUT_WIDTH: f32 = 29.0;
/// The square the mark fills: centred on the outline, as wide as it is.
const MARK_CENTRE: (f32, f32) = (277.0, 201.5);
const MARK_SIDE: f32 = 354.0;
/// Each pixel is sampled on a grid this many to a side, which anti-aliases the curves.
const MARK_SAMPLES: usize = 4;

/// Paints the icon's mark, without its tile, into a square of `size` points.
pub fn paint_mark(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    paint_mark_at(ui.painter(), rect);
}

/// Paints the mark into `rect`, which should be square.
fn paint_mark_at(painter: &egui::Painter, rect: egui::Rect) {
    let pixels_per_point = painter.pixels_per_point();
    let pixels = (rect.width() * pixels_per_point).round() as usize;
    let id = egui::Id::new(("icon-mark", pixels));
    let ctx = painter.ctx();
    let texture = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id));
    let texture = texture.unwrap_or_else(|| {
        let handle = ctx.load_texture(
            "icon-mark",
            mark_image(pixels),
            egui::TextureOptions::LINEAR,
        );
        ctx.data_mut(|data| data.insert_temp(id, handle.clone()));
        handle
    });
    // Rasterised one texel per pixel, so it must land on whole pixels or it blurs.
    let rect = egui::Rect::from_min_size(
        rect.min.round_to_pixels(pixels_per_point),
        egui::Vec2::splat(pixels as f32 / pixels_per_point),
    );
    let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
    painter.image(texture.id(), rect, uv, crate::ui::theme::accent());
}

/// The mark as white coverage on a square of `pixels`, for the painter to tint.
fn mark_image(pixels: usize) -> egui::ColorImage {
    let step = MARK_SIDE / (pixels * MARK_SAMPLES) as f32;
    let left = MARK_CENTRE.0 - MARK_SIDE / 2.0;
    let top = MARK_CENTRE.1 - MARK_SIDE / 2.0;
    let coverage = |column: usize, row: usize| {
        let hits = (0..MARK_SAMPLES * MARK_SAMPLES)
            .filter(|sample| {
                let x = (column * MARK_SAMPLES + sample % MARK_SAMPLES) as f32 + 0.5;
                let y = (row * MARK_SAMPLES + sample / MARK_SAMPLES) as f32 + 0.5;
                mark_covers(left + x * step, top + y * step)
            })
            .count();
        (hits * 255 / (MARK_SAMPLES * MARK_SAMPLES)) as u8
    };
    let texels = (0..pixels * pixels)
        .map(|at| egui::Color32::from_white_alpha(coverage(at % pixels, at / pixels)))
        .collect();
    egui::ColorImage::new([pixels, pixels], texels)
}

/// Whether a point, in `openstream.svg`'s own units, is inside the outline and clear of every cut.
fn mark_covers(x: f32, y: f32) -> bool {
    let corners = MARK_OUTLINE.iter().zip(MARK_OUTLINE.iter().cycle().skip(1));
    let crossings = corners
        .filter(|&(a, b)| (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) * (b.0 - a.0) / (b.1 - a.1))
        .count();
    let on_cut = |(cx, cy): (f32, f32), radius: f32| {
        ((x - cx).hypot(y - cy) - radius).abs() < MARK_CUT_WIDTH / 2.0
    };
    let on_ring = MARK_RINGS
        .iter()
        .any(|&centre| on_cut(centre, MARK_RING_RADIUS));
    // The arc runs from below its centre round to the right of it, with square ends.
    let on_arc = x >= MARK_ARC_CENTRE.0
        && y >= MARK_ARC_CENTRE.1
        && on_cut(MARK_ARC_CENTRE, MARK_ARC_RADIUS);
    crossings % 2 == 1 && !on_ring && !on_arc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_pixels_make_a_valid_icon() {
        assert!(window_icon().is_some());
    }

    #[test]
    fn the_painted_mark_matches_the_svg() {
        let svg = include_str!("../assets/icon/openstream.svg");
        let outline = MARK_OUTLINE.map(|(x, y)| format!("{x},{y}")).join(" ");
        assert!(svg.contains(&format!("points=\"{outline}\"")));
        for (x, y) in MARK_RINGS {
            assert!(svg.contains(&format!("cx=\"{x}\" cy=\"{y}\" r=\"{MARK_RING_RADIUS}\"")));
        }
        let ((x, y), r) = (MARK_ARC_CENTRE, MARK_ARC_RADIUS);
        assert!(svg.contains(&format!("M {x} {} A {r} {r} 0 0 0 {} {y}", y + r, x + r)));
        assert_eq!(
            svg.matches(&format!("stroke-width=\"{MARK_CUT_WIDTH}\""))
                .count(),
            3
        );
        let (x, y) = MARK_CENTRE;
        assert!(svg.contains(&format!("translate(-{x} -{y})")));
    }

    #[test]
    fn the_rings_and_the_arc_are_cut_out_of_the_outline() {
        assert!(!mark_covers(0.0, 0.0), "outside the outline");
        assert!(mark_covers(209.0, 204.0), "a ring's middle stays filled");
        assert!(!mark_covers(209.0 + MARK_RING_RADIUS, 204.0), "on a ring");
        assert!(!mark_covers(316.0, 268.0), "on the arc");
        assert!(
            mark_covers(272.0, 224.0),
            "where the arc's circle runs but the arc does not"
        );
    }
}
