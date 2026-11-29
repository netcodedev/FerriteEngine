//! A `ViewerPage` on screen: the mapping between the page's metres and the
//! view's pixels, fit, pan and zoom, and what the view panel draws of a
//! page (its rects as planes, its lines in window pixels, its labels).
//!
//! The page's x runs to the right and its y down the screen, as the
//! viewer API says; `PageView` holds the point at the view's centre and
//! the zoom. The mapping functions are pure so they are tested here; the
//! drawing is done by `ViewerView`.

use cgmath::{InnerSpace, Point3, Vector3};
use ferrite::core::{renderer::line::Line, viewer::ViewerPage};

use super::{super::layout::Rect, PageView};

/// The least and the most pixels per metre a page is shown at.
pub const MIN_ZOOM: f32 = 4.0;
pub const MAX_ZOOM: f32 = 400.0;
/// A fitted page leaves this share of the view free on every side.
const FIT_MARGIN: f32 = 0.05;
/// One wheel notch zooms by this factor (as the 3D view's distance).
const ZOOM_STEP: f32 = 0.9;
/// Half the size of the cross that marks a problem, pixels.
pub const CROSS_PX: f32 = 6.0;

/// The view's pixel of the page's point `p` (window pixels, y down).
pub fn to_px(view: PageView, rect: Rect, p: [f32; 2]) -> [f32; 2] {
    let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    [cx + (p[0] - view.centre[0]) * view.px_per_m, cy + (p[1] - view.centre[1]) * view.px_per_m]
}

/// The page's point under the window pixel `px`.
pub fn to_m(view: PageView, rect: Rect, px: [f32; 2]) -> [f32; 2] {
    let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    [view.centre[0] + (px[0] - cx) / view.px_per_m, view.centre[1] + (px[1] - cy) / view.px_per_m]
}

/// The view that shows `[min, max]` whole in a view of `size` pixels, with
/// 5 % of the view free on every side, within the zoom limits.
pub fn fitted([min, max]: [[f32; 2]; 2], size: [f32; 2]) -> PageView {
    let centre = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
    let usable = 1.0 - 2.0 * FIT_MARGIN;
    let fits = |px: f32, m: f32| if m.abs() > 1e-6 { px * usable / m.abs() } else { f32::INFINITY };
    let zoom = fits(size[0], max[0] - min[0]).min(fits(size[1], max[1] - min[1]));
    let px_per_m = if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { PageView::default().px_per_m };
    let centre = if centre.iter().all(|v| v.is_finite()) { centre } else { [0.0; 2] };
    PageView { centre, px_per_m }
}

/// `view` zoomed by `notches` wheel notches (up is in) about the window
/// pixel `cursor`: the point under the cursor stays under it.
pub fn zoomed(view: PageView, rect: Rect, cursor: [f32; 2], notches: f32) -> PageView {
    let under = to_m(view, rect, cursor);
    let px_per_m = (view.px_per_m / ZOOM_STEP.powf(notches)).clamp(MIN_ZOOM, MAX_ZOOM);
    let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    PageView {
        centre: [under[0] - (cursor[0] - cx) / px_per_m, under[1] - (cursor[1] - cy) / px_per_m],
        px_per_m,
    }
}

/// `view` after the page was dragged by `dx, dy` pixels: it follows the
/// mouse.
pub fn panned(view: PageView, dx: f32, dy: f32) -> PageView {
    PageView { centre: [view.centre[0] - dx / view.px_per_m, view.centre[1] - dy / view.px_per_m], ..view }
}

/// A line in window pixels; `None` for one of no length.
pub fn pixel_line(a: [f32; 2], b: [f32; 2]) -> Option<Line> {
    let d = Vector3::new(b[0] - a[0], b[1] - a[1], 0.0);
    let length = d.magnitude();
    (length > 1e-4 && length.is_finite()).then(|| Line::new(Point3::new(a[0], a[1], 0.0), d / length, length))
}

/// A line `width` pixels wide as lines of one pixel: the line itself and
/// copies shifted by whole pixels across it.
pub fn wide_line(a: [f32; 2], b: [f32; 2], width: u8) -> Vec<Line> {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    // Shift across the line: vertically for a flat line, else sideways.
    let across = if dx.abs() >= dy.abs() { [0.0, 1.0] } else { [1.0, 0.0] };
    let offsets: &[f32] = match width {
        0 | 1 => &[0.0],
        2 => &[0.0, 1.0],
        _ => &[-1.0, 0.0, 1.0],
    };
    offsets
        .iter()
        .filter_map(|o| pixel_line([a[0] + across[0] * o, a[1] + across[1] * o], [b[0] + across[0] * o, b[1] + across[1] * o]))
        .collect()
}

/// The lines of `page` in window pixels, grouped by colour and width in
/// the order listed.
pub fn page_lines(page: &ViewerPage, view: PageView, rect: Rect) -> Vec<(Vec<Line>, [u8; 3])> {
    let mut groups: Vec<(Vec<Line>, [u8; 3], u8)> = Vec::new();
    for line in &page.lines {
        let lines = wide_line(to_px(view, rect, line.from), to_px(view, rect, line.to), line.width);
        match groups.last_mut() {
            Some((group, colour, width)) if *colour == line.colour && *width == line.width => group.extend(lines),
            _ => groups.push((lines, line.colour, line.width)),
        }
    }
    groups.into_iter().map(|(lines, colour, _)| (lines, colour)).collect()
}

/// A cross of two lines, three pixels wide, at the window pixel `p`,
/// reaching `h` pixels to each side.
pub fn cross_px(p: [f32; 2], h: f32) -> Vec<Line> {
    let mut lines = wide_line([p[0] - h, p[1] - h], [p[0] + h, p[1] + h], 2);
    lines.extend(wide_line([p[0] - h, p[1] + h], [p[0] + h, p[1] - h], 2));
    lines
}

/// Whether a label `width_px` wide on screen fits `fits` metres at
/// `px_per_m` (0: always).
pub fn label_fits(width_px: f32, fits: f32, px_per_m: f32) -> bool {
    fits <= 0.0 || width_px <= fits * px_per_m
}

#[cfg(test)]
mod tests {
    use ferrite::core::viewer::PageLine;

    use super::*;

    const RECT: Rect = Rect { x: 100.0, y: 50.0, w: 400.0, h: 300.0 };

    fn close(a: [f32; 2], b: [f32; 2]) -> bool {
        (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3
    }

    #[test]
    fn metres_to_pixels_and_back() {
        let view = PageView { centre: [2.0, 3.0], px_per_m: 20.0 };
        // The centre is at the view's middle.
        assert!(close(to_px(view, RECT, [2.0, 3.0]), [300.0, 200.0]));
        // x to the right, y down.
        assert!(close(to_px(view, RECT, [3.0, 4.0]), [320.0, 220.0]));
        for p in [[0.0, 0.0], [-7.5, 12.25], [2.0, 3.0]] {
            assert!(close(to_m(view, RECT, to_px(view, RECT, p)), p));
        }
    }

    #[test]
    fn fit_shows_the_whole_page() {
        let bounds = [[-1.0, 2.0], [9.0, 7.0]];
        let view = fitted(bounds, [RECT.w, RECT.h]);
        assert_eq!(view.centre, [4.0, 4.5]);
        // 10 m across 360 px of 400, 5 m down 270 px of 300: the width wins.
        assert!((view.px_per_m - 36.0).abs() < 1e-4);
        let (a, b) = (to_px(view, RECT, bounds[0]), to_px(view, RECT, bounds[1]));
        assert!(a[0] >= RECT.x && a[1] >= RECT.y && b[0] <= RECT.x + RECT.w && b[1] <= RECT.y + RECT.h);
        assert!((a[0] - RECT.x - 20.0).abs() < 1e-3);
        // A tall page: the height wins.
        let view = fitted([[0.0, 0.0], [1.0, 10.0]], [RECT.w, RECT.h]);
        assert!((view.px_per_m - 27.0).abs() < 1e-4);
        // A point or nothing: the zoom stays within its limits.
        assert_eq!(fitted([[1.0, 1.0], [1.0, 1.0]], [400.0, 300.0]).px_per_m, PageView::default().px_per_m);
        assert_eq!(fitted([[0.0, 0.0], [0.01, 0.01]], [400.0, 300.0]).px_per_m, MAX_ZOOM);
        assert_eq!(fitted([[0.0, 0.0], [5000.0, 1.0]], [400.0, 300.0]).px_per_m, MIN_ZOOM);
    }

    #[test]
    fn zoom_keeps_the_point_under_the_cursor() {
        let view = PageView { centre: [2.0, 3.0], px_per_m: 20.0 };
        let cursor = [150.0, 320.0];
        let under = to_m(view, RECT, cursor);
        for notches in [1.0, -1.0, 3.0, -2.5] {
            let z = zoomed(view, RECT, cursor, notches);
            assert!(close(to_m(z, RECT, cursor), under), "{notches}");
        }
        assert!(zoomed(view, RECT, cursor, 1.0).px_per_m > 20.0);
        assert_eq!(zoomed(view, RECT, cursor, 100.0).px_per_m, MAX_ZOOM);
        assert_eq!(zoomed(view, RECT, cursor, -100.0).px_per_m, MIN_ZOOM);
    }

    #[test]
    fn a_drag_moves_the_page_with_the_mouse() {
        let view = PageView { centre: [2.0, 3.0], px_per_m: 20.0 };
        let p = [5.0, 1.0];
        let before = to_px(view, RECT, p);
        let after = to_px(panned(view, 40.0, -10.0), RECT, p);
        assert!(close(after, [before[0] + 40.0, before[1] - 10.0]));
    }

    #[test]
    fn lines_are_as_wide_as_asked_and_grouped_by_colour() {
        assert_eq!(wide_line([0.0, 0.0], [10.0, 0.0], 1).len(), 1);
        assert_eq!(wide_line([0.0, 0.0], [10.0, 0.0], 2).len(), 2);
        assert_eq!(wide_line([0.0, 0.0], [0.0, 10.0], 3).len(), 3);
        assert!(wide_line([1.0, 1.0], [1.0, 1.0], 3).is_empty());
        let line = |colour: [u8; 3], width: u8| PageLine { from: [0.0, 0.0], to: [1.0, 0.0], colour, width };
        let page = ViewerPage {
            lines: vec![line([1, 1, 1], 1), line([1, 1, 1], 1), line([2, 2, 2], 3), line([1, 1, 1], 1)],
            ..Default::default()
        };
        let groups = page_lines(&page, PageView::default(), RECT);
        let shape: Vec<(usize, [u8; 3])> = groups.iter().map(|(l, c)| (l.len(), *c)).collect();
        assert_eq!(shape, vec![(2, [1, 1, 1]), (3, [2, 2, 2]), (1, [1, 1, 1])]);
    }

    #[test]
    fn a_label_wider_than_its_room_is_hidden() {
        assert!(label_fits(500.0, 0.0, 10.0));
        assert!(label_fits(40.0, 2.0, 20.0));
        assert!(!label_fits(41.0, 2.0, 20.0));
    }
}
