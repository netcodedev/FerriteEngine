//! The viewer workspace's main area: a header with Back to scene, the
//! title, one button per tab and Fit; below it the 3D view of the output's parts (opaque
//! ones first, then the see-through ones over them) with its orbit camera,
//! or a page (`page`) with its rects, lines and labels; below that a line
//! of hints.
//!
//! Both are drawn in `render`, not `render_overlay`: the page's rects and
//! lines are drawn without a depth test and would otherwise paint over an
//! open toolbar menu, whose overlay comes later.
//!
//! The model of the parts is made in `update` when the output's revision
//! moved, never while drawing. It lives in a thread-local and is freed in
//! `release` (registered with `material::on_release`) while the GL context
//! is alive. Each part is drawn with the material asset its path resolved
//! to (`materials`), else in its colour; when the materials were resolved
//! again for the same output (an asset changed), `update` puts them on the
//! model again without making it anew.

use std::cell::RefCell;

use cgmath::{InnerSpace, Matrix4, Point3, SquareMatrix, Vector3};
use ferrite::core::{
    material::asset as material_asset,
    model::{generated, Model},
    primitives::{Offset, Position, Size},
    renderer::{
        line::{Line, LineRenderer},
        pbr::Lighting,
        plane::{Plane, PlaneBuilder},
        text::{icons, Fonts, Text},
    },
    scene::Scene,
    viewer::{ProblemLevel, ViewerOutput},
};
use ferrite_ui::ui::{
    element_handle::UIElementHandle,
    elements::button::{Button, ButtonStyle},
    theme, UIElement,
};
use glfw::{Action, Glfw, Modifiers, MouseButton, WindowEvent};

use super::{materials, page, super::layout::Rect, Tab};
use crate::editor::{send, Command, Shared};

const HEADER_HEIGHT: f32 = 36.0;
const HINT_HEIGHT: f32 = 22.0;
const Z: f32 = 2.0;
/// The camera's field of view, top to bottom.
const FOV_DEG: f32 = 45.0;
/// Fixed, so the camera can stand inside a 1.4 m hall.
const NEAR: f32 = 0.05;
/// Turning by dragging, degrees per pixel.
const YAW_PER_PX: f32 = 0.4;
const PITCH_PER_PX: f32 = 0.3;
/// One wheel notch changes the distance by this factor.
const ZOOM_STEP: f32 = 0.9;

thread_local! {
    /// The model of the output's parts and the revision it was made for.
    static MODEL: RefCell<Option<(u64, Model)>> = const { RefCell::new(None) };
}

/// What a drag does.
#[derive(Clone, Copy, PartialEq)]
enum Drag {
    Turn,
    Move,
}

/// A drag begun in the view: what it does, the button held and where the
/// cursor was last.
#[derive(Clone, Copy)]
struct Dragging {
    kind: Drag,
    button: MouseButton,
    at: (f32, f32),
}

/// The cursor moved to `to`: the drag's kind and the movement since the
/// last position. When the drag's button is no longer `held`, the drag is
/// dropped and `None` comes back: its release went to a panel that comes
/// earlier in event order (the parameters, the toolbar) and was consumed
/// there.
fn follow_drag(drag: &mut Option<Dragging>, held: bool, to: (f32, f32)) -> Option<(Drag, f32, f32)> {
    let d = drag.as_mut()?;
    if !held {
        *drag = None;
        return None;
    }
    let moved = (d.kind, to.0 - d.at.0, to.1 - d.at.1);
    d.at = to;
    Some(moved)
}

pub struct ViewerView {
    handle: UIElementHandle,
    state: Shared,
    offset: Offset,
    size: Size,
    header: Plane,
    title: Text,
    hint: Text,
    /// "3D", then a button per page.
    tabs: Vec<Button>,
    /// The tab names the buttons were made for, and the one marked shown.
    tabs_for: (Vec<String>, Option<Tab>),
    fit: Button,
    /// Back to the scene, at the left (as Escape).
    back: Button,
    /// The output's revision the model was made for, and the materials
    /// revision its materials were put on for.
    model_for: Option<(u64, u64)>,
    drag: Option<Dragging>,
    /// The page's background, also its clip rectangle.
    page_bg: Plane,
    /// One plane per rect of the shown page, reused; `rects_used` are drawn.
    rects: Vec<Plane>,
    rects_used: usize,
    /// The page's lines in window pixels, by colour, and the crosses at
    /// its problems.
    page_lines: Vec<(Vec<Line>, Vector3<f32>)>,
    page_crosses: [Vec<Line>; 3],
    /// One text per label of the shown page, reused; the shown ones are
    /// listed by index in `labels_shown`.
    labels: Vec<Text>,
    labels_shown: Vec<usize>,
}

/// A part's colour as `Model::set_material_color` takes it: sRGB, each
/// channel 0 to 1.
pub fn material_colour([r, g, b]: [u8; 3]) -> [f32; 3] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

/// A button of the header, drawn over it (the header plane writes depth at
/// `Z`; a button left at z 0 would be hidden under it).
fn header_button(label: &str, on_click: Box<dyn Fn(&mut Scene)>) -> Button {
    let mut button = Button::new(Position::default(), Size::new(10.0, 24.0), on_click);
    button.set_z_index(Z + 1.0);
    button.set_label(label);
    button.set_style(ButtonStyle::Ghost);
    button.fit(24.0);
    button
}

/// What Back to scene does: the same as Escape.
fn back_to_scene(state: &Shared) {
    send(state, Command::CloseViewer);
}

impl ViewerView {
    pub fn new(state: Shared) -> Self {
        let back_state = state.clone();
        let mut back = header_button(tr!("viewer.back_to_scene"), Box::new(move |_| back_to_scene(&back_state)));
        back.set_icon(icons::ARROW_LEFT);
        back.fit(24.0);
        let fit_state = state.clone();
        let mut fit = header_button(tr!("viewer.fit"), Box::new(move |_| fit_state.borrow_mut().viewer.fit()));
        fit.set_icon(icons::MAXIMIZE);
        fit.set_tooltip(tr!("viewer.fit_tip"));
        fit.fit(24.0);
        Self {
            handle: UIElementHandle::new(),
            state,
            offset: Offset::default(),
            size: Size::default(),
            header: PlaneBuilder::new().color(theme::BG_PANEL).border_color(theme::BORDER).border_thickness(1.0).build(),
            title: theme::heading("", theme::FONT_SIZE, theme::TEXT),
            hint: theme::text("", theme::FONT_SIZE_SMALL, theme::TEXT_DIM),
            tabs: Vec::new(),
            tabs_for: (Vec::new(), None),
            fit,
            back,
            model_for: None,
            drag: None,
            page_bg: PlaneBuilder::new().color(theme::BG_FIELD).build(),
            rects: Vec::new(),
            rects_used: 0,
            page_lines: Vec::new(),
            page_crosses: Default::default(),
            labels: Vec::new(),
            labels_shown: Vec::new(),
        }
    }

    fn rect(&self) -> Rect {
        self.state.borrow().layout.viewport
    }

    fn view_rect(&self) -> Rect {
        let r = self.rect();
        Rect { x: r.x, y: r.y + HEADER_HEIGHT, w: r.w, h: (r.h - HEADER_HEIGHT - HINT_HEIGHT).max(1.0) }
    }

    /// Make the tab buttons again when the pages or the shown tab changed.
    fn update_tabs(&mut self) {
        let (pages, shown) = {
            let s = self.state.borrow();
            (s.viewer.page_names(), s.viewer.shown_tab())
        };
        if self.tabs_for.0 == pages && self.tabs_for.1.as_ref() == Some(&shown) {
            return;
        }
        let mut tabs = vec![Tab::View3d];
        tabs.extend(pages.iter().cloned().map(Tab::Page));
        self.tabs = tabs
            .into_iter()
            .map(|tab| {
                let label = match &tab {
                    Tab::View3d => tr!("viewer.tab.3d").to_string(),
                    Tab::Page(name) => name.clone(),
                };
                let style = if tab == shown { ButtonStyle::Primary } else { ButtonStyle::Ghost };
                let state = self.state.clone();
                let mut button = header_button(&label, Box::new(move |_| state.borrow_mut().viewer.tab = tab.clone()));
                button.set_style(style);
                button
            })
            .collect();
        self.tabs_for = (pages, Some(shown));
    }

    /// Make the model of the output's parts when the output changed; put
    /// the materials on it again when only they were resolved again.
    fn update_model(&mut self) {
        let (revision, materials_revision, output, resolved) = {
            let s = self.state.borrow();
            let v = &s.viewer;
            (v.revision, v.materials_revision, v.output.clone(), v.materials.clone())
        };
        let wanted = (revision, materials_revision);
        if self.model_for == Some(wanted) {
            return;
        }
        let same_output = self.model_for.is_some_and(|(r, _)| r == revision);
        self.model_for = Some(wanted);
        if same_output {
            if let Some(output) = output.as_deref() {
                MODEL.with(|m| {
                    if let Some((_, model)) = m.borrow_mut().as_mut() {
                        paint(model, output, &resolved);
                    }
                });
            }
            return;
        }
        let start = std::time::Instant::now();
        let model = output.as_deref().and_then(|output| make_model(output, &resolved));
        let ms = start.elapsed().as_secs_f32() * 1000.0;
        MODEL.with(|m| *m.borrow_mut() = model.map(|model| (revision, model)));
        self.state.borrow_mut().viewer.model_ms = Some(ms);
    }

    fn widgets_mut(&mut self) -> impl Iterator<Item = &mut Button> {
        std::iter::once(&mut self.back).chain(self.tabs.iter_mut()).chain(std::iter::once(&mut self.fit))
    }

    fn widgets(&self) -> impl Iterator<Item = &Button> {
        std::iter::once(&self.back).chain(self.tabs.iter()).chain(std::iter::once(&self.fit))
    }

    /// Lay out the shown page in `view`: frame it, place its rects and
    /// labels, map its lines and problem crosses to window pixels.
    fn update_page(&mut self, view: Rect) {
        self.page_bg.set_position(Position::new(view.x, view.y, Z));
        self.page_bg.set_size(Size::new(view.w, view.h));
        self.rects_used = 0;
        self.page_lines.clear();
        self.page_crosses.iter_mut().for_each(Vec::clear);
        self.labels_shown.clear();
        let mut state = self.state.borrow_mut();
        state.viewer.frame_page([view.w, view.h]);
        let v = &state.viewer;
        let Some((index, page_data)) = v.shown_page() else {
            return;
        };
        let pv = v.page_view;
        for (i, r) in page_data.rects.iter().enumerate() {
            if self.rects.len() <= i {
                self.rects.push(PlaneBuilder::new().build());
            }
            let (a, b) = (page::to_px(pv, view, r.min), page::to_px(pv, view, r.max));
            let plane = &mut self.rects[i];
            plane.set_position(Position::new(a[0].min(b[0]), a[1].min(b[1]), Z + 0.25));
            plane.set_size(Size::new((b[0] - a[0]).abs(), (b[1] - a[1]).abs()));
            let [cr, cg, cb, ca] = r.colour;
            plane.set_color((cr as f32 / 255.0, cg as f32 / 255.0, cb as f32 / 255.0, ca as f32 / 255.0));
            self.rects_used = i + 1;
        }
        self.page_lines = page::page_lines(page_data, pv, view).into_iter().map(|(lines, c)| (lines, colour3(c))).collect();
        for (i, label) in page_data.labels.iter().enumerate() {
            if self.labels.len() <= i {
                self.labels.push(theme::text("", theme::FONT_SIZE, theme::TEXT));
            }
            let text = &mut self.labels[i];
            let size = if label.small { theme::FONT_SIZE_SMALL } else { theme::FONT_SIZE };
            text.set_font(Fonts::Inter, size);
            text.set_content(&label.text);
            let [cr, cg, cb] = label.colour;
            text.set_color((cr as f32 / 255.0, cg as f32 / 255.0, cb as f32 / 255.0, 1.0));
            let width = text.measure_width();
            if !page::label_fits(width, label.fits, pv.px_per_m) {
                continue;
            }
            let at = page::to_px(pv, view, label.at);
            text.prepare_render_at(Position::new(at[0] - width * 0.5, at[1] - text.line_height() * 0.5, Z + 1.0));
            self.labels_shown.push(i);
        }
        if let Some(output) = &v.output {
            for problem in output.problems.iter().filter(|p| v.problem_marks.shows(p.level)) {
                if let Some((page_index, at)) = problem.page {
                    if page_index == index {
                        let half = page::CROSS_PX * mark_scale(problem.level);
                        self.page_crosses[mark_index(problem.level)].extend(page::cross_px(page::to_px(pv, view, at), half));
                    }
                }
            }
        }
    }

    /// The shown page, drawn in window pixels and clipped to `view`.
    fn render_page(&self, window: (f32, f32)) {
        self.page_bg.render();
        ferrite_ui::ui::clip::push(&self.page_bg);
        // Rects in the order listed, a later one over an earlier one: no
        // depth test (a room at the footprint's z would fail it).
        let before = ferrite::core::gfx::pass_overrides();
        ferrite::core::gfx::set_pass_overrides(ferrite::core::gfx::PassOverrides { depth_ignored: true, ..before });
        Plane::render_all(&self.rects[..self.rects_used]);
        ferrite::core::gfx::set_pass_overrides(before);
        let ortho: Matrix4<f32> = cgmath::ortho(0.0, window.0, window.1, 0.0, -100.0, 100.0);
        for (lines, colour) in &self.page_lines {
            if !lines.is_empty() {
                LineRenderer::render_lines(&ortho, lines, *colour, true);
            }
        }
        for &i in &self.labels_shown {
            self.labels[i].render();
        }
        for level in MARK_ORDER {
            let crosses = &self.page_crosses[mark_index(level)];
            if !crosses.is_empty() {
                LineRenderer::render_lines(&ortho, crosses, mark_colour(level), true);
            }
        }
        ferrite_ui::ui::clip::pop(&self.page_bg);
    }

    fn render_3d(&self, view: Rect) {
        let (orbit, bounds, (opaque, faded), lines, crosses) = {
            let s = self.state.borrow();
            let v = &s.viewer;
            let lines: Vec<(Vec<Line>, Vector3<f32>, bool)> = v
                .output
                .as_ref()
                .map(|o| {
                    o.lines
                        .iter()
                        .filter(|l| v.layer_shown(&l.layer))
                        .map(|l| (l.segments.iter().filter_map(|s| segment(s[0], s[1])).collect(), colour3(l.colour), l.on_top))
                        .collect()
                })
                .unwrap_or_default();
            let mut crosses: [Vec<Line>; 3] = Default::default();
            if let Some(o) = &v.output {
                for p in o.problems.iter().filter(|p| v.problem_marks.shows(p.level)) {
                    if let Some(point) = p.point {
                        crosses[mark_index(p.level)].extend(cross(point, CROSS_M * mark_scale(p.level)));
                    }
                }
            }
            (v.orbit, v.bounds(), v.visible_parts(), lines, crosses)
        };
        let [ex, ey, ez] = orbit.eye();
        let eye = Point3::new(ex, ey, ez);
        let target = Point3::new(orbit.target[0], orbit.target[1], orbit.target[2]);
        // `bounds` has a finite radius; the clamp keeps the projection's
        // depth terms finite all the same.
        let radius = bounds.map_or(1.0, super::radius);
        let far = (20.0 * radius).clamp(200.0, 1.0e6);
        let projection = cgmath::perspective(cgmath::Deg(FOV_DEG), view.w / view.h.max(1.0), NEAR, far);
        let vp = projection * Matrix4::look_at_rh(eye, target, Vector3::unit_y());

        // A 1 m floor grid at y = 0, as large as what is shown.
        let extent = (radius * 1.5).clamp(10.0, 100.0).ceil();
        let mut grid = Vec::new();
        let n = (extent * 2.0) as i32;
        for i in 0..=n {
            let t = -extent + i as f32;
            grid.push(Line::new(Point3::new(t, 0.0, -extent), Vector3::unit_z(), extent * 2.0));
            grid.push(Line::new(Point3::new(-extent, 0.0, t), Vector3::unit_x(), extent * 2.0));
        }
        LineRenderer::render_lines(&vp, &grid, Vector3::new(0.16, 0.17, 0.2), false);

        let lighting = Lighting::preview(Vector3::new(3.0, 5.0, 4.0), eye);
        MODEL.with(|m| {
            if let Some((_, model)) = m.borrow().as_ref() {
                if !opaque.is_empty() {
                    model.render_meshes(&opaque, None, &lighting, &Matrix4::identity(), &vp);
                }
                for (opacity, names) in &faded {
                    model.render_faded_meshes(Some(names), *opacity as f32 / 255.0, true, &lighting, &Matrix4::identity(), &vp);
                }
            }
        });
        for (segments, colour, on_top) in &lines {
            LineRenderer::render_lines(&vp, segments, *colour, *on_top);
        }
        for level in MARK_ORDER {
            let crosses = &crosses[mark_index(level)];
            if !crosses.is_empty() {
                LineRenderer::render_lines(&vp, crosses, mark_colour(level), true);
            }
        }
    }
}

/// The model of `output`'s parts, each drawn as `paint` says.
fn make_model(output: &ViewerOutput, resolved: &materials::Resolved) -> Option<Model> {
    let parts: Vec<(&str, &generated::MeshPart)> = output.parts.iter().map(|p| (p.name.as_str(), &p.mesh)).collect();
    if parts.iter().all(|(_, mesh)| mesh.is_empty()) {
        return None;
    }
    let mut model = match generated::build_model(&parts) {
        Ok(model) => model,
        Err(e) => {
            log::warn!("viewer: {e}");
            return None;
        }
    };
    paint(&mut model, output, resolved);
    Some(model)
}

/// Draw each part of `model` (its material is named as the part) with the
/// material asset its path resolved to, built by the same loader as every
/// model's material slots (`material_for_asset`: cached by the asset's
/// revision, textures shared); the material's own UV scale sets how its
/// textures repeat over the parts' metre UVs. A part without a material,
/// or whose material did not resolve or cannot be built, gets its colour.
/// The opacity of see-through parts is applied when they are drawn.
fn paint(model: &mut Model, output: &ViewerOutput, resolved: &materials::Resolved) {
    model.reset_materials();
    let parts: std::collections::HashMap<&str, &ferrite::core::viewer::ViewerPart> =
        output.parts.iter().map(|p| (p.name.as_str(), p)).collect();
    // Material 0 is the loader's default material; the parts' follow.
    for i in 1..model.materials().len() {
        let Some(name) = model.material_name_at(i) else { continue };
        let Some(part) = parts.get(name.as_str()) else { continue };
        let material = materials::asset_of(part, resolved).and_then(|id| material_asset::material_for_asset(id, None));
        match material {
            Some(material) => model.set_material(i, material),
            None => model.set_material_color(i, material_colour(part.colour)),
        }
    }
}

fn colour3(c: [u8; 3]) -> Vector3<f32> {
    let [r, g, b] = material_colour(c);
    Vector3::new(r, g, b)
}

/// A line from `a` to `b`; `None` for one of no length.
fn segment(a: [f32; 3], b: [f32; 3]) -> Option<Line> {
    let d = Vector3::new(b[0] - a[0], b[1] - a[1], b[2] - a[2]);
    let length = d.magnitude();
    (length > 1e-6 && length.is_finite()).then(|| Line::new(Point3::new(a[0], a[1], a[2]), d / length, length))
}

/// A small cross of three lines at `p`.
/// Half the size of the 3D cross that marks a problem, metres.
const CROSS_M: f32 = 0.25;

/// Problem marks are drawn notes first, errors last (on top).
const MARK_ORDER: [ProblemLevel; 3] = [ProblemLevel::Note, ProblemLevel::Warning, ProblemLevel::Error];

/// Where a level's crosses are kept.
fn mark_index(level: ProblemLevel) -> usize {
    match level {
        ProblemLevel::Error => 0,
        ProblemLevel::Warning => 1,
        ProblemLevel::Note => 2,
    }
}

/// Errors red, warnings amber, notes a dim grey.
fn mark_colour(level: ProblemLevel) -> Vector3<f32> {
    match level {
        ProblemLevel::Error => Vector3::new(0.95, 0.3, 0.3),
        ProblemLevel::Warning => Vector3::new(0.95, 0.7, 0.25),
        ProblemLevel::Note => Vector3::new(0.55, 0.58, 0.64),
    }
}

/// Notes get smaller crosses than warnings and errors.
fn mark_scale(level: ProblemLevel) -> f32 {
    if level == ProblemLevel::Note {
        0.6
    } else {
        1.0
    }
}

/// Three lines through `p`, `h` metres to each side.
fn cross(p: [f32; 3], h: f32) -> Vec<Line> {
    [[h, 0.0, 0.0], [0.0, h, 0.0], [0.0, 0.0, h]]
        .into_iter()
        .filter_map(|[x, y, z]| segment([p[0] - x, p[1] - y, p[2] - z], [p[0] + x, p[1] + y, p[2] + z]))
        .collect()
}

impl UIElement for ViewerView {
    fn update(&mut self, scene: &mut Scene) {
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| ferrite::core::material::on_release(release));
        let r = self.rect();
        self.size = Size::new(r.w, r.h);
        self.header.set_position(Position::new(r.x, r.y, Z));
        self.header.set_size(Size::new(r.w, HEADER_HEIGHT));
        self.update_tabs();
        self.update_model();
        let (title, tab) = {
            let s = self.state.borrow();
            let v = &s.viewer;
            let title = match (v.message, v.name.is_empty()) {
                (Some(message), _) => message.text(&v.name),
                (None, true) => tr!("viewer.title").to_string(),
                (None, false) => format!("{}   ·   {} {}", v.name, tr!("viewer.seed"), v.seed),
            };
            (title, v.shown_tab())
        };
        // Back at the left, the title after it, then the tabs; Fit at the
        // right.
        let by = r.y + (HEADER_HEIGHT - 24.0) * 0.5;
        self.back.set_offset(Offset { x: r.x + 8.0, y: by });
        let title_x = r.x + 8.0 + self.back.get_size().width + 10.0;
        self.title.set_content(&title);
        self.title.prepare_render_at(Position::new(title_x, r.y + theme::center_y(&self.title, HEADER_HEIGHT), Z + 1.0));
        let mut bx = title_x + self.title.measure_width() + 16.0;
        for button in &mut self.tabs {
            button.set_offset(Offset { x: bx, y: by });
            bx += button.get_size().width + 4.0;
        }
        let fit_w = self.fit.get_size().width;
        self.fit.set_offset(Offset { x: r.x + r.w - 8.0 - fit_w, y: by });
        self.hint.set_content(match &tab {
            Tab::View3d => tr!("viewer.hint.3d"),
            Tab::Page(_) => tr!("viewer.hint.page"),
        });
        let v = self.view_rect();
        self.hint.prepare_render_at(Position::new(v.x + 8.0, v.y + v.h + 3.0, Z + 1.0));
        if matches!(tab, Tab::Page(_)) {
            self.update_page(v);
        }
        for button in self.widgets_mut() {
            button.update(scene);
        }
    }

    fn render(&self) {
        let view = self.view_rect();
        if view.w < 8.0 || view.h < 8.0 {
            return;
        }
        let (window_w, window_h, tab) = {
            let s = self.state.borrow();
            (s.layout.window_w, s.layout.window_h, s.viewer.shown_tab())
        };
        let gl = [view.x as i32, (window_h - view.y - view.h) as i32, view.w as i32, view.h as i32];
        let bg = theme::BG_FIELD;
        ferrite::core::gfx::begin_region(
            ferrite::core::gfx::Rect::new(gl[0], gl[1], gl[2].max(0) as u32, gl[3].max(0) as u32),
            [bg.0, bg.1, bg.2, 1.0],
        );
        if tab == Tab::View3d {
            self.render_3d(view);
        }
        ferrite::core::gfx::end_region(ferrite::core::gfx::Rect::sized(window_w as u32, window_h as u32));
        if tab != Tab::View3d {
            self.render_page((window_w, window_h));
        }
    }

    fn render_overlay(&self) {
        self.header.render();
        self.title.render();
        self.hint.render();
        for button in self.widgets() {
            button.render();
        }
    }

    fn handle_events(&mut self, scene: &mut Scene, window: &mut glfw::Window, glfw: &mut Glfw, event: &WindowEvent) -> bool {
        for button in self.widgets_mut() {
            if button.handle_events(scene, window, glfw, event) && !matches!(event, WindowEvent::CursorPos(..)) {
                return true;
            }
        }
        let view = self.view_rect();
        let page = self.state.borrow().viewer.shown_tab() != Tab::View3d;
        match event {
            WindowEvent::MouseButton(button, Action::Press, modifiers) => {
                let (x, y) = window.get_cursor_pos();
                if !view.contains(x as f32, y as f32) {
                    return false;
                }
                let kind = match button {
                    MouseButton::Button1 if !modifiers.contains(Modifiers::Shift) => Drag::Turn,
                    MouseButton::Button1 | MouseButton::Button2 | MouseButton::Button3 => Drag::Move,
                    _ => return true,
                };
                self.drag = Some(Dragging { kind, button: *button, at: (x as f32, y as f32) });
                true
            }
            // The release that ends a drag begun here, wherever it is.
            WindowEvent::MouseButton(_, Action::Release, _) => self.drag.take().is_some(),
            WindowEvent::CursorPos(x, y) => {
                let held = self.drag.is_some_and(|d| window.get_mouse_button(d.button) == Action::Press);
                let Some((kind, dx, dy)) = follow_drag(&mut self.drag, held, (*x as f32, *y as f32)) else {
                    return false;
                };
                let mut state = self.state.borrow_mut();
                if page {
                    // Any drag pans a page.
                    state.viewer.page_view = page::panned(state.viewer.page_view, dx, dy);
                    return true;
                }
                let orbit = &mut state.viewer.orbit;
                match kind {
                    Drag::Turn => {
                        // The thing follows the mouse.
                        orbit.yaw_deg -= dx * YAW_PER_PX;
                        orbit.pitch_deg += dy * PITCH_PER_PX;
                    }
                    Drag::Move => {
                        // The point under the cursor stays under it (at the
                        // target's depth).
                        let metres_per_px = 2.0 * orbit.distance * (FOV_DEG.to_radians() * 0.5).tan() / view.h.max(1.0);
                        let [ex, ey, ez] = orbit.eye();
                        let forward = (Vector3::from(orbit.target) - Vector3::new(ex, ey, ez)).normalize();
                        let right = forward.cross(Vector3::unit_y()).normalize();
                        let up = right.cross(forward);
                        let shift = (-right * dx + up * dy) * metres_per_px;
                        orbit.target = (Vector3::from(orbit.target) + shift).into();
                    }
                }
                *orbit = orbit.sanitized();
                true
            }
            WindowEvent::Scroll(_, dy) => {
                let (x, y) = window.get_cursor_pos();
                if !view.contains(x as f32, y as f32) {
                    return false;
                }
                let mut state = self.state.borrow_mut();
                if page {
                    let v = &mut state.viewer;
                    v.page_view = page::zoomed(v.page_view, view, [x as f32, y as f32], *dy as f32);
                } else {
                    let orbit = &mut state.viewer.orbit;
                    orbit.distance *= ZOOM_STEP.powf(*dy as f32);
                    *orbit = orbit.sanitized();
                }
                true
            }
            _ => false,
        }
    }

    fn add_child(&mut self, _child: Box<dyn UIElement>) {}
    fn add_child_to(&mut self, _p: UIElementHandle, _c: Box<dyn UIElement>) {}
    fn contains_child(&self, _h: &UIElementHandle) -> bool {
        false
    }
    fn get_child(&self, _h: &UIElementHandle) -> Option<&Box<dyn UIElement>> {
        None
    }
    fn get_child_mut(&mut self, _h: &UIElementHandle) -> Option<&mut Box<dyn UIElement>> {
        None
    }
    fn get_handle(&self) -> &UIElementHandle {
        &self.handle
    }
    fn get_offset(&self) -> &Offset {
        &self.offset
    }
    fn set_offset(&mut self, offset: Offset) {
        self.offset = offset;
    }
    fn get_size(&self) -> &Size {
        &self.size
    }
    fn set_z_index(&mut self, z: f32) {
        self.header.set_z_index(z);
    }
}

/// Free the model while the context is alive.
pub fn release() {
    let _ = MODEL.try_with(|m| m.borrow_mut().take());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_go_to_the_model_as_zero_to_one() {
        assert_eq!(material_colour([128, 128, 128]), [128.0 / 255.0; 3]);
        assert_eq!(material_colour([255, 0, 128]), [1.0, 0.0, 128.0 / 255.0]);
    }

    #[test]
    fn a_drag_whose_button_was_released_elsewhere_ends_at_the_next_move() {
        let mut drag = Some(Dragging { kind: Drag::Turn, button: MouseButton::Button1, at: (10.0, 10.0) });
        assert!(follow_drag(&mut drag, true, (15.0, 8.0)) == Some((Drag::Turn, 5.0, -2.0)));
        assert_eq!(drag.unwrap().at, (15.0, 8.0));
        // The release went to the parameter column: the next move turns
        // nothing and is not taken.
        assert!(follow_drag(&mut drag, false, (40.0, 8.0)).is_none());
        assert!(drag.is_none());
        assert!(follow_drag(&mut drag, true, (50.0, 8.0)).is_none());
    }

    #[test]
    fn back_to_scene_leaves_the_viewer_as_escape_does() {
        let state = crate::editor::EditorState::new();
        back_to_scene(&state);
        let commands = &state.borrow().commands;
        assert_eq!(commands.len(), 1);
        assert!(matches!(commands[0], Command::CloseViewer));
    }

    #[test]
    fn a_segment_of_no_length_is_left_out() {
        assert!(segment([1.0, 2.0, 3.0], [1.0, 2.0, 3.0]).is_none());
        let line = segment([0.0; 3], [0.0, 2.0, 0.0]).unwrap();
        assert_eq!(line.length, 2.0);
        assert_eq!(cross([0.0; 3], CROSS_M).len(), 3);
    }
}
