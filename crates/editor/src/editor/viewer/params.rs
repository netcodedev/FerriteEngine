//! The viewer workspace's left column: which viewer, the seed, the
//! viewer's parameters (`Viewer::properties`) and its layers.
//!
//! Rows are made again only when their shape changes (another viewer,
//! other property names or options, other layers, another width); values
//! are synced every frame, so stepping seeds keeps the focus and the
//! scroll position.

use ferrite::core::{
    entity::component::{Property, PropertyValue},
    primitives::{Offset, Position, Size},
    renderer::text::icons,
    scene::Scene,
    utils::DataSource,
};
use ferrite_ui::ui::{
    element_handle::UIElementHandle,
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
    bridge::parse_seed_text,
    SeedStep,
};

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

#[derive(Clone, PartialEq)]
struct BuiltFor {
    viewers: Vec<String>,
    viewer: String,
    rows: Vec<RowShape>,
    layers: Vec<String>,
    width: i32,
}

pub struct ViewerParams {
    handle: UIElementHandle,
    state: Shared,
    panel: Panel,
    body: ScrollArea,
    bindings: Vec<Binding>,
    /// The viewer dropdown's index and the names it lists.
    viewer_choice: Option<(DataSource<u32>, u32, Vec<String>)>,
    /// The seed field, the text last seen in it and the seed it showed.
    seed_text: DataSource<String>,
    seed_last: (String, u64),
    /// Per layer: its checkbox and the value last written to it.
    layer_boxes: Vec<(String, DataSource<bool>, bool)>,
    built_for: Option<BuiltFor>,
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
            built_for: None,
        }
    }

    /// Hierarchy and inspector together, as the asset workspace uses them.
    fn rect(&self) -> Rect {
        let s = self.state.borrow();
        let (h, i) = (s.layout.hierarchy, s.layout.inspector);
        Rect { x: h.x.min(i.x), y: h.y.min(i.y), w: h.w.max(i.w), h: (i.y + i.h).max(h.y + h.h) - h.y.min(i.y) }
    }

    fn wanted(&self, width: f32) -> BuiltFor {
        let s = self.state.borrow();
        let v = &s.viewer;
        BuiltFor {
            viewers: v.names(),
            viewer: v.name.clone(),
            rows: v.properties().iter().map(RowShape::of).collect(),
            layers: v.layer_names(),
            width: width as i32,
        }
    }

    fn rebuild(&mut self, built: &BuiltFor) {
        self.body.clear();
        self.bindings.clear();
        self.layer_boxes.clear();
        self.viewer_choice = None;
        let width = (self.rect().w - 24.0).max(220.0);
        let value_w = width - LABEL_COLUMN - 16.0;
        if built.viewers.is_empty() && built.viewer.is_empty() {
            self.body.add_child(Box::new(Label::muted(tr!("viewer.none"), theme::FONT_SIZE)));
            self.body.set_z_index(2.0);
            return;
        }

        // Which viewer and the seed.
        let mut section = Section::new(tr!("viewer.section.viewer"), Some(icons::EYE), width);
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
        self.body.add_child(Box::new(section));

        // The viewer's parameters.
        let properties = self.state.borrow().viewer.properties();
        if !properties.is_empty() {
            let mut section = Section::new(tr!("viewer.section.parameters"), Some(icons::SLIDERS), width);
            for property in properties {
                section.add_child(self.add_property(property, value_w));
            }
            self.body.add_child(Box::new(section));
        }

        // Its layers.
        if !built.layers.is_empty() {
            let mut section = Section::new(tr!("viewer.section.layers"), Some(icons::LAYERS), width);
            for name in &built.layers {
                let shown = self.state.borrow().viewer.layer_shown(name);
                let source = DataSource::new(shown);
                section.add_child(Box::new(FieldRow::new(name, vec![UI::checkbox(source.clone())])));
                self.layer_boxes.push((name.clone(), source, shown));
            }
            self.body.add_child(Box::new(section));
        }
        self.body.set_z_index(2.0);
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
        let wanted = self.wanted(rect.w);
        self.panel.set_size(Size::new(rect.w, rect.h));
        self.panel.set_position(Position::new(rect.x, rect.y, 0.0));
        let header = self.panel.header_height();
        self.body.set_position(Position::new(rect.x + 4.0, rect.y + header + 4.0, 0.0));
        self.body.set_size(Size::new((rect.w - 8.0).max(10.0), (rect.h - header - 8.0).max(10.0)));
        if self.built_for.as_ref() != Some(&wanted) {
            self.rebuild(&wanted);
            self.built_for = Some(wanted);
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
