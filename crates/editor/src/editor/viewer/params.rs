//! The viewer workspace's left column: which viewer, the seed, the
//! viewer's parameters (`Viewer::properties`), its layers, the check over
//! many seeds, the output's numbers and its problems.
//!
//! The column is made of parts (`Part`), each in its own `Slot`. A part's
//! rows are made again only when its own shape changes (another viewer,
//! other property names or options, other layers, other stat names,
//! another problem count, a check started or finished), and not while the
//! focused field is in it; the other parts stay as they are. Values are
//! synced every frame. So typing a seed whose build has another number of
//! problems keeps the seed field focused (its next digits are typed, not
//! taken as layer keys), and stepping seeds keeps the scroll position.
//! Only another width makes the whole column again.

use std::{cell::RefCell, rc::Rc};

use ferrite::core::{
    entity::component::{Property, PropertyValue},
    primitives::{Offset, Position, Size},
    renderer::text::icons,
    scene::Scene,
    utils::DataSource,
    viewer::ProblemLevel,
};
use ferrite_ui::ui::{
    element_handle::UIElementHandle,
    focus,
    elements::{
        button::{Button, ButtonStyle},
        dropdown::Dropdown,
        label::Label,
        panel::Panel,
        scroll::ScrollArea,
        section::Section,
    },
    theme, UIElement, UI,
};
use glfw::{Glfw, WindowEvent};

use super::{
    super::{
        field_row::{FieldRow, LABEL_COLUMN},
        layout::Rect,
        send, Command, Shared,
    },
    bridge::{parse_seed_text, MAX_CHECK},
    Check, ProblemMarks, SeedStep, ViewerState,
};

/// Seeds a check runs unless the user says otherwise.
const DEFAULT_CHECK_COUNT: i64 = 500;
/// The height of a row of text in the lists.
const LINE_HEIGHT: f32 = 20.0;
/// The name column of the Numbers and range rows: stat names are longer
/// than the parameters'.
const NUMBER_COLUMN: f32 = 140.0;
/// The width the count field leaves for the Check / Stop button beside it.
const CHECK_BUTTON_W: f32 = 64.0;
/// The space between rows of a `Section`, kept between the result rows.
const SECTION_GAP: f32 = 6.0;

/// One parameter's widget source and the value last written to it.
enum Field {
    Float { source: DataSource<f32>, last: f32 },
    Int { source: DataSource<i64>, last: i64 },
    Bool { source: DataSource<bool>, last: bool },
    Text { source: DataSource<String>, last: String },
    Choice { source: DataSource<u32>, last: u32, options: Vec<String> },
}

struct Binding {
    name: String,
    field: Field,
}

/// A row's shape: what makes the rows be made again when it changes.
#[derive(Clone, PartialEq)]
struct RowShape {
    name: String,
    kind: u8,
    read_only: bool,
    action: bool,
    range: Option<(f32, f32)>,
    options: Option<Vec<String>>,
}

impl RowShape {
    fn of(p: &Property) -> Self {
        let kind = match p.value {
            PropertyValue::Float(_) => 0,
            PropertyValue::Int(_) => 1,
            PropertyValue::Bool(_) => 2,
            PropertyValue::Text(_) => 3,
        };
        Self {
            name: p.name.to_string(),
            kind,
            read_only: p.read_only,
            action: p.action,
            range: p.range,
            options: p.options.clone(),
        }
    }
}

/// What the parts' rows were made for.
#[derive(Clone, PartialEq)]
struct BuiltFor {
    viewers: Vec<String>,
    viewer: String,
    rows: Vec<RowShape>,
    layers: Vec<String>,
    stats: Vec<String>,
    problems: usize,
    /// The check's serial (one per start, so a check that started and
    /// ended between two frames is a new one), whether it runs, and when
    /// it does not, how far it came: the result rows change only with
    /// these.
    check: Option<(u64, bool, u32)>,
}

/// The parts of the column, top to bottom, each made again on its own.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    /// The viewer dropdown and the seed.
    Top,
    Parameters,
    Layers,
    /// Check or Stop, beside the count field (which is never made again).
    CheckButton,
    /// The check's progress or its result rows.
    CheckResults,
    Numbers,
    Problems,
}

impl Part {
    const ALL: [Part; 7] =
        [Part::Top, Part::Parameters, Part::Layers, Part::CheckButton, Part::CheckResults, Part::Numbers, Part::Problems];

    /// Whether rows made for `a` show `b` as well.
    fn same(self, a: &BuiltFor, b: &BuiltFor) -> bool {
        match self {
            Part::Top => a.viewers == b.viewers && a.viewer == b.viewer,
            Part::Parameters => a.viewer == b.viewer && a.rows == b.rows,
            Part::Layers => a.viewer == b.viewer && a.layers == b.layers,
            Part::CheckButton => a.check.map(|c| c.1) == b.check.map(|c| c.1),
            Part::CheckResults => a.check == b.check,
            Part::Numbers => a.stats == b.stats,
            Part::Problems => a.problems == b.problems,
        }
    }
}

/// The parts to make again for `wanted`: those whose shape changed since
/// they were made (`built`, by `Part::ALL` index), except a part that holds
/// the focused field (`focused`): it waits until the field lets go, so a
/// rebuild never happens under the user's typing.
fn stale_parts(built: &[Option<BuiltFor>], wanted: &BuiltFor, focused: impl Fn(Part) -> bool) -> Vec<Part> {
    Part::ALL
        .into_iter()
        .enumerate()
        .filter(|(i, part)| !built[*i].as_ref().is_some_and(|b| part.same(b, wanted)))
        .map(|(_, part)| part)
        .filter(|part| !focused(*part))
        .collect()
}

pub struct ViewerParams {
    handle: UIElementHandle,
    state: Shared,
    panel: Panel,
    body: ScrollArea,
    /// Per part (by `Part::ALL` index): its slot's handle and where new
    /// rows are handed to it. Empty while the column shows "no viewers".
    slots: Vec<(UIElementHandle, Incoming)>,
    bindings: Vec<Binding>,
    /// The viewer dropdown's index and the names it lists.
    viewer_choice: Option<(DataSource<u32>, u32, Vec<String>)>,
    /// The seed field, the text last seen in it and the seed it showed.
    seed_text: DataSource<String>,
    seed_last: (String, u64),
    /// Per layer: its checkbox and the value last written to it.
    layer_boxes: Vec<(String, DataSource<bool>, bool)>,
    /// The problem marks dropdown's index and the index last written to it.
    marks_choice: Option<(DataSource<u32>, u32)>,
    /// How many seeds the next check runs (kept across rebuilds).
    check_count: DataSource<i64>,
    /// The check's progress line while it runs.
    check_progress: DataSource<String>,
    /// The values of the Numbers rows: one per stat, then build, model and
    /// triangles.
    numbers: Vec<DataSource<String>>,
    /// The width and the "no viewers" state the column was made for.
    frame: Option<(i32, bool)>,
    /// Per part (by `Part::ALL` index), what its rows were made for.
    built: Vec<Option<BuiltFor>>,
}

fn round3(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

fn small_button(label: &str, icon: Option<&str>, tooltip: &str, on_click: Box<dyn Fn(&mut Scene)>) -> Box<Button> {
    let mut button = Button::new(Position::default(), Size::new(10.0, 24.0), on_click);
    button.set_style(ButtonStyle::Secondary);
    if let Some(icon) = icon {
        button.set_icon(icon);
    }
    if !label.is_empty() {
        button.set_label(label);
    }
    button.set_tooltip(tooltip);
    button.fit(24.0);
    Box::new(button)
}

impl ViewerParams {
    pub fn new(state: Shared) -> Self {
        let mut panel = Panel::new(tr!("viewer.title").into(), Position::default(), Size::new(330.0, 400.0));
        panel.set_movable(false);
        panel.set_fixed_size(true);
        panel.set_flat(true);
        let mut body = ScrollArea::new(Position::default(), Size::new(320.0, 300.0));
        body.set_gap(4.0);
        Self {
            handle: UIElementHandle::new(),
            state,
            panel,
            body,
            bindings: Vec::new(),
            viewer_choice: None,
            seed_text: DataSource::new(String::new()),
            seed_last: (String::new(), 0),
            layer_boxes: Vec::new(),
            marks_choice: None,
            check_count: DataSource::new(DEFAULT_CHECK_COUNT),
            check_progress: DataSource::new(String::new()),
            numbers: Vec::new(),
            frame: None,
            built: vec![None; Part::ALL.len()],
            slots: Vec::new(),
        }
    }

    /// Hierarchy and inspector together, as the asset workspace uses them.
    fn rect(&self) -> Rect {
        let s = self.state.borrow();
        let (h, i) = (s.layout.hierarchy, s.layout.inspector);
        Rect { x: h.x.min(i.x), y: h.y.min(i.y), w: h.w.max(i.w), h: (i.y + i.h).max(h.y + h.h) - h.y.min(i.y) }
    }

    fn wanted(&self) -> BuiltFor {
        let s = self.state.borrow();
        let v = &s.viewer;
        BuiltFor {
            viewers: v.names(),
            viewer: v.name.clone(),
            rows: v.properties().iter().map(RowShape::of).collect(),
            layers: v.layer_names(),
            stats: v.output.as_ref().map_or(Vec::new(), |o| o.stats.iter().map(|s| s.name.clone()).collect()),
            problems: v.output.as_ref().map_or(0, |o| o.problems.len()),
            check: v.check.as_ref().map(|c| (c.serial, c.running, if c.running { 0 } else { c.done })),
        }
    }

    fn width(&self) -> f32 {
        (self.rect().w - 24.0).max(220.0)
    }

    fn value_w(&self) -> f32 {
        self.width() - LABEL_COLUMN - 16.0
    }

    /// Make the column again: a slot per part (filled by `fill`), the
    /// check's section with its count field around two of them; or the
    /// line that says the scripts offer no viewers.
    fn rebuild_frame(&mut self, nothing: bool) {
        self.body.clear();
        self.slots.clear();
        self.built = vec![None; Part::ALL.len()];
        self.bindings.clear();
        self.layer_boxes.clear();
        self.numbers.clear();
        self.viewer_choice = None;
        if nothing {
            self.body.add_child(Box::new(Label::muted(tr!("viewer.none"), theme::FONT_SIZE)));
            self.body.set_z_index(2.0);
            return;
        }
        // The scroll area orders its children by handle, that is by when
        // they were made: everything is made top to bottom.
        let mut check: Option<Section> = None;
        let mut button: Option<Box<dyn UIElement>> = None;
        for part in Part::ALL {
            if part == Part::CheckButton {
                check = Some(Section::new(tr!("viewer.section.check"), Some(icons::CHECK), self.width()));
            }
            let (slot, incoming) = Slot::new(if part == Part::CheckResults { SECTION_GAP } else { 0.0 });
            self.slots.push((*slot.get_handle(), incoming));
            match (part, check.as_mut()) {
                (Part::CheckButton, _) => button = Some(Box::new(slot)),
                (Part::CheckResults, Some(section)) => {
                    // Count, Check or Stop, then the results.
                    let input_w = (self.value_w() - CHECK_BUTTON_W - 8.0).clamp(60.0, 120.0);
                    let input = UI::input_sized(self.check_count.clone(), Size::new(input_w, 24.0));
                    let mut widgets: Vec<Box<dyn UIElement>> = vec![input];
                    widgets.extend(button.take());
                    section.add_child(Box::new(FieldRow::new(tr!("viewer.check.count"), widgets)));
                    section.add_child(Box::new(slot));
                    if let Some(section) = check.take() {
                        self.body.add_child(Box::new(section));
                    }
                }
                _ => self.body.add_child(Box::new(slot)),
            }
        }
        self.body.set_z_index(2.0);
    }

    /// Hand `elements` to `part`'s slot.
    fn put(&self, part: Part, elements: Vec<Box<dyn UIElement>>) {
        let index = Part::ALL.iter().position(|p| *p == part).unwrap_or(0);
        if let Some((_, incoming)) = self.slots.get(index) {
            *incoming.borrow_mut() = Some(elements);
        }
    }

    /// Whether the focused field is in `part`'s slot.
    fn holds_focus(&self, part: Part) -> bool {
        let Some(owner) = focus::owner() else {
            return false;
        };
        let index = Part::ALL.iter().position(|p| *p == part).unwrap_or(0);
        self.slots
            .get(index)
            .and_then(|(handle, _)| self.body.get_child(handle))
            .is_some_and(|slot| slot.contains_child(&owner))
    }

    /// Make `part`'s rows for `built`.
    fn fill(&mut self, part: Part, built: &BuiltFor) {
        let elements = match part {
            Part::Top => vec![self.top_section(built)],
            Part::Parameters => self.parameters_section(),
            Part::Layers => self.layers_section(built),
            Part::CheckButton => vec![self.check_button()],
            Part::CheckResults => self.check_results(),
            Part::Numbers => vec![self.numbers_section(built)],
            Part::Problems => vec![self.problems_section(built)],
        };
        self.put(part, elements);
    }

    /// Which viewer and the seed.
    fn top_section(&mut self, built: &BuiltFor) -> Box<dyn UIElement> {
        let value_w = self.value_w();
        let mut section = Section::new(tr!("viewer.section.viewer"), Some(icons::EYE), self.width());
        self.viewer_choice = None;
        if built.viewers.len() > 1 {
            let index = built.viewers.iter().position(|n| *n == built.viewer).unwrap_or(0) as u32;
            let source = DataSource::new(index);
            let dropdown = Dropdown::new(Position::default(), Size::new(value_w, 24.0), built.viewers.clone(), source.clone());
            section.add_child(Box::new(FieldRow::new(tr!("viewer.title"), vec![Box::new(dropdown)])));
            self.viewer_choice = Some((source, index, built.viewers.clone()));
        }
        let step = |step: fn() -> SeedStep| {
            let state = self.state.clone();
            Box::new(move |_: &mut Scene| state.borrow_mut().viewer.step_seed(step())) as Box<dyn Fn(&mut Scene)>
        };
        let previous = small_button("<", None, tr!("viewer.seed.previous_tip"), step(|| SeedStep::Previous));
        let next = small_button(">", None, tr!("viewer.seed.next_tip"), step(|| SeedStep::Next));
        let random = small_button("", Some(icons::SPARKLES), tr!("viewer.seed.random_tip"), step(|| SeedStep::Random));
        let buttons_w = previous.get_size().width + next.get_size().width + random.get_size().width + 12.0;
        let seed = self.state.borrow().viewer.seed;
        self.seed_text = DataSource::new(seed.to_string());
        self.seed_last = (seed.to_string(), seed);
        let input = UI::input_sized(self.seed_text.clone(), Size::new((value_w - buttons_w).max(60.0), 24.0));
        section.add_child(Box::new(FieldRow::new(tr!("viewer.seed"), vec![previous, input, next, random])));
        Box::new(section)
    }

    /// The viewer's parameters; nothing when it has none.
    fn parameters_section(&mut self) -> Vec<Box<dyn UIElement>> {
        self.bindings.clear();
        let properties = self.state.borrow().viewer.properties();
        if properties.is_empty() {
            return Vec::new();
        }
        let value_w = self.value_w();
        let mut section = Section::new(tr!("viewer.section.parameters"), Some(icons::SLIDERS), self.width());
        for property in properties {
            section.add_child(self.add_property(property, value_w));
        }
        vec![Box::new(section)]
    }

    /// Which problems are marked (a dropdown, first: it holds for the next
    /// seed's problems too, so it is there with or without problems), then
    /// the output's layers.
    fn layers_section(&mut self, built: &BuiltFor) -> Vec<Box<dyn UIElement>> {
        self.layer_boxes.clear();
        self.marks_choice = None;
        if built.viewer.is_empty() {
            return Vec::new();
        }
        let mut section = Section::new(tr!("viewer.section.layers"), Some(icons::LAYERS), self.width());
        let marks = self.state.borrow().viewer.problem_marks;
        let index = marks_index(marks);
        let source = DataSource::new(index);
        let options = ProblemMarks::ALL.iter().map(|m| marks_label(*m).to_string()).collect();
        let dropdown = Dropdown::new(Position::default(), Size::new(self.value_w(), 24.0), options, source.clone());
        section.add_child(Box::new(FieldRow::new(tr!("viewer.problem_marks"), vec![Box::new(dropdown)])));
        self.marks_choice = Some((source, index));
        for name in &built.layers {
            let shown = self.state.borrow().viewer.layer_shown(name);
            let source = DataSource::new(shown);
            section.add_child(Box::new(FieldRow::new(name, vec![UI::checkbox(source.clone())])));
            self.layer_boxes.push((name.clone(), source, shown));
        }
        vec![Box::new(section)]
    }

    /// Check, or Stop while a check runs.
    fn check_button(&self) -> Box<dyn UIElement> {
        let running = self.state.borrow().viewer.check.as_ref().is_some_and(|c| c.running);
        let state = self.state.clone();
        let count = self.check_count.clone();
        let mut button = Button::new(
            Position::default(),
            Size::new(CHECK_BUTTON_W, 24.0),
            Box::new(move |_| {
                let mut s = state.borrow_mut();
                let v = &mut s.viewer;
                if v.check.as_ref().is_some_and(|c| c.running) {
                    v.stop_check();
                } else {
                    let count = count.read().clamp(1, i64::from(MAX_CHECK)) as u32;
                    let from = v.seed;
                    v.start_check(from, count);
                }
            }),
        );
        button.set_style(if running { ButtonStyle::Secondary } else { ButtonStyle::Primary });
        button.set_label(if running { tr!("viewer.check.stop") } else { tr!("viewer.check.run") });
        button.fit(24.0);
        Box::new(button)
    }

    /// The progress line while the check runs, else its result rows.
    fn check_results(&self) -> Vec<Box<dyn UIElement>> {
        let width = self.width();
        let mut rows: Vec<Box<dyn UIElement>> = Vec::new();
        let s = self.state.borrow();
        let Some(check) = &s.viewer.check else {
            return rows;
        };
        if check.running {
            self.check_progress.write(progress(check));
            rows.push(Box::new(Label::bound(self.check_progress.clone(), theme::FONT_SIZE_SMALL + 0.5)));
            return rows;
        }
        for line in result_lines(check) {
            let mut label = Label::new(line, theme::FONT_SIZE_SMALL + 0.5);
            label.set_max_width(Some(width - 16.0));
            if check.failed_total > 0 {
                label.set_color(theme::DANGER);
            }
            rows.push(Box::new(label));
        }
        let text_w = width - 16.0;
        if !check.codes.is_empty() {
            rows.push(Box::new(Label::muted(tr!("viewer.check.codes"), theme::FONT_SIZE_SMALL)));
            for (code, (level, count, seeds)) in &check.codes {
                let first = seeds.first().copied();
                let state = self.state.clone();
                let row = ClickLabel::fixed(
                    format!("{code}: {count}"),
                    level_colour(*level),
                    text_w,
                    Box::new(move || {
                        if let Some(seed) = first {
                            state.borrow_mut().viewer.step_seed(SeedStep::To(seed));
                        }
                    }),
                );
                rows.push(Box::new(row));
            }
        }
        for (seed, error) in &check.failed {
            let seed = *seed;
            let state = self.state.clone();
            let mut button = Button::new(
                Position::default(),
                Size::new(10.0, 22.0),
                Box::new(move |_| state.borrow_mut().viewer.step_seed(SeedStep::To(seed))),
            );
            button.set_style(ButtonStyle::Ghost);
            button.set_label(&cut(&format!("{seed}: {error}"), 48));
            button.set_tooltip(tr!("viewer.check.show_tip"));
            button.fit(22.0);
            rows.push(Box::new(button));
        }
        for (tag, values) in &check.tags {
            let text = values.iter().map(|(value, n)| format!("{value} {n}")).collect::<Vec<_>>().join(", ");
            let mut label = Label::muted(format!("{tag}: {text}"), theme::FONT_SIZE_SMALL);
            label.set_max_width(Some(text_w));
            rows.push(Box::new(label));
        }
        if !check.numbers.is_empty() {
            rows.push(Box::new(Label::muted(tr!("viewer.check.range"), theme::FONT_SIZE_SMALL)));
            for (name, n) in &check.numbers {
                let value = Label::new(format!("{} / {} / {}", number(n.min), number(n.mean()), number(n.max)), theme::FONT_SIZE_SMALL);
                rows.push(Box::new(FieldRow::with_label_width(name, NUMBER_COLUMN, vec![Box::new(value)])));
            }
        }
        rows
    }

    /// The output's stats, then the editor's own rows.
    fn numbers_section(&mut self, built: &BuiltFor) -> Box<dyn UIElement> {
        let width = self.width();
        let mut section = Section::new(tr!("viewer.section.numbers"), Some(icons::GAUGE), width);
        self.numbers.clear();
        let names = built
            .stats
            .iter()
            .map(String::as_str)
            .chain([tr!("viewer.stat.build"), tr!("viewer.stat.model"), tr!("viewer.stat.triangles")]);
        for name in names {
            let source = DataSource::new(String::new());
            let mut label = Label::bound(source.clone(), theme::FONT_SIZE_SMALL + 0.5);
            label.set_max_width(Some((width - NUMBER_COLUMN - 16.0).max(40.0)));
            section.add_child(Box::new(FieldRow::with_label_width(name, NUMBER_COLUMN, vec![Box::new(label)])));
            self.numbers.push(source);
        }
        Box::new(section)
    }

    /// One row per problem; a click on one with a page shows it there.
    fn problems_section(&self, built: &BuiltFor) -> Box<dyn UIElement> {
        let width = self.width();
        let title = tr!("viewer.section.problems", count = built.problems);
        let mut section = Section::new(&title, Some(icons::CIRCLE_ALERT), width);
        if built.problems == 0 {
            section.add_child(Box::new(Label::muted(tr!("viewer.no_problems"), theme::FONT_SIZE_SMALL + 0.5)));
        }
        for index in 0..built.problems {
            section.add_child(Box::new(ClickLabel::problem(self.state.clone(), index, width - 16.0)));
        }
        Box::new(section)
    }

    /// A row for `property`.
    fn add_property(&mut self, property: Property, value_w: f32) -> Box<dyn UIElement> {
        let name = property.name.to_string();
        if property.action {
            let state = self.state.clone();
            let action = name.clone();
            let mut button = Button::new(
                Position::default(),
                Size::new(10.0, 24.0),
                Box::new(move |_| {
                    state.borrow_mut().viewer.set_property(&action, PropertyValue::Bool(true));
                }),
            );
            button.set_style(ButtonStyle::Secondary);
            button.set_label(&name);
            button.fit(24.0);
            return Box::new(FieldRow::new("", vec![Box::new(button)]));
        }
        if property.read_only {
            let mut label = Label::new(display(&property.value), theme::FONT_SIZE_SMALL + 0.5);
            label.set_color(theme::TEXT_MUTED);
            return Box::new(FieldRow::new(&name, vec![Box::new(label)]));
        }
        let (widgets, field): (Vec<Box<dyn UIElement>>, Field) = match &property.value {
            PropertyValue::Float(v) => {
                let source = DataSource::new(round3(*v));
                let widgets: Vec<Box<dyn UIElement>> = match property.range {
                    Some((min, max)) => vec![
                        UI::slider_sized(source.clone(), min, max, Size::new(value_w - 74.0, 20.0)),
                        UI::input_sized(source.clone(), Size::new(66.0, 24.0)),
                    ],
                    None => vec![UI::input_sized(source.clone(), Size::new(value_w.min(140.0), 24.0))],
                };
                (widgets, Field::Float { source, last: round3(*v) })
            }
            PropertyValue::Int(v) => {
                let source = DataSource::new(*v);
                (vec![UI::input_sized(source.clone(), Size::new(value_w.min(140.0), 24.0))], Field::Int { source, last: *v })
            }
            PropertyValue::Bool(v) => {
                let source = DataSource::new(*v);
                (vec![UI::checkbox(source.clone())], Field::Bool { source, last: *v })
            }
            PropertyValue::Text(v) if property.options.is_some() => {
                let options = property.options.clone().unwrap_or_default();
                let index = options.iter().position(|o| o == v).unwrap_or(0) as u32;
                let source = DataSource::new(index);
                let dropdown = Dropdown::new(Position::default(), Size::new(value_w, 24.0), options.clone(), source.clone());
                (vec![Box::new(dropdown)], Field::Choice { source, last: index, options })
            }
            PropertyValue::Text(v) => {
                let source = DataSource::new(v.clone());
                (vec![UI::input_sized(source.clone(), Size::new(value_w, 24.0))], Field::Text { source, last: v.clone() })
            }
        };
        self.bindings.push(Binding { name: name.clone(), field });
        Box::new(FieldRow::new(&name, widgets))
    }

    /// Hand what was typed or picked to the viewer; show what it holds now
    /// (a seed step, an MCP request, a preset that reset other rows).
    fn sync(&mut self) {
        // Another viewer picked.
        if let Some((source, last, names)) = &mut self.viewer_choice {
            let index = source.read();
            if index != *last {
                *last = index;
                if let Some(name) = names.get(index as usize) {
                    send(&self.state, Command::OpenViewer(name.clone()));
                }
            }
        }
        let mut state = self.state.borrow_mut();
        let viewer = &mut state.viewer;

        // The seed: typed, or changed elsewhere.
        let text = self.seed_text.read();
        if text != self.seed_last.0 {
            self.seed_last.0 = text.clone();
            if let Some(seed) = parse_seed_text(&text) {
                self.seed_last.1 = seed;
                if seed != viewer.seed {
                    viewer.step_seed(SeedStep::To(seed));
                }
            }
        } else if viewer.seed != self.seed_last.1 {
            let text = viewer.seed.to_string();
            self.seed_text.write(text.clone());
            self.seed_last = (text, viewer.seed);
        }

        // The parameters.
        let current = viewer.properties();
        for binding in &mut self.bindings {
            let typed = match &mut binding.field {
                Field::Float { source, last } => {
                    let v = source.read();
                    ((v - *last).abs() > 1e-6).then(|| {
                        *last = v;
                        PropertyValue::Float(v)
                    })
                }
                Field::Int { source, last } => {
                    let v = source.read();
                    (v != *last).then(|| {
                        *last = v;
                        PropertyValue::Int(v)
                    })
                }
                Field::Bool { source, last } => {
                    let v = source.read();
                    (v != *last).then(|| {
                        *last = v;
                        PropertyValue::Bool(v)
                    })
                }
                Field::Text { source, last } => {
                    let v = source.read();
                    (v != *last).then(|| {
                        *last = v.clone();
                        PropertyValue::Text(v)
                    })
                }
                Field::Choice { source, last, options } => {
                    let v = source.read();
                    (v != *last).then(|| {
                        *last = v;
                        PropertyValue::Text(options.get(v as usize).cloned().unwrap_or_default())
                    })
                }
            };
            if let Some(value) = typed {
                // A refused value is shown as the viewer holds it next frame.
                viewer.set_property(&binding.name, value);
                continue;
            }
            let Some(value) = current.iter().find(|p| p.name == binding.name).map(|p| p.value.clone()) else {
                continue;
            };
            match (&mut binding.field, value) {
                (Field::Float { source, last }, PropertyValue::Float(v)) if (round3(v) - *last).abs() > 1e-6 => {
                    *last = round3(v);
                    source.write(*last);
                }
                (Field::Int { source, last }, PropertyValue::Int(v)) if v != *last => {
                    *last = v;
                    source.write(v);
                }
                (Field::Bool { source, last }, PropertyValue::Bool(v)) if v != *last => {
                    *last = v;
                    source.write(v);
                }
                (Field::Text { source, last }, PropertyValue::Text(v)) if v != *last => {
                    *last = v.clone();
                    source.write(v);
                }
                (Field::Choice { source, last, options }, PropertyValue::Text(v)) => {
                    let index = options.iter().position(|o| *o == v).unwrap_or(0) as u32;
                    if index != *last {
                        *last = index;
                        source.write(index);
                    }
                }
                _ => {}
            }
        }

        // The check's progress and the numbers.
        if let Some(check) = viewer.check.as_ref().filter(|c| c.running) {
            self.check_progress.write(progress(check));
        }
        let values = number_values(viewer);
        for (source, value) in self.numbers.iter().zip(values) {
            if source.read() != value {
                source.write(value);
            }
        }

        // The problem marks.
        if let Some((source, last)) = &mut self.marks_choice {
            let index = source.read();
            if index != *last {
                *last = index;
                viewer.problem_marks = ProblemMarks::ALL.get(index as usize).copied().unwrap_or_default();
            } else {
                let shown = marks_index(viewer.problem_marks);
                if shown != *last {
                    *last = shown;
                    source.write(shown);
                }
            }
        }

        // The layers.
        for (name, source, last) in &mut self.layer_boxes {
            let v = source.read();
            if v != *last {
                *last = v;
                viewer.set_layer(name, v);
            } else {
                let shown = viewer.layer_shown(name);
                if shown != *last {
                    *last = shown;
                    source.write(shown);
                }
            }
        }
    }
}

/// The progress line of a running check.
fn progress(check: &Check) -> String {
    tr!("viewer.check.progress", done = check.done, count = check.count)
}

/// The lines that say how a check that no longer runs ended. A check that
/// stopped early with failures says so and then counts the seeds done.
fn result_lines(check: &Check) -> Vec<String> {
    let ms = format!("{:.0}", check.ms);
    let mut lines = Vec::new();
    let count = if check.stopped() {
        lines.push(tr!("viewer.check.stopped", done = check.done, count = check.count));
        check.done
    } else {
        check.count
    };
    if check.failed_total > 0 {
        lines.push(tr!("viewer.check.failed", failed = check.failed_total, count = count, ms = ms));
    } else if !check.stopped() {
        lines.push(tr!("viewer.check.passed", count = count, ms = ms));
    }
    lines
}

/// The values of the Numbers rows: each stat's text, then build time,
/// model time and triangles.
fn number_values(viewer: &ViewerState) -> Vec<String> {
    let mut values: Vec<String> = viewer.output.as_ref().map_or(Vec::new(), |o| o.stats.iter().map(|s| s.text.clone()).collect());
    values.push(format!("{:.2} ms", viewer.build_ms));
    values.push(viewer.model_ms.map_or("-".into(), |ms| format!("{ms:.2} ms")));
    values.push(viewer.triangles.to_string());
    values
}

/// A number as the check's range shows it: whole numbers without digits
/// after the point, others with up to three.
fn number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else {
        let text = format!("{v:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// `text` cut to `chars` characters with "…".
fn cut(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(chars.saturating_sub(1)).collect();
    cut.push('\u{2026}');
    cut
}

/// The index of `marks` in the problem marks dropdown.
fn marks_index(marks: ProblemMarks) -> u32 {
    ProblemMarks::ALL.iter().position(|m| *m == marks).unwrap_or(0) as u32
}

/// What the problem marks dropdown says for `marks`.
fn marks_label(marks: ProblemMarks) -> &'static str {
    match marks {
        ProblemMarks::All => tr!("viewer.problem_marks.all"),
        ProblemMarks::Warnings => tr!("viewer.problem_marks.warnings"),
        ProblemMarks::Off => tr!("viewer.problem_marks.off"),
    }
}

pub fn level_colour(level: ProblemLevel) -> theme::Color {
    match level {
        ProblemLevel::Error => theme::DANGER,
        ProblemLevel::Warning => theme::WARNING,
        ProblemLevel::Note => theme::TEXT_MUTED,
    }
}

/// A line of text that does something when clicked: a problem (its text
/// read from the output every frame) or a fixed line.
struct ClickLabel {
    handle: UIElementHandle,
    offset: Offset,
    size: Size,
    label: Label,
    /// The text and colour now, if they follow the state.
    read: Option<Box<dyn Fn() -> Option<(String, theme::Color)>>>,
    on_click: Box<dyn Fn()>,
}

impl ClickLabel {
    fn fixed(text: String, colour: theme::Color, width: f32, on_click: Box<dyn Fn()>) -> Self {
        let mut label = Label::new(text, theme::FONT_SIZE_SMALL + 0.5);
        label.set_color(colour);
        label.set_max_width(Some(width));
        Self {
            handle: UIElementHandle::new(),
            offset: Offset::default(),
            size: Size::new(width, LINE_HEIGHT),
            label,
            read: None,
            on_click,
        }
    }

    /// Problem `index` of the output: "code: text" in its level's colour;
    /// a click shows its page centred on its point.
    fn problem(state: super::super::Shared, index: usize, width: f32) -> Self {
        let reader = state.clone();
        let mut row = Self::fixed(
            String::new(),
            theme::TEXT,
            width,
            Box::new(move || {
                state.borrow_mut().viewer.show_problem(index);
            }),
        );
        row.read = Some(Box::new(move || {
            let s = reader.borrow();
            let problem = s.viewer.output.as_ref()?.problems.get(index)?;
            Some((format!("{}: {}", problem.code, problem.text), level_colour(problem.level)))
        }));
        row
    }
}

impl UIElement for ClickLabel {
    fn update(&mut self, scene: &mut Scene) {
        if let Some((text, colour)) = self.read.as_ref().and_then(|read| read()) {
            self.label.set_text(text);
            self.label.set_color(colour);
        }
        self.label.set_offset(Offset { x: self.offset.x + 4.0, y: self.offset.y + 2.0 });
        self.label.update(scene);
    }

    fn render(&self) {
        self.label.render();
    }

    fn handle_events(&mut self, _scene: &mut Scene, window: &mut glfw::Window, _glfw: &mut Glfw, event: &WindowEvent) -> bool {
        if let WindowEvent::MouseButton(glfw::MouseButton::Button1, glfw::Action::Press, _) = event {
            let (x, y) = window.get_cursor_pos();
            let (x, y) = (x as f32, y as f32);
            let o = self.offset;
            if x >= o.x && x < o.x + self.size.width && y >= o.y && y < o.y + self.size.height {
                (self.on_click)();
                return true;
            }
        }
        false
    }

    ferrite_ui::leaf_children_methods!();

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
        self.label.set_z_index(z + 1.0);
    }
}

/// Where `ViewerParams` hands a slot its new elements.
type Incoming = Rc<RefCell<Option<Vec<Box<dyn UIElement>>>>>;

/// A place in the column whose elements are replaced as a whole when its
/// part's shape changes, while the elements around it stay (and with them
/// a focused field). Its elements are stacked top to bottom, `gap` apart;
/// new ones handed in through its `Incoming` take their place on the next
/// update.
struct Slot {
    handle: UIElementHandle,
    offset: Offset,
    size: Size,
    z: f32,
    gap: f32,
    children: Vec<Box<dyn UIElement>>,
    incoming: Incoming,
}

impl Slot {
    fn new(gap: f32) -> (Self, Incoming) {
        let incoming: Incoming = Rc::new(RefCell::new(None));
        let slot = Self {
            handle: UIElementHandle::new(),
            offset: Offset::default(),
            size: Size::new(0.0, 0.0),
            z: 0.0,
            gap,
            children: Vec::new(),
            incoming: incoming.clone(),
        };
        (slot, incoming)
    }

    /// Put the children below each other and measure them.
    fn layout(&mut self) {
        let mut y = self.offset.y;
        let mut width: f32 = 0.0;
        for (i, child) in self.children.iter_mut().enumerate() {
            if i > 0 {
                y += self.gap;
            }
            let target = Offset { x: self.offset.x, y };
            if *child.get_offset() != target {
                child.set_offset(target);
            }
            let size = *child.get_size();
            y += size.height;
            width = width.max(size.width);
        }
        self.size = Size::new(width, y - self.offset.y);
    }
}

impl UIElement for Slot {
    fn update(&mut self, scene: &mut Scene) {
        if let Some(children) = self.incoming.borrow_mut().take() {
            self.children = children;
            for child in &mut self.children {
                child.set_z_index(self.z);
            }
        }
        self.layout();
        for child in &mut self.children {
            child.update(scene);
        }
        // Children measure themselves in their update.
        self.layout();
    }

    fn render(&self) {
        for child in &self.children {
            child.render();
        }
    }

    fn render_overlay(&self) {
        for child in &self.children {
            child.render_overlay();
        }
    }

    fn handle_events(&mut self, scene: &mut Scene, window: &mut glfw::Window, glfw: &mut Glfw, event: &WindowEvent) -> bool {
        // Every child sees cursor moves (hover); other events stop at the
        // first child that takes them.
        let mut handled = false;
        for child in &mut self.children {
            if child.handle_events(scene, window, glfw, event) {
                handled = true;
                if !matches!(event, WindowEvent::CursorPos(..)) {
                    break;
                }
            }
        }
        handled
    }

    fn add_child(&mut self, child: Box<dyn UIElement>) {
        self.children.push(child);
    }
    fn add_child_to(&mut self, parent: UIElementHandle, child: Box<dyn UIElement>) {
        if let Some(c) = self.children.iter_mut().find(|c| *c.get_handle() == parent || c.contains_child(&parent)) {
            if *c.get_handle() == parent {
                c.add_child(child);
            } else {
                c.add_child_to(parent, child);
            }
        }
    }
    fn contains_child(&self, handle: &UIElementHandle) -> bool {
        self.children.iter().any(|c| c.get_handle() == handle || c.contains_child(handle))
    }
    fn get_child(&self, handle: &UIElementHandle) -> Option<&Box<dyn UIElement>> {
        for c in &self.children {
            if c.get_handle() == handle {
                return Some(c);
            }
            if let Some(found) = c.get_child(handle) {
                return Some(found);
            }
        }
        None
    }
    fn get_child_mut(&mut self, handle: &UIElementHandle) -> Option<&mut Box<dyn UIElement>> {
        for c in &mut self.children {
            if c.get_handle() == handle {
                return Some(c);
            }
            if let Some(found) = c.get_child_mut(handle) {
                return Some(found);
            }
        }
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
        self.z = z;
        for child in &mut self.children {
            child.set_z_index(z);
        }
    }
}

fn display(value: &PropertyValue) -> String {
    match value {
        PropertyValue::Float(v) => format!("{v:.3}"),
        PropertyValue::Int(v) => v.to_string(),
        PropertyValue::Bool(v) => if *v { tr!("common.yes") } else { tr!("common.no") }.into(),
        PropertyValue::Text(v) => v.clone(),
    }
}

impl UIElement for ViewerParams {
    fn update(&mut self, scene: &mut Scene) {
        let rect = self.rect();
        let wanted = self.wanted();
        self.panel.set_size(Size::new(rect.w, rect.h));
        self.panel.set_position(Position::new(rect.x, rect.y, 0.0));
        let header = self.panel.header_height();
        self.body.set_position(Position::new(rect.x + 4.0, rect.y + header + 4.0, 0.0));
        self.body.set_size(Size::new((rect.w - 8.0).max(10.0), (rect.h - header - 8.0).max(10.0)));
        let frame = (rect.w as i32, wanted.viewers.is_empty() && wanted.viewer.is_empty());
        if self.frame != Some(frame) {
            self.rebuild_frame(frame.1);
            self.frame = Some(frame);
        }
        if !frame.1 {
            for part in stale_parts(&self.built, &wanted, |part| self.holds_focus(part)) {
                self.fill(part, &wanted);
                let index = Part::ALL.iter().position(|p| *p == part).unwrap_or(0);
                self.built[index] = Some(wanted.clone());
            }
        }
        self.sync();
        self.panel.update(scene);
        self.body.update(scene);
    }

    fn render(&self) {
        self.panel.render();
        self.body.render();
    }

    fn render_overlay(&self) {
        self.body.render_overlay();
    }

    fn handle_events(&mut self, scene: &mut Scene, window: &mut glfw::Window, glfw: &mut Glfw, event: &WindowEvent) -> bool {
        if self.body.handle_events(scene, window, glfw, event) {
            return true;
        }
        if let WindowEvent::MouseButton(..) | WindowEvent::Scroll(..) = event {
            let (x, y) = window.get_cursor_pos();
            return self.rect().contains(x as f32, y as f32);
        }
        false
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
        self.panel.get_offset()
    }
    fn set_offset(&mut self, _offset: Offset) {}
    fn get_size(&self) -> &Size {
        self.panel.get_size()
    }
    fn set_z_index(&mut self, z: f32) {
        self.panel.set_z_index(z);
        self.body.set_z_index(z + 2.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(problems: usize, check: Option<(u64, bool, u32)>) -> BuiltFor {
        BuiltFor {
            viewers: vec!["Houses".into()],
            viewer: "Houses".into(),
            rows: vec![RowShape {
                name: "width (m)".into(),
                kind: 0,
                read_only: false,
                action: false,
                range: Some((5.0, 9.0)),
                options: None,
            }],
            layers: vec!["Ground".into()],
            stats: vec!["rooms".into()],
            problems,
            check,
        }
    }

    fn all(b: &BuiltFor) -> Vec<Option<BuiltFor>> {
        vec![Some(b.clone()); Part::ALL.len()]
    }

    #[test]
    fn a_new_problem_count_makes_only_the_problems_again() {
        let before = built(0, None);
        // A typed seed whose build has a note: the seed field's part stays.
        assert_eq!(stale_parts(&all(&before), &built(1, None), |_| false), [Part::Problems]);
        assert!(stale_parts(&all(&before), &before, |_| false).is_empty());
        let mut layers = before.clone();
        layers.layers.push("Upper".into());
        assert_eq!(stale_parts(&all(&before), &layers, |_| false), [Part::Layers]);
        let mut viewer = before.clone();
        viewer.viewer = "Boxes".into();
        assert_eq!(stale_parts(&all(&before), &viewer, |_| false), [Part::Top, Part::Parameters, Part::Layers]);
    }

    #[test]
    fn a_part_holding_the_focused_field_waits() {
        let before = built(0, None);
        let mut rows = built(2, None);
        rows.rows[0].range = Some((5.0, 12.0));
        let focused = |part| part == Part::Parameters;
        assert_eq!(stale_parts(&all(&before), &rows, focused), [Part::Problems]);
        // Once the field lets go, it is made again.
        assert_eq!(stale_parts(&all(&before), &rows, |_| false), [Part::Parameters, Part::Problems]);
        // Nothing made yet: every part.
        assert_eq!(stale_parts(&vec![None; Part::ALL.len()], &before, |_| false).len(), Part::ALL.len());
    }

    #[test]
    fn a_check_that_started_and_ended_between_two_frames_is_shown() {
        // The same seeds, done both times: only the serial tells them apart.
        let before = built(0, Some((1, false, 100)));
        let again = built(0, Some((2, false, 100)));
        assert_eq!(stale_parts(&all(&before), &again, |_| false), [Part::CheckResults]);
        // Starting and stopping changes the button too.
        let running = built(0, Some((3, true, 0)));
        assert_eq!(stale_parts(&all(&again), &running, |_| false), [Part::CheckButton, Part::CheckResults]);
    }
}
