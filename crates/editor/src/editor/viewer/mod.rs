//! The viewer workspace: what a script's viewer (`ferrite::core::viewer`)
//! shows for its settings and a seed, in 3D and on 2D pages.
//!
//! `ViewerState` is the workspace's data and does all the work that needs
//! no GPU: it builds the viewer's output, checks it before anything is
//! drawn, frames the camera, keeps the user's tab and layer switches,
//! follows script reloads and runs the check over many seeds. The panels
//! (`params`, `view`) only show it and change it.
//!
//! No `ViewerEntry` is kept across frames: an entry holds function
//! pointers into the scripts library that registered it, and a reload
//! installs another library. The state keeps the viewer's name and looks
//! the entry up whenever it needs one (`Source`).

pub mod bridge;
pub mod materials;
pub mod page;
pub mod params;
pub mod session;
pub mod view;

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use ferrite::core::{
    assets::AssetId,
    entity::component::{Property, PropertyValue},
    material, script,
    viewer::{ProblemLevel, ViewerEntry, ViewerOutput, ViewerPage, ViewerProblem, PANIC_CODE},
};

/// The 3D tab's name over MCP (any case); a page may not be called so.
pub const TAB_3D: &str = "3d";

/// The tab the user asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Tab {
    View3d,
    Page(String),
}

impl Tab {
    /// "3d" or the page's name.
    pub fn name(&self) -> &str {
        match self {
            Tab::View3d => TAB_3D,
            Tab::Page(name) => name,
        }
    }
}

/// Which problems are marked with crosses in the 3D view and on pages.
/// The problems list in the panel shows them all whatever this says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ProblemMarks {
    /// Notes, warnings and errors.
    #[default]
    All,
    /// Warnings and errors.
    Warnings,
    Off,
}

impl ProblemMarks {
    /// In the order the panel's dropdown lists them.
    pub const ALL: [ProblemMarks; 3] = [ProblemMarks::All, ProblemMarks::Warnings, ProblemMarks::Off];

    /// The name MCP and the session file use.
    pub fn name(self) -> &'static str {
        match self {
            ProblemMarks::All => "all",
            ProblemMarks::Warnings => "warnings",
            ProblemMarks::Off => "off",
        }
    }

    /// The marks `name` stands for (any case); `None` for another name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name().eq_ignore_ascii_case(name.trim()))
    }

    /// Whether a problem of `level` gets a cross.
    pub fn shows(self, level: ProblemLevel) -> bool {
        match self {
            ProblemMarks::All => true,
            ProblemMarks::Warnings => level != ProblemLevel::Note,
            ProblemMarks::Off => false,
        }
    }
}

/// The 3D view's camera: it looks at `target` from `distance` metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Orbit {
    pub yaw_deg: f32,
    pub pitch_deg: f32,
    pub distance: f32,
    pub target: [f32; 3],
}

/// Pitch is kept within this many degrees of straight up or down, so the
/// camera's up never lines up with its view.
const MAX_PITCH: f32 = 89.0;
const MIN_DISTANCE: f32 = 0.3;
const MAX_DISTANCE: f32 = 500.0;
/// Fit puts the camera this many times the bounds' radius away.
const FIT_DISTANCE: f32 = 3.2;

impl Orbit {
    /// Yaw 35, pitch 25, 10 m from the origin.
    pub fn start() -> Self {
        Self { yaw_deg: 35.0, pitch_deg: 25.0, distance: 10.0, target: [0.0; 3] }
    }

    /// `target + distance * (sin yaw * cos pitch, sin pitch, cos yaw * cos pitch)`:
    /// yaw 0 looks from +z, a positive yaw moves towards +x, a positive
    /// pitch looks down from above.
    pub fn eye(&self) -> [f32; 3] {
        let (yaw, pitch) = (self.yaw_deg.to_radians(), self.pitch_deg.to_radians());
        let d = self.distance;
        [
            self.target[0] + d * yaw.sin() * pitch.cos(),
            self.target[1] + d * pitch.sin(),
            self.target[2] + d * yaw.cos() * pitch.cos(),
        ]
    }

    /// Every value finite (else the start's), pitch within -89..89,
    /// distance within 0.3..500.
    pub fn sanitized(self) -> Self {
        let start = Self::start();
        let or = |v: f32, d: f32| if v.is_finite() { v } else { d };
        Self {
            yaw_deg: or(self.yaw_deg, start.yaw_deg),
            pitch_deg: or(self.pitch_deg, start.pitch_deg).clamp(-MAX_PITCH, MAX_PITCH),
            distance: or(self.distance, start.distance).clamp(MIN_DISTANCE, MAX_DISTANCE),
            target: std::array::from_fn(|i| or(self.target[i], start.target[i])),
        }
    }

    /// Looking at the middle of `bounds` from 3.2 times their radius; yaw
    /// and pitch are kept.
    pub fn fitted(self, bounds: [[f32; 3]; 2]) -> Self {
        let [min, max] = bounds;
        Self {
            target: std::array::from_fn(|i| (min[i] + max[i]) * 0.5),
            distance: FIT_DISTANCE * radius(bounds),
            ..self
        }
        .sanitized()
    }
}

/// Half the diagonal of `bounds`.
fn radius([min, max]: [[f32; 3]; 2]) -> f32 {
    let d: f32 = (0..3).map(|i| (max[i] - min[i]).powi(2)).sum();
    d.sqrt() * 0.5
}

/// A page's view: the point at the view's centre and the zoom.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageView {
    pub centre: [f32; 2],
    pub px_per_m: f32,
}

impl Default for PageView {
    fn default() -> Self {
        Self { centre: [0.0; 2], px_per_m: 40.0 }
    }
}

/// What the header says instead of the viewer's name. Kept as a kind, not
/// as text: the header translates it when it is drawn (the language may
/// change while it is shown) and the MCP tool says it in English.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ViewerMessage {
    /// The scripts no longer offer the open viewer.
    Gone,
    /// The kept settings no longer read as the viewer's: the defaults.
    SettingsReset,
}

impl ViewerMessage {
    /// In the editor's language, for the viewer `name`.
    pub fn text(self, name: &str) -> String {
        match self {
            Self::Gone => tr!("viewer.gone", name = name),
            Self::SettingsReset => tr!("viewer.settings_reset").to_string(),
        }
    }

    /// In English, for the MCP tool.
    pub fn english(self, name: &str) -> String {
        match self {
            Self::Gone => format!("The scripts no longer offer the viewer '{name}'"),
            Self::SettingsReset => "The viewer's settings no longer fit its script: defaults".to_string(),
        }
    }
}

pub enum SeedStep {
    Previous,
    Next,
    By(i64),
    Random,
    To(u64),
}

/// How entries are found and the parts' materials resolved. The editor
/// uses the script registry and the project's asset database; tests give
/// their own, so they do not install into the process-wide ones. These are
/// fn pointers, so a test's generation counters are `thread_local`s (tests
/// run in parallel), not shared statics.
#[derive(Clone, Copy)]
pub struct Source {
    pub find: fn(&str) -> Option<ViewerEntry>,
    pub names: fn() -> Vec<String>,
    pub generation: fn() -> u64,
    /// The material asset a part's material path stands for, or why it is
    /// not used (`materials::resolve`).
    pub material: fn(&str) -> Result<AssetId, String>,
    /// Moves whenever an asset may have changed
    /// (`material::asset::generation`): the materials are resolved again.
    pub assets: fn() -> u64,
}

impl Source {
    /// The viewers of the loaded scripts, the materials of the project.
    pub fn scripts() -> Self {
        Self {
            find: script::viewer,
            names: script::viewer_names,
            generation: script::generation,
            material: materials::resolve,
            assets: material::asset::generation,
        }
    }
}

/// A check of many seeds, run in time slices by `ViewerState::tick`.
pub struct Check {
    /// The settings it runs with (a copy: editing while it runs does not
    /// change it).
    pub settings: String,
    pub from: u64,
    pub count: u32,
    pub done: u32,
    /// False with `done < count`: stopped (by the user, a reload, or a
    /// panic).
    pub running: bool,
    pub failed_total: u32,
    /// The first 200 failing seeds with their first error.
    pub failed: Vec<(u64, String)>,
    /// Per problem code: level, how many seeds had it, the first 20 seeds.
    pub codes: BTreeMap<String, (ProblemLevel, u32, Vec<u64>)>,
    /// Per tag: how many seeds per value.
    pub tags: BTreeMap<String, BTreeMap<String, u32>>,
    /// Per number: its range over the seeds that reported it.
    pub numbers: BTreeMap<String, Spread>,
    pub ms: f32,
    /// Counts the checks started, so a check that started and ended
    /// between two frames is told from the one before it.
    pub serial: u64,
}

/// One number of a check over the seeds that reported it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spread {
    pub min: f64,
    pub sum: f64,
    pub max: f64,
    /// How many seeds reported it: a seed without it (one that panicked)
    /// does not pull the mean down.
    pub seeds: u32,
}

impl Spread {
    pub fn mean(&self) -> f64 {
        self.sum / f64::from(self.seeds.max(1))
    }
}

/// A check keeps this many failing seeds with their error.
const KEPT_FAILURES: usize = 200;
/// And this many seeds per problem code.
const KEPT_SEEDS_PER_CODE: usize = 20;

impl Check {
    /// Whether it stopped before it was done.
    pub fn stopped(&self) -> bool {
        !self.running && self.done < self.count
    }

    /// Count what `check` found for `seed`.
    fn record(&mut self, seed: u64, check: &ferrite::core::viewer::ViewerCheck) {
        self.done += 1;
        if check.failed() {
            self.failed_total += 1;
            if self.failed.len() < KEPT_FAILURES {
                self.failed.push((seed, check.first_error.clone().unwrap_or_default()));
            }
        }
        // Seeds per code, not problems: a seed with three of one counts once.
        let mut seen: Vec<&str> = Vec::new();
        for (level, code) in &check.problems {
            let entry = self.codes.entry(code.clone()).or_insert((*level, 0, Vec::new()));
            // The most severe level the code came with.
            entry.0 = entry.0.min(*level);
            if seen.contains(&code.as_str()) {
                continue;
            }
            seen.push(code);
            entry.1 += 1;
            if entry.2.len() < KEPT_SEEDS_PER_CODE {
                entry.2.push(seed);
            }
        }
        for (tag, value) in &check.tags {
            *self.tags.entry(tag.clone()).or_default().entry(value.clone()).or_default() += 1;
        }
        for (name, value) in &check.numbers {
            let n = self.numbers.entry(name.clone()).or_insert(Spread { min: *value, sum: 0.0, max: *value, seeds: 0 });
            n.min = n.min.min(*value);
            n.sum += *value;
            n.max = n.max.max(*value);
            n.seeds += 1;
        }
    }
}

pub struct ViewerState {
    /// "" until a viewer was opened.
    pub name: String,
    /// RON text per viewer name.
    pub settings: BTreeMap<String, String>,
    pub seed: u64,
    /// The last output, after the editor's check of it: parts and pages it
    /// refused are out, their problems are in.
    pub output: Option<Rc<ViewerOutput>>,
    /// Counts builds: the panels rebuild rows and the model when it moves.
    pub revision: u64,
    /// A setting, the seed or the scripts changed: build when next shown.
    pub dirty: bool,
    /// The tab the user asked for. `shown_tab` is the one drawn.
    pub tab: Tab,
    /// The user's layer switches: per viewer name, by layer name.
    pub layers: BTreeMap<String, BTreeMap<String, bool>>,
    /// Which problems get crosses, for every viewer.
    pub problem_marks: ProblemMarks,
    pub orbit: Orbit,
    pub page_view: PageView,
    /// Fit the page on the next draw (only the panel knows the view's
    /// size). The 3D fit needs no panel and is done at once.
    pub fit_page: bool,
    /// The page's `[min, max]` the page view was last framed for: a page
    /// whose rectangle differs is fitted when it is drawn.
    pub page_fitted: Option<[[f32; 2]; 2]>,
    /// Centre the page view here on the next draw (a problem was clicked).
    pub centre_on: Option<[f32; 2]>,
    pub check: Option<Check>,
    pub build_ms: f32,
    /// Triangles of the output's parts, counted when it is built.
    pub triangles: usize,
    /// Written by the view panel once it has made the model of `revision`:
    /// building and uploading it. `None` until then (the frame has not
    /// come, or the workspace is hidden).
    pub model_ms: Option<f32>,
    /// "gone" or "settings reset", shown in the header.
    pub message: Option<ViewerMessage>,
    /// The material asset each path the output's parts name stands for, or
    /// why it is not used.
    pub materials: materials::Resolved,
    /// Goes up when `materials` was resolved again for the same output (an
    /// asset changed): the view puts the materials on its model again,
    /// without making the model anew.
    pub materials_revision: u64,
    /// The asset generation (`Source::assets`) `materials` was resolved at.
    materials_at: u64,
    /// Where the output's material problems begin: they come last, and are
    /// replaced when the materials are resolved again.
    material_problems_at: usize,
    /// The bounds the 3D camera was last fitted to.
    fitted: Option<[[f32; 3]; 2]>,
    source: Source,
    seen_generation: u64,
    /// The scripts were reloaded and the output is not yet built from the
    /// new ones.
    reloaded: bool,
    /// The camera came from the session file: the first build keeps it
    /// instead of fitting.
    orbit_restored: bool,
    /// Checks started so far (`Check::serial`).
    checks_started: u64,
    /// The open viewer's rows for (name, settings, script generation), or
    /// the panic they gave: the panels ask every frame, and a panicking
    /// script must not log a line each time.
    rows: RefCell<Option<(RowsKey, Result<Vec<Property>, String>)>>,
}

type RowsKey = (String, String, u64);

impl ViewerState {
    pub fn new(source: Source) -> Self {
        Self {
            name: String::new(),
            settings: BTreeMap::new(),
            seed: 0,
            output: None,
            revision: 0,
            dirty: false,
            tab: Tab::View3d,
            layers: BTreeMap::new(),
            problem_marks: ProblemMarks::All,
            orbit: Orbit::start(),
            page_view: PageView::default(),
            fit_page: false,
            page_fitted: None,
            centre_on: None,
            check: None,
            build_ms: 0.0,
            triangles: 0,
            model_ms: None,
            message: None,
            materials: materials::Resolved::new(),
            materials_revision: 0,
            materials_at: (source.assets)(),
            material_problems_at: 0,
            fitted: None,
            source,
            seen_generation: (source.generation)(),
            reloaded: false,
            orbit_restored: false,
            checks_started: 0,
            rows: RefCell::new(None),
        }
    }

    /// The names of the viewers the scripts offer, sorted.
    pub fn names(&self) -> Vec<String> {
        (self.source.names)()
    }

    /// The open viewer's entry, if the scripts offer it.
    fn entry(&self) -> Option<ViewerEntry> {
        if self.name.is_empty() {
            return None;
        }
        (self.source.find)(&self.name)
    }

    /// The open viewer's settings text ("" for its defaults).
    pub fn current_settings(&self) -> &str {
        self.settings.get(&self.name).map_or("", String::as_str)
    }

    /// Show the viewer `name` (its kept settings, else its defaults) and
    /// build it. Opening another viewer than the one shown stops a running
    /// check, sets the tab to 3D and fits the camera.
    pub fn open(&mut self, name: &str) {
        if name != self.name {
            if !self.name.is_empty() {
                // The restored camera was the other viewer's.
                self.orbit_restored = false;
            }
            self.stop_check();
            self.tab = Tab::View3d;
            self.fitted = None;
            self.output = None;
            self.name = name.to_string();
        }
        if !self.settings.contains_key(name) {
            if let Some(entry) = self.entry() {
                self.settings.insert(name.to_string(), entry.defaults());
            }
        }
        self.build_now();
    }

    /// The open viewer's rows; none if it is gone or its script panicked.
    pub fn properties(&self) -> Vec<Property> {
        self.try_properties().unwrap_or_default()
    }

    /// The open viewer's rows, or the panic its script gave for them.
    fn try_properties(&self) -> Result<Vec<Property>, String> {
        let Some(entry) = self.entry() else {
            return Ok(Vec::new());
        };
        let key = (self.name.clone(), self.current_settings().to_string(), (self.source.generation)());
        if let Some((kept, rows)) = self.rows.borrow().as_ref() {
            if *kept == key {
                return rows.clone();
            }
        }
        let rows = entry.try_properties(&key.1);
        *self.rows.borrow_mut() = Some((key, rows.clone()));
        rows
    }

    /// Set the row `name`; false if the viewer refused.
    pub fn set_property(&mut self, name: &str, value: PropertyValue) -> bool {
        let Some(entry) = self.entry() else {
            return false;
        };
        match entry.set_property(self.current_settings(), name, value) {
            Some(settings) => {
                self.settings.insert(self.name.clone(), settings);
                self.dirty = true;
                true
            }
            None => false,
        }
    }

    pub fn step_seed(&mut self, step: SeedStep) {
        self.seed = match step {
            SeedStep::Previous => self.seed.wrapping_sub(1),
            SeedStep::Next => self.seed.wrapping_add(1),
            SeedStep::By(n) => self.seed.wrapping_add_signed(n),
            SeedStep::Random => random_seed(),
            SeedStep::To(seed) => seed,
        };
        self.dirty = true;
    }

    /// Put the camera where it was in the last session; the next build
    /// keeps it instead of fitting.
    pub fn restore_orbit(&mut self, orbit: Orbit) {
        self.orbit = orbit.sanitized();
        self.orbit_restored = true;
    }

    /// The names of the output's pages.
    pub fn page_names(&self) -> Vec<String> {
        self.output.as_ref().map_or(Vec::new(), |o| o.pages.iter().map(|p| p.name.clone()).collect())
    }

    /// `tab` if it is 3D or a page of the output; else the first page; else
    /// 3D.
    pub fn shown_tab(&self) -> Tab {
        let pages = self.page_names();
        match &self.tab {
            Tab::Page(name) if pages.contains(name) => self.tab.clone(),
            Tab::View3d => Tab::View3d,
            Tab::Page(_) => pages.into_iter().next().map_or(Tab::View3d, Tab::Page),
        }
    }

    /// The tab after (or before) the one shown: 3D, then the pages.
    pub fn cycle_tab(&mut self, forward: bool) {
        let mut tabs = vec![Tab::View3d];
        tabs.extend(self.page_names().into_iter().map(Tab::Page));
        let shown = self.shown_tab();
        let at = tabs.iter().position(|t| *t == shown).unwrap_or(0);
        let n = tabs.len();
        self.tab = tabs[if forward { (at + 1) % n } else { (at + n - 1) % n }].clone();
    }

    /// Whether the layer `name` is drawn: the user's switch, else what the
    /// output says. A layer the output does not list is always drawn.
    pub fn layer_shown(&self, name: &str) -> bool {
        if let Some(shown) = self.layers.get(&self.name).and_then(|l| l.get(name)) {
            return *shown;
        }
        self.output
            .as_ref()
            .and_then(|o| o.layers.iter().find(|l| l.name == name))
            .is_none_or(|l| l.shown)
    }

    pub fn set_layer(&mut self, name: &str, shown: bool) {
        self.layers.entry(self.name.clone()).or_default().insert(name.to_string(), shown);
    }

    /// The output's layer names, in its order.
    pub fn layer_names(&self) -> Vec<String> {
        self.output.as_ref().map_or(Vec::new(), |o| o.layers.iter().map(|l| l.name.clone()).collect())
    }

    /// Switch layer `index` (0-based) of the list.
    pub fn toggle_layer(&mut self, index: usize) {
        if let Some(name) = self.layer_names().get(index) {
            let shown = self.layer_shown(name);
            self.set_layer(name, !shown);
        }
    }

    /// The listed layers that have parts, in the list's order.
    fn layers_with_parts(&self) -> Vec<String> {
        let Some(output) = &self.output else {
            return Vec::new();
        };
        output
            .layers
            .iter()
            .filter(|l| output.parts.iter().any(|p| p.layer == l.name))
            .map(|l| l.name.clone())
            .collect()
    }

    /// Hide the first shown layer of the list that has parts (for a house:
    /// one storey down).
    pub fn layer_down(&mut self) {
        if let Some(name) = self.layers_with_parts().into_iter().find(|l| self.layer_shown(l)) {
            self.set_layer(&name, false);
        }
    }

    /// Show the last hidden layer with parts above the first shown one (one
    /// storey up); with none shown, the last layer of the list that has
    /// parts.
    pub fn layer_up(&mut self) {
        let layers = self.layers_with_parts();
        let first_shown = layers.iter().position(|l| self.layer_shown(l)).unwrap_or(layers.len());
        if let Some(name) = layers[..first_shown].last().cloned() {
            self.set_layer(&name, true);
        }
    }

    /// Names of the opaque parts to draw, and of the see-through ones
    /// grouped by opacity.
    pub fn visible_parts(&self) -> (HashSet<String>, Vec<(u8, HashSet<String>)>) {
        let mut opaque = HashSet::new();
        let mut faded: BTreeMap<u8, HashSet<String>> = BTreeMap::new();
        if let Some(output) = &self.output {
            for part in output.parts.iter().filter(|p| self.layer_shown(&p.layer)) {
                if part.opacity == u8::MAX {
                    opaque.insert(part.name.clone());
                } else {
                    faded.entry(part.opacity).or_default().insert(part.name.clone());
                }
            }
        }
        (opaque, faded.into_iter().collect())
    }

    /// `output.bounds`, else the box round the parts' positions; `None`
    /// for a box whose radius is not finite (positions near the float
    /// range), which no camera can frame.
    pub fn bounds(&self) -> Option<[[f32; 3]; 2]> {
        let output = self.output.as_ref()?;
        output.bounds.or_else(|| parts_bounds(output)).filter(|b| radius(*b).is_finite())
    }

    /// Frame everything: the 3D camera now, the page on the next draw.
    pub fn fit(&mut self) {
        if let Some(bounds) = self.bounds() {
            self.orbit = self.orbit.fitted(bounds);
            self.fitted = Some(bounds);
        }
        self.fit_page = true;
    }

    /// The page the shown tab names, with its index in the output.
    pub fn shown_page(&self) -> Option<(usize, &ViewerPage)> {
        let Tab::Page(name) = self.shown_tab() else {
            return None;
        };
        self.output.as_ref()?.pages.iter().enumerate().find(|(_, p)| p.name == name)
    }

    /// Before the shown page is drawn in a view of `size` pixels: fit it
    /// when asked to (`fit_page`) or when its rectangle is not the one the
    /// view was framed for (a page shown for the first time, another
    /// size); then centre on a clicked problem's point.
    pub fn frame_page(&mut self, size: [f32; 2]) {
        let Some(bounds) = self.shown_page().map(|(_, p)| [p.min, p.max]) else {
            return;
        };
        if self.fit_page || self.page_fitted != Some(bounds) {
            self.page_view = page::fitted(bounds, size);
            self.page_fitted = Some(bounds);
            self.fit_page = false;
        }
        if let Some(centre) = self.centre_on.take() {
            self.page_view.centre = centre;
        }
    }

    /// Show where problem `index` of the output is: its page, centred on
    /// its point. False for a problem without a page.
    pub fn show_problem(&mut self, index: usize) -> bool {
        let Some(output) = &self.output else {
            return false;
        };
        let Some((page, at)) = output.problems.get(index).and_then(|p| p.page) else {
            return false;
        };
        let Some(name) = output.pages.get(page).map(|p| p.name.clone()) else {
            return false;
        };
        self.tab = Tab::Page(name);
        self.centre_on = Some(at);
        true
    }

    /// Start checking `count` seeds from `from` with the settings shown.
    /// A check already running is replaced.
    pub fn start_check(&mut self, from: u64, count: u32) {
        self.checks_started += 1;
        self.check = Some(Check {
            settings: self.current_settings().to_string(),
            from,
            count,
            done: 0,
            running: count > 0 && self.entry().is_some(),
            failed_total: 0,
            failed: Vec::new(),
            codes: BTreeMap::new(),
            tags: BTreeMap::new(),
            numbers: BTreeMap::new(),
            ms: 0.0,
            serial: self.checks_started,
        });
    }

    pub fn stop_check(&mut self) {
        if let Some(check) = &mut self.check {
            check.running = false;
        }
    }

    /// Once per frame, from `EditorLayer::on_update`: follow a script
    /// reload; build if dirty and `shown` (the viewer workspace is the one
    /// on screen); then check seeds for at most `budget`, shown or not.
    /// Returns whether it built after a reload (the layer then shows the
    /// status `viewer.rebuilt`).
    pub fn tick(&mut self, shown: bool, budget: Duration) -> bool {
        self.follow_reload();
        self.follow_assets();
        let mut rebuilt = false;
        if self.dirty && shown && !self.name.is_empty() {
            let reloaded = self.reloaded;
            rebuilt = self.build_now() && reloaded;
        }
        self.run_check(budget);
        rebuilt
    }

    /// If the scripts were reloaded since last seen: stop the check and
    /// mark the output to be built from the new code. `tick` and the MCP
    /// handler call it, so a request in the frame of a reload does not
    /// answer with the old code's output.
    pub fn follow_reload(&mut self) {
        let generation = (self.source.generation)();
        if generation != self.seen_generation {
            self.seen_generation = generation;
            self.stop_check();
            if !self.name.is_empty() {
                self.dirty = true;
                self.reloaded = true;
            }
        }
    }

    /// If an asset changed since the parts' materials were resolved (a
    /// material saved in the material editor or changed on disk, one made
    /// or removed): resolve them again, replacing the output's material
    /// problems, and move `materials_revision` so the view puts them on its
    /// model again. The output itself stays: no seed step, no script run.
    /// `tick` and the MCP handler call it.
    pub fn follow_assets(&mut self) {
        let generation = (self.source.assets)();
        if generation == self.materials_at {
            return;
        }
        self.materials_at = generation;
        let Some(mut output) = self.output.take() else {
            return;
        };
        if output.parts.iter().any(|p| p.material.is_some()) {
            let out = Rc::make_mut(&mut output);
            out.problems.truncate(self.material_problems_at);
            self.resolve_materials(out);
            self.materials_revision += 1;
        }
        self.output = Some(output);
    }

    /// Resolve the paths `output`'s parts name and add a Warning (code
    /// "material") for each that is not used.
    fn resolve_materials(&mut self, output: &mut ViewerOutput) {
        self.materials_at = (self.source.assets)();
        self.materials = materials::resolve_all(output, self.source.material);
        self.material_problems_at = output.problems.len();
        let problems = materials::problems(output, &self.materials);
        output.problems.extend(problems);
    }

    /// Check seeds of the running check until `budget` is used.
    fn run_check(&mut self, budget: Duration) {
        if !self.check.as_ref().is_some_and(|c| c.running) {
            return;
        }
        let Some(entry) = self.entry() else {
            self.stop_check();
            return;
        };
        let Some(check) = &mut self.check else {
            return;
        };
        let start = Instant::now();
        while check.running && check.done < check.count {
            let seed = check.from.wrapping_add(check.done as u64);
            let result = entry.check(&check.settings, seed);
            check.record(seed, &result);
            if result.problems.iter().any(|(_, code)| code == PANIC_CODE) {
                // The code is broken, not the seed.
                check.running = false;
            }
            if start.elapsed() >= budget {
                break;
            }
        }
        if check.done >= check.count {
            check.running = false;
        }
        check.ms += start.elapsed().as_secs_f32() * 1000.0;
    }

    /// Build now, whether shown or not (`open`, the MCP handler: its answer
    /// describes the new output). False when nothing was built: no viewer
    /// is open, or the scripts no longer offer it.
    pub fn build_now(&mut self) -> bool {
        self.dirty = false;
        let Some(entry) = self.entry() else {
            if !self.name.is_empty() {
                self.message = Some(ViewerMessage::Gone);
            }
            return false;
        };
        self.message = None;
        self.reloaded = false;
        if !entry.accepts(self.current_settings()) {
            self.settings.insert(self.name.clone(), entry.defaults());
            self.message = Some(ViewerMessage::SettingsReset);
        }
        let start = Instant::now();
        let mut output = entry.build(self.current_settings(), self.seed);
        self.build_ms = start.elapsed().as_secs_f32() * 1000.0;
        if let Err(text) = self.try_properties() {
            // The rows are empty then; say why.
            output.problems.push(ViewerProblem {
                level: ProblemLevel::Error,
                code: PANIC_CODE.into(),
                text: format!("properties: {text}"),
                page: None,
                point: None,
            });
        }
        let mut output = checked(output);
        self.resolve_materials(&mut output);
        self.triangles = output.parts.iter().map(|p| p.mesh.triangles.len()).sum();
        self.output = Some(Rc::new(output));
        // Fit when nothing was fitted yet for this viewer, or the size
        // changed by more than a factor of two: stepping seeds of one
        // size keeps the camera where the user put it.
        if let Some(bounds) = self.bounds() {
            let refit = match self.fitted {
                None if self.orbit_restored => {
                    // Taken as fitted, so later builds compare with it.
                    self.fitted = Some(bounds);
                    false
                }
                None => true,
                Some(last) => {
                    let (now, then) = (radius(bounds), radius(last));
                    now > then * 2.0 || now < then * 0.5
                }
            };
            if refit {
                self.fit();
            }
        }
        self.orbit_restored = false;
        self.revision += 1;
        self.model_ms = None;
        true
    }
}

/// A seed from the clock.
fn random_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    // splitmix64: neighbouring clock values give unrelated seeds.
    let mut z = nanos.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The box round all parts' positions; `None` without positions.
fn parts_bounds(output: &ViewerOutput) -> Option<[[f32; 3]; 2]> {
    let mut points = output.parts.iter().flat_map(|p| p.mesh.positions.iter());
    let first = *points.next()?;
    Some(points.fold([first, first], |[min, max], p| {
        [std::array::from_fn(|i| min[i].min(p[i])), std::array::from_fn(|i| max[i].max(p[i]))]
    }))
}

/// `output` as the editor may draw it. Meshes go to the GPU as they are,
/// and an index beyond the positions is undefined behaviour in the driver:
/// a part with a triangle index outside its positions, a position that is
/// not finite, or a name another part has is left out, and so is a page
/// named "3d" or one whose rectangle is not finite or has min above max.
/// Bounds that are not finite or have min above max (an empty fold's
/// `[MAX, MIN]`) are dropped, so the parts' box frames the camera. Each is
/// reported as an Error problem (codes "mesh", "page" and "bounds").
pub fn checked(mut output: ViewerOutput) -> ViewerOutput {
    let error = |code: &str, text: String| ViewerProblem {
        level: ProblemLevel::Error,
        code: code.into(),
        text,
        page: None,
        point: None,
    };
    let mut problems = Vec::new();
    if let Some(bounds @ [min, max]) = output.bounds {
        let finite = min.iter().chain(&max).all(|v| v.is_finite());
        if !finite || (0..3).any(|i| min[i] > max[i]) || !radius(bounds).is_finite() {
            problems.push(error("bounds", format!("Bounds {bounds:?} left out: not a finite box with min below max")));
            output.bounds = None;
        }
    }
    let mut names = HashSet::new();
    output.parts.retain(|part| {
        let vertices = part.mesh.positions.len();
        let fault = if let Some(t) = part.mesh.triangles.iter().find(|t| t.iter().any(|&i| i as usize >= vertices)) {
            Some(format!("a triangle {t:?} reaches beyond its {vertices} positions"))
        } else if part.mesh.positions.iter().any(|p| p.iter().any(|v| !v.is_finite())) {
            Some("a position is not finite".to_string())
        } else if names.contains(&part.name) {
            Some("another part has its name".to_string())
        } else {
            None
        };
        match fault {
            Some(why) => {
                problems.push(error("mesh", format!("Part '{}' left out: {why}", part.name)));
                false
            }
            None => {
                names.insert(part.name.clone());
                true
            }
        }
    });
    // Problems point at pages by index: map them to the pages kept.
    let mut kept = Vec::new();
    let mut index_of = Vec::new();
    for page in std::mem::take(&mut output.pages) {
        let finite = page.min.iter().chain(&page.max).all(|v| v.is_finite());
        let fault = if page.name.eq_ignore_ascii_case(TAB_3D) {
            Some("the name is the 3D tab's")
        } else if !finite || page.min[0] > page.max[0] || page.min[1] > page.max[1] {
            Some("its rectangle is not finite or has min above max")
        } else {
            None
        };
        if let Some(why) = fault {
            problems.push(error("page", format!("Page '{}' left out: {why}", page.name)));
            index_of.push(None);
        } else {
            index_of.push(Some(kept.len()));
            kept.push(page);
        }
    }
    output.pages = kept;
    for problem in &mut output.problems {
        if let Some((index, at)) = problem.page {
            problem.page = index_of.get(index).copied().flatten().map(|i| (i, at));
        }
    }
    output.problems.extend(problems);
    output
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use ferrite::core::{
        model::generated::MeshPart,
        viewer::{ViewerCheck, ViewerLayer, ViewerPart, ViewerStat, Viewer},
    };
    use ferrite::serde::{Deserialize, Serialize};

    use super::*;

    thread_local! {
        /// The test source's script generation.
        pub static GENERATION: Cell<u64> = const { Cell::new(0) };
        /// Whether the test source offers its viewers (false: "gone").
        pub static OFFERED: Cell<bool> = const { Cell::new(true) };
        /// The test source's asset generation.
        pub static ASSETS: Cell<u64> = const { Cell::new(0) };
        /// The material the Boxes' body names (none by default).
        pub static BODY_MATERIAL: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        /// Whether the test source's brick material cannot be read.
        pub static BRICK_BROKEN: Cell<bool> = const { Cell::new(false) };
    }

    /// The test source's one material asset.
    pub const BRICK: &str = "assets/materials/brick.material.ron";

    pub fn brick_id() -> AssetId {
        thread_local! {
            static ID: AssetId = AssetId::new();
        }
        ID.with(|id| *id)
    }

    /// `BRICK` is a material asset (unless `BRICK_BROKEN`); nothing else is.
    pub fn material(path: &str) -> Result<AssetId, String> {
        match path {
            BRICK if BRICK_BROKEN.with(Cell::get) => Err("it cannot be read".into()),
            BRICK => Ok(brick_id()),
            _ => Err("no asset of the project has this file".into()),
        }
    }

    pub fn assets() -> u64 {
        ASSETS.with(Cell::get)
    }

    #[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
    #[serde(crate = "ferrite::serde", default)]
    pub struct BoxSettings {
        pub size: f32,
        pub pages: bool,
        pub shape: String,
    }

    /// A box whose size is `size` (1 when 0) times 1 + seed % 3, a glass
    /// pane, two layers; a page "Plan" when `pages` is set.
    pub struct Boxes;

    pub fn cube(name: &str, layer: &str, size: f32, opacity: u8) -> ViewerPart {
        let mut mesh = MeshPart::default();
        let h = size * 0.5;
        for (x, y, z) in [(-h, -h, -h), (h, -h, -h), (h, h, -h), (-h, h, -h), (-h, -h, h), (h, -h, h), (h, h, h), (-h, h, h)] {
            mesh.positions.push([x, y, z]);
        }
        mesh.triangles = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        ViewerPart { name: name.into(), layer: layer.into(), mesh, colour: [128, 128, 128], opacity, material: None }
    }

    impl Viewer for Boxes {
        const NAME: &'static str = "Boxes";
        type Settings = BoxSettings;
        fn properties(s: &BoxSettings) -> Vec<Property> {
            vec![
                Property::ranged("size", s.size, 0.0, 10.0),
                Property::bool("pages", s.pages),
                Property::choice("shape", s.shape.clone(), vec!["cube".into(), "flat".into()]),
                Property::action("reset"),
                Property::int("count", 1).read_only(),
            ]
        }
        fn set_property(s: &mut BoxSettings, name: &str, value: PropertyValue) -> bool {
            match (name, value) {
                ("size", PropertyValue::Float(v)) if v >= 0.0 => s.size = v,
                ("pages", PropertyValue::Bool(v)) => s.pages = v,
                ("shape", PropertyValue::Text(v)) if v == "cube" || v == "flat" => s.shape = v,
                ("reset", PropertyValue::Bool(true)) => *s = BoxSettings::default(),
                _ => return false,
            }
            true
        }
        fn build(s: &BoxSettings, seed: u64) -> ViewerOutput {
            let size = if s.size == 0.0 { 1.0 } else { s.size } * (1 + seed % 3) as f32;
            ViewerOutput {
                layers: vec![
                    ViewerLayer { name: "Glass".into(), shown: true },
                    ViewerLayer { name: "Body".into(), shown: true },
                    ViewerLayer { name: "Hidden".into(), shown: false },
                ],
                parts: vec![
                    ViewerPart { material: BODY_MATERIAL.with(|m| m.borrow().clone()), ..cube("body", "Body", size, 255) },
                    cube("pane", "Glass", size * 0.5, 100),
                ],
                pages: if s.pages {
                    vec![ViewerPage { name: "Plan".into(), max: [1.0, 1.0], ..Default::default() }]
                } else {
                    Vec::new()
                },
                stats: vec![ViewerStat { name: "size".into(), text: format!("{size} m"), number: Some(size as f64) }],
                ..Default::default()
            }
        }
    }

    /// Fails on odd seeds, panics on seed 3 when `size` is 3.
    pub struct Odd;

    impl Viewer for Odd {
        const NAME: &'static str = "Odd";
        type Settings = BoxSettings;
        fn properties(s: &BoxSettings) -> Vec<Property> {
            vec![Property::float("size", s.size)]
        }
        fn set_property(s: &mut BoxSettings, name: &str, value: PropertyValue) -> bool {
            match (name, value) {
                ("size", PropertyValue::Float(v)) => s.size = v,
                _ => return false,
            }
            true
        }
        fn build(_: &BoxSettings, _: u64) -> ViewerOutput {
            ViewerOutput::default()
        }
        fn check(s: &BoxSettings, seed: u64) -> ViewerCheck {
            if s.size == 3.0 && seed == 3 {
                panic!("seed three");
            }
            let odd = seed % 2 == 1;
            ViewerCheck {
                problems: if odd { vec![(ProblemLevel::Error, "odd".into()), (ProblemLevel::Note, "odd".into())] } else { Vec::new() },
                first_error: odd.then(|| format!("seed {seed} is odd")),
                tags: vec![("parity".into(), if odd { "odd" } else { "even" }.into())],
                numbers: vec![("seed".into(), seed as f64)],
            }
        }
    }

    fn find(name: &str) -> Option<ViewerEntry> {
        if !OFFERED.with(Cell::get) {
            return None;
        }
        match name {
            "Boxes" => Some(ViewerEntry::of::<Boxes>()),
            "Odd" => Some(ViewerEntry::of::<Odd>()),
            _ => None,
        }
    }

    fn names() -> Vec<String> {
        if OFFERED.with(Cell::get) { vec!["Boxes".into(), "Odd".into()] } else { Vec::new() }
    }

    fn generation() -> u64 {
        GENERATION.with(Cell::get)
    }

    pub fn source() -> Source {
        Source { find, names, generation, material, assets }
    }

    fn only_boxes() -> Vec<String> {
        vec!["Boxes".into()]
    }

    /// A source offering Boxes alone.
    pub fn one_source() -> Source {
        Source { find, names: only_boxes, generation, material, assets }
    }

    fn reload() {
        GENERATION.with(|g| g.set(g.get() + 1));
    }

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() < 1e-4)
    }

    #[test]
    fn open_takes_the_defaults_and_builds() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        assert_eq!(v.name, "Boxes");
        assert_eq!(v.current_settings(), ViewerEntry::of::<Boxes>().defaults());
        assert_eq!(v.revision, 1);
        assert!(!v.dirty);
        assert_eq!(v.output.as_ref().unwrap().parts.len(), 2);
        assert_eq!(v.triangles, 8);
        assert_eq!(v.properties()[0].name, "size");
    }

    #[test]
    fn a_property_set_is_kept_as_text_and_built() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        assert!(v.set_property("size", PropertyValue::Float(2.0)));
        assert!(v.dirty);
        assert!(!v.set_property("size", PropertyValue::Float(-1.0)));
        assert!(!v.set_property("nothing", PropertyValue::Bool(true)));
        v.build_now();
        assert_eq!(v.output.as_ref().unwrap().stats[0].number, Some(2.0));
        assert_eq!(v.properties()[0].value, PropertyValue::Float(2.0));
    }

    #[test]
    fn step_seed_wraps_at_both_ends() {
        let mut v = ViewerState::new(source());
        v.step_seed(SeedStep::Previous);
        assert_eq!(v.seed, u64::MAX);
        v.step_seed(SeedStep::Next);
        assert_eq!(v.seed, 0);
        v.step_seed(SeedStep::By(-10));
        assert_eq!(v.seed, u64::MAX - 9);
        v.step_seed(SeedStep::By(10));
        assert_eq!(v.seed, 0);
        v.step_seed(SeedStep::To(17));
        assert_eq!(v.seed, 17);
        assert!(v.dirty);
    }

    #[test]
    fn a_layer_switch_survives_builds_and_seeds_and_is_kept_per_viewer() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        assert!(v.layer_shown("Glass"));
        assert!(!v.layer_shown("Hidden"));
        assert!(v.layer_shown("not listed"));
        v.set_layer("Glass", false);
        v.step_seed(SeedStep::Next);
        v.build_now();
        assert!(!v.layer_shown("Glass"));
        let (opaque, faded) = v.visible_parts();
        assert!(opaque.contains("body") && faded.is_empty());
        v.open("Odd");
        assert!(v.layer_shown("Glass"));
        v.open("Boxes");
        assert!(!v.layer_shown("Glass"));
    }

    #[test]
    fn see_through_parts_are_grouped_by_opacity() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        let (opaque, faded) = v.visible_parts();
        assert_eq!(opaque, HashSet::from(["body".to_string()]));
        assert_eq!(faded, vec![(100, HashSet::from(["pane".to_string()]))]);
    }

    #[test]
    fn page_keys_walk_the_layers_with_parts() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        // Glass and Body have parts, Hidden has none.
        v.layer_down();
        assert!(!v.layer_shown("Glass") && v.layer_shown("Body"));
        v.layer_down();
        assert!(!v.layer_shown("Body"));
        v.layer_up();
        assert!(v.layer_shown("Body") && !v.layer_shown("Glass"));
        v.layer_up();
        assert!(v.layer_shown("Glass"));
        v.toggle_layer(2);
        assert!(v.layer_shown("Hidden"));
    }

    #[test]
    fn the_eye_follows_the_formula() {
        let o = Orbit { yaw_deg: 0.0, pitch_deg: 0.0, distance: 2.0, target: [1.0, 2.0, 3.0] };
        assert!(close(o.eye(), [1.0, 2.0, 5.0]));
        assert!(close(Orbit { yaw_deg: 90.0, ..o }.eye(), [3.0, 2.0, 3.0]));
        assert!(close(Orbit { pitch_deg: 90.0, ..o }.eye(), [1.0, 4.0, 3.0]));
    }

    #[test]
    fn sanitized_replaces_what_is_not_finite_and_clamps() {
        let o = Orbit { yaw_deg: f32::NAN, pitch_deg: 120.0, distance: f32::INFINITY, target: [1.0, f32::NAN, 2.0] }.sanitized();
        assert_eq!(o, Orbit { yaw_deg: 35.0, pitch_deg: 89.0, distance: 10.0, target: [1.0, 0.0, 2.0] });
        let o = Orbit { pitch_deg: -95.0, distance: 0.01, ..Orbit::start() }.sanitized();
        assert_eq!((o.pitch_deg, o.distance), (-89.0, 0.3));
        assert_eq!(Orbit { distance: 9000.0, ..Orbit::start() }.sanitized().distance, 500.0);
    }

    #[test]
    fn the_check_of_an_output_leaves_out_what_cannot_be_drawn() {
        let mut beyond = cube("beyond", "Body", 1.0, 255);
        beyond.mesh.triangles.push([0, 1, 8]);
        let mut nan = cube("nan", "Body", 1.0, 255);
        nan.mesh.positions[2][1] = f32::NAN;
        let output = ViewerOutput {
            parts: vec![cube("a", "Body", 1.0, 255), beyond, nan, cube("a", "Body", 2.0, 255)],
            pages: vec![
                ViewerPage { name: "3D".into(), ..Default::default() },
                ViewerPage { name: "Plan".into(), ..Default::default() },
            ],
            problems: vec![ViewerProblem {
                level: ProblemLevel::Note,
                code: "x".into(),
                text: "on the plan".into(),
                page: Some((1, [0.5, 0.5])),
                point: None,
            }],
            ..Default::default()
        };
        let output = checked(output);
        assert_eq!(output.parts.len(), 1);
        assert_eq!(output.parts[0].mesh.positions[0], [-0.5, -0.5, -0.5]);
        let mesh: Vec<_> = output.problems.iter().filter(|p| p.code == "mesh").collect();
        assert_eq!(mesh.len(), 3);
        assert!(mesh.iter().all(|p| p.level == ProblemLevel::Error));
        assert!(mesh[0].text.contains("'beyond'") && mesh[1].text.contains("'nan'") && mesh[2].text.contains("'a'"));
        assert_eq!(output.pages.len(), 1);
        assert!(output.problems.iter().any(|p| p.code == "page" && p.text.contains("'3D'")));
        // The note still points at the plan, now page 0.
        assert_eq!(output.problems[0].page, Some((0, [0.5, 0.5])));
    }

    #[test]
    fn triangles_count_what_is_left() {
        fn bad(_: &str) -> Option<ViewerEntry> {
            Some(ViewerEntry::of::<Bad>())
        }
        struct Bad;
        impl Viewer for Bad {
            const NAME: &'static str = "Bad";
            type Settings = ();
            fn properties(_: &()) -> Vec<Property> {
                Vec::new()
            }
            fn set_property(_: &mut (), _: &str, _: PropertyValue) -> bool {
                false
            }
            fn build(_: &(), _: u64) -> ViewerOutput {
                let mut broken = cube("broken", "", 1.0, 255);
                broken.mesh.triangles.push([9, 9, 9]);
                ViewerOutput { parts: vec![cube("fine", "", 1.0, 255), broken], ..Default::default() }
            }
        }
        let mut v = ViewerState::new(Source { find: bad, names: only_boxes, generation, material, assets });
        v.open("Bad");
        assert_eq!(v.triangles, 4);
        assert_eq!(v.output.as_ref().unwrap().problems[0].code, "mesh");
    }

    #[test]
    fn the_first_build_fits_and_only_a_large_change_fits_again() {
        let mut v = ViewerState::new(source());
        v.orbit.yaw_deg = 70.0;
        v.orbit.pitch_deg = 10.0;
        v.open("Boxes");
        // A 1 m cube: radius sqrt(3)/2.
        let r = 3f32.sqrt() * 0.5;
        assert!((v.orbit.distance - 3.2 * r).abs() < 1e-4);
        assert!(close(v.orbit.target, [0.0; 3]));
        v.orbit.distance = 7.0;
        // Seed 1: twice the size is not more than twice: the camera stays.
        v.step_seed(SeedStep::To(1));
        v.build_now();
        assert_eq!(v.orbit.distance, 7.0);
        // Seed 2: three times: fitted again, yaw and pitch kept.
        v.step_seed(SeedStep::To(2));
        v.build_now();
        assert!((v.orbit.distance - 3.2 * 3.0 * r).abs() < 1e-4);
        assert_eq!((v.orbit.yaw_deg, v.orbit.pitch_deg), (70.0, 10.0));
        // 1.5 times the size of that fit: left alone.
        v.orbit.distance = 7.0;
        assert!(v.set_property("size", PropertyValue::Float(1.5)));
        v.build_now();
        assert_eq!(v.orbit.distance, 7.0);
    }

    #[test]
    fn a_missing_page_shows_the_first_and_the_wish_comes_back() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        v.tab = Tab::Page("Plan".into());
        assert_eq!(v.shown_tab(), Tab::View3d);
        v.set_property("pages", PropertyValue::Bool(true));
        v.build_now();
        assert_eq!(v.shown_tab(), Tab::Page("Plan".into()));
        v.tab = Tab::Page("Storey 2".into());
        assert_eq!(v.shown_tab(), Tab::Page("Plan".into()));
        v.set_property("pages", PropertyValue::Bool(false));
        v.tab = Tab::Page("Plan".into());
        v.build_now();
        assert_eq!(v.shown_tab(), Tab::View3d);
        v.set_property("pages", PropertyValue::Bool(true));
        v.build_now();
        assert_eq!(v.shown_tab(), Tab::Page("Plan".into()));
        v.cycle_tab(true);
        assert_eq!(v.tab, Tab::View3d);
        v.cycle_tab(false);
        assert_eq!(v.tab, Tab::Page("Plan".into()));
    }

    #[test]
    fn a_page_is_fitted_when_first_shown_when_its_size_changes_and_on_fit() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        v.set_property("pages", PropertyValue::Bool(true));
        v.build_now();
        v.tab = Tab::Page("Plan".into());
        // The plan is 1 x 1 m: 90 % of a 400 x 300 view is 270 px a metre.
        v.frame_page([400.0, 300.0]);
        assert_eq!(v.page_view, PageView { centre: [0.5, 0.5], px_per_m: 270.0 });
        // A pan is kept while the page keeps its size.
        v.page_view.centre = [3.0, 3.0];
        v.step_seed(SeedStep::Next);
        v.build_now();
        v.frame_page([400.0, 300.0]);
        assert_eq!(v.page_view.centre, [3.0, 3.0]);
        // Fit frames it again.
        v.fit();
        assert!(v.fit_page);
        v.frame_page([400.0, 300.0]);
        assert_eq!(v.page_view.centre, [0.5, 0.5]);
        assert!(!v.fit_page);
    }

    #[test]
    fn problem_marks_filter_by_level_and_read_their_names() {
        use ProblemLevel::*;
        let marked = |m: ProblemMarks| [Note, Warning, Error].map(|l| m.shows(l));
        assert_eq!(ProblemMarks::default(), ProblemMarks::All);
        assert_eq!(marked(ProblemMarks::All), [true, true, true]);
        assert_eq!(marked(ProblemMarks::Warnings), [false, true, true]);
        assert_eq!(marked(ProblemMarks::Off), [false, false, false]);
        for m in ProblemMarks::ALL {
            assert_eq!(ProblemMarks::from_name(m.name()), Some(m));
        }
        assert_eq!(ProblemMarks::from_name(" OFF "), Some(ProblemMarks::Off));
        assert_eq!(ProblemMarks::from_name("errors"), None);
    }

    #[test]
    fn a_click_on_a_problem_shows_its_page_centred_on_it() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        let output = ViewerOutput {
            pages: vec![
                ViewerPage { name: "One".into(), max: [10.0, 10.0], ..Default::default() },
                ViewerPage { name: "Two".into(), max: [10.0, 10.0], ..Default::default() },
            ],
            problems: vec![
                ViewerProblem { level: ProblemLevel::Error, code: "a".into(), text: "no page".into(), page: None, point: Some([0.0; 3]) },
                ViewerProblem { level: ProblemLevel::Note, code: "b".into(), text: "on two".into(), page: Some((1, [7.0, 2.0])), point: None },
            ],
            ..Default::default()
        };
        v.output = Some(Rc::new(output));
        assert!(!v.show_problem(0));
        assert!(!v.show_problem(5));
        assert_eq!(v.tab, Tab::View3d);
        assert!(v.show_problem(1));
        assert_eq!(v.shown_tab(), Tab::Page("Two".into()));
        assert_eq!(v.shown_page().unwrap().0, 1);
        v.frame_page([400.0, 300.0]);
        assert_eq!(v.page_view.centre, [7.0, 2.0]);
        assert!(v.centre_on.is_none());
    }

    #[test]
    fn opening_another_viewer_resets_the_tab_and_stops_the_check() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        v.tab = Tab::Page("Plan".into());
        v.start_check(0, 100);
        assert!(v.check.as_ref().unwrap().running);
        v.open("Odd");
        assert_eq!(v.tab, Tab::View3d);
        assert!(!v.check.as_ref().unwrap().running);
    }

    #[test]
    fn a_reload_builds_again_only_while_shown() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        v.set_property("size", PropertyValue::Float(2.0));
        v.step_seed(SeedStep::To(4));
        v.build_now();
        let revision = v.revision;
        reload();
        assert!(!v.tick(false, Duration::from_millis(4)));
        assert!(v.dirty);
        assert_eq!(v.revision, revision);
        assert!(v.tick(true, Duration::from_millis(4)));
        assert_eq!(v.revision, revision + 1);
        assert_eq!(v.seed, 4);
        // Size 2 at seed 4 (4 % 3 = 1): 4 m.
        assert_eq!(v.output.as_ref().unwrap().stats[0].number, Some(4.0));
        assert!(!v.tick(true, Duration::from_millis(4)));
    }

    #[test]
    fn a_viewer_gone_after_a_reload_keeps_the_state_and_says_so() {
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        v.step_seed(SeedStep::To(9));
        v.build_now();
        OFFERED.with(|o| o.set(false));
        reload();
        // Nothing was built: the status must not say it was.
        assert!(!v.tick(true, Duration::from_millis(4)));
        v.step_seed(SeedStep::Next);
        assert!(!v.tick(true, Duration::from_millis(4)));
        OFFERED.with(|o| o.set(true));
        assert_eq!(v.name, "Boxes");
        assert_eq!(v.seed, 10);
        assert!(v.output.is_some());
        assert_eq!(v.message, Some(ViewerMessage::Gone));
        assert!(ViewerMessage::Gone.english("Boxes").contains("'Boxes'"));
        reload();
        assert!(v.tick(true, Duration::from_millis(4)));
        assert!(v.message.is_none());
    }

    #[test]
    fn settings_that_no_longer_fit_are_the_defaults_and_say_so() {
        let mut v = ViewerState::new(source());
        v.settings.insert("Boxes".into(), "(size: \"big\")".into());
        v.open("Boxes");
        assert_eq!(v.current_settings(), ViewerEntry::of::<Boxes>().defaults());
        assert_eq!(v.message, Some(ViewerMessage::SettingsReset));
        assert_eq!(v.output.as_ref().unwrap().parts.len(), 2);
    }

    #[test]
    fn the_check_lists_exactly_the_odd_seeds_and_runs_hidden() {
        let mut v = ViewerState::new(source());
        v.open("Odd");
        v.start_check(10, 20);
        while v.check.as_ref().unwrap().running {
            v.tick(false, Duration::from_secs(1));
        }
        let c = v.check.as_ref().unwrap();
        assert_eq!(c.done, 20);
        assert!(!c.stopped());
        assert_eq!(c.failed_total, 10);
        let seeds: Vec<u64> = c.failed.iter().map(|(s, _)| *s).collect();
        assert_eq!(seeds, (10..30).filter(|s| s % 2 == 1).collect::<Vec<_>>());
        assert_eq!(c.failed[0].1, "seed 11 is odd");
        // A seed with the code twice counts once; the level is the worst.
        assert_eq!(c.codes["odd"].0, ProblemLevel::Error);
        assert_eq!(c.codes["odd"].1, 10);
        assert_eq!(c.tags["parity"]["even"], 10);
        assert_eq!(c.numbers["seed"], Spread { min: 10.0, sum: (10..30).sum::<u64>() as f64, max: 29.0, seeds: 20 });
    }

    #[test]
    fn a_check_keeps_to_its_budget() {
        let mut v = ViewerState::new(source());
        v.open("Odd");
        v.start_check(0, 100_000);
        v.tick(false, Duration::ZERO);
        // With no time at all, one seed per tick.
        assert_eq!(v.check.as_ref().unwrap().done, 1);
        v.tick(false, Duration::from_millis(2));
        let c = v.check.as_ref().unwrap();
        assert!(c.running && c.done < 100_000);
    }

    #[test]
    fn a_reload_stops_the_check() {
        let mut v = ViewerState::new(source());
        v.open("Odd");
        v.start_check(0, 100_000);
        v.tick(false, Duration::ZERO);
        reload();
        v.tick(false, Duration::from_millis(1));
        let c = v.check.as_ref().unwrap();
        assert!(c.stopped());
        assert_eq!(c.done, 1);
    }

    #[test]
    fn a_panic_stops_the_check_at_its_seed() {
        let mut v = ViewerState::new(source());
        v.open("Odd");
        assert!(v.set_property("size", PropertyValue::Float(3.0)));
        v.start_check(0, 50);
        v.tick(false, Duration::from_secs(5));
        let c = v.check.as_ref().unwrap();
        assert!(c.stopped());
        assert_eq!(c.done, 4);
        assert_eq!(c.failed.last().unwrap().0, 3);
        assert!(c.failed.last().unwrap().1.contains("seed three"));
        assert_eq!(c.codes[PANIC_CODE].1, 1);
        // Seeds 0 to 2 reported the number, the panicking seed did not:
        // the mean is theirs, not pulled below the minimum.
        let seed = c.numbers["seed"];
        assert_eq!((seed.min, seed.max, seed.seeds), (0.0, 2.0, 3));
        assert_eq!(seed.mean(), 1.0);
    }

    #[test]
    fn every_check_started_has_its_own_serial() {
        let mut v = ViewerState::new(source());
        v.open("Odd");
        v.start_check(0, 10);
        v.tick(false, Duration::from_secs(1));
        let first = v.check.as_ref().unwrap().serial;
        v.start_check(0, 10);
        v.tick(false, Duration::from_secs(1));
        assert_ne!(v.check.as_ref().unwrap().serial, first);
    }

    #[test]
    fn bounds_and_pages_that_are_not_finite_boxes_are_left_out() {
        for bounds in [[[f32::MAX; 3], [f32::MIN; 3]], [[f32::NEG_INFINITY; 3], [f32::INFINITY; 3]], [[f32::MIN; 3], [f32::MAX; 3]]] {
            let output = checked(ViewerOutput { bounds: Some(bounds), parts: vec![cube("a", "Body", 2.0, 255)], ..Default::default() });
            assert_eq!(output.bounds, None, "{bounds:?}");
            assert!(output.problems.iter().any(|p| p.code == "bounds" && p.level == ProblemLevel::Error));
        }
        let fine = checked(ViewerOutput { bounds: Some([[0.0; 3], [1.0; 3]]), ..Default::default() });
        assert_eq!(fine.bounds, Some([[0.0; 3], [1.0; 3]]));
        assert!(fine.problems.is_empty());
        let output = checked(ViewerOutput {
            pages: vec![
                ViewerPage { name: "NaN".into(), max: [f32::NAN, 1.0], ..Default::default() },
                ViewerPage { name: "Upside".into(), min: [2.0, 0.0], max: [1.0, 1.0], ..Default::default() },
                ViewerPage { name: "Plan".into(), max: [1.0, 1.0], ..Default::default() },
            ],
            ..Default::default()
        });
        assert_eq!(output.pages.len(), 1);
        assert_eq!(output.problems.iter().filter(|p| p.code == "page").count(), 2);
        // The camera falls back to the parts' box.
        let mut v = ViewerState::new(source());
        v.output = Some(Rc::new(checked(ViewerOutput {
            bounds: Some([[f32::MAX; 3], [f32::MIN; 3]]),
            parts: vec![cube("a", "Body", 2.0, 255)],
            ..Default::default()
        })));
        assert_eq!(v.bounds(), Some([[-1.0; 3], [1.0; 3]]));
        v.fit();
        assert!(v.orbit.distance.is_finite() && v.orbit.distance < 20.0);
        // Positions near the float range give no box at all.
        v.output = Some(Rc::new(ViewerOutput {
            parts: vec![cube("huge", "Body", f32::MAX, 255)],
            ..Default::default()
        }));
        assert_eq!(v.bounds(), None);
    }

    #[test]
    fn rows_that_panic_are_none_and_the_build_says_why() {
        fn find(_: &str) -> Option<ViewerEntry> {
            Some(ViewerEntry::of::<NoRows>())
        }
        struct NoRows;
        impl Viewer for NoRows {
            const NAME: &'static str = "NoRows";
            type Settings = ();
            fn properties(_: &()) -> Vec<Property> {
                panic!("rows out of range")
            }
            fn set_property(_: &mut (), _: &str, _: PropertyValue) -> bool {
                panic!("set out of range")
            }
            fn build(_: &(), _: u64) -> ViewerOutput {
                ViewerOutput { parts: vec![cube("fine", "", 1.0, 255)], ..Default::default() }
            }
        }
        let mut v = ViewerState::new(Source { find, names: only_boxes, generation, material, assets });
        v.open("NoRows");
        assert!(v.properties().is_empty());
        assert!(!v.set_property("x", PropertyValue::Bool(true)));
        let problems = &v.output.as_ref().unwrap().problems;
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, PANIC_CODE);
        assert!(problems[0].text.contains("rows out of range"), "{}", problems[0].text);
        assert_eq!(v.output.as_ref().unwrap().parts.len(), 1);
    }

    fn with_body_material(path: Option<&str>) {
        BODY_MATERIAL.with(|m| *m.borrow_mut() = path.map(String::from));
    }

    fn material_problems(v: &ViewerState) -> Vec<ViewerProblem> {
        v.output.as_ref().unwrap().problems.iter().filter(|p| p.code == materials::MATERIAL_CODE).cloned().collect()
    }

    #[test]
    fn a_build_resolves_the_parts_materials_and_warns_about_bad_paths() {
        // No material: nothing resolved, no problem.
        with_body_material(None);
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        assert!(v.materials.is_empty());
        assert!(material_problems(&v).is_empty());

        with_body_material(Some(BRICK));
        v.build_now();
        assert_eq!(v.materials.get(BRICK), Some(&Ok(brick_id())));
        let output = v.output.clone().unwrap();
        assert_eq!(materials::asset_of(&output.parts[0], &v.materials), Some(brick_id()));
        assert!(material_problems(&v).is_empty());

        // A path that is no material asset: the colour, and a Warning.
        with_body_material(Some("assets/materials/missing.material.ron"));
        v.build_now();
        let output = v.output.clone().unwrap();
        assert_eq!(materials::asset_of(&output.parts[0], &v.materials), None);
        let problems = material_problems(&v);
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].level, ProblemLevel::Warning);
        assert!(problems[0].text.contains("'assets/materials/missing.material.ron'"), "{}", problems[0].text);
        with_body_material(None);
    }

    #[test]
    fn an_asset_change_resolves_the_materials_again_without_a_build() {
        with_body_material(Some(BRICK));
        let mut v = ViewerState::new(source());
        v.open("Boxes");
        let (revision, materials_revision) = (v.revision, v.materials_revision);
        // Nothing changed: nothing happens.
        v.tick(true, Duration::ZERO);
        assert_eq!((v.revision, v.materials_revision), (revision, materials_revision));

        // The material breaks on disk: a Warning, the same output.
        BRICK_BROKEN.with(|b| b.set(true));
        ASSETS.with(|a| a.set(a.get() + 1));
        v.tick(true, Duration::ZERO);
        assert_eq!(v.revision, revision);
        assert_eq!(v.materials_revision, materials_revision + 1);
        assert!(v.materials[BRICK].is_err());
        assert_eq!(material_problems(&v).len(), 1);

        // Mended: the Warning goes, and only the material problems were
        // replaced (the others stay where they were).
        BRICK_BROKEN.with(|b| b.set(false));
        ASSETS.with(|a| a.set(a.get() + 1));
        v.follow_assets();
        assert_eq!(v.materials_revision, materials_revision + 2);
        assert_eq!(v.materials[BRICK], Ok(brick_id()));
        assert!(v.output.as_ref().unwrap().problems.is_empty());

        // An output naming no material is left alone.
        with_body_material(None);
        v.build_now();
        let materials_revision = v.materials_revision;
        ASSETS.with(|a| a.set(a.get() + 1));
        v.follow_assets();
        assert_eq!(v.materials_revision, materials_revision);
    }
}
