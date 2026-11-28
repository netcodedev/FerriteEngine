//! Viewers: things scripts show in the editor's viewer workspace. A viewer
//! is a pure function from settings and a seed to plain data (mesh parts in
//! layers, 2D drawings, numbers, problems). The editor draws the data; the
//! script never touches the UI, the scene or the GPU.
//!
//! Only data crosses the boundary between the scripts library and the
//! editor: `&str`, `u64` and `PropertyValue` towards the script, `String`,
//! `Vec<Property>`, `ViewerOutput` and `ViewerCheck` back. A `ViewerEntry`
//! holds function pointers into the scripts library that registered it, so
//! the editor looks it up by name whenever it needs one and keeps none
//! across a reload (`script::generation`).

use serde::{de::DeserializeOwned, Serialize};

use crate::core::{
    diagnostics,
    entity::component::{Property, PropertyValue},
    model::generated::MeshPart,
};

/// A viewer. Registered for every line `impl Viewer for Name {` in a
/// scripts folder's top-level files and folders' `mod.rs`
/// (`ScriptRegistry::register_viewer`). `Name` must be a bare type name
/// that the file defines or re-exports (`pub use view::Name;`): the
/// generated code names it as `<module>::Name`.
pub trait Viewer: 'static {
    /// Name shown in the Viewers menu and used by tools. Unique.
    const NAME: &'static str;
    /// What the user sets, the seed aside. Kept by the editor as RON text.
    type Settings: Serialize + DeserializeOwned + Default;

    /// `settings` as rows of the parameter panel, in the order shown.
    /// Choices are `Property::choice` (text), not enums. Names are English.
    fn properties(settings: &Self::Settings) -> Vec<Property>;

    /// Set the row shown as `name`; false if there is none or the value
    /// does not fit. May change other settings too (a preset resetting a
    /// size); the editor reads `properties` again afterwards.
    fn set_property(settings: &mut Self::Settings, name: &str, value: PropertyValue) -> bool;

    /// Everything to show for `seed`. Pure: no scene, no GPU, any thread,
    /// the same output for the same arguments.
    fn build(settings: &Self::Settings, seed: u64) -> ViewerOutput;

    /// The verdict alone, for the sweep over many seeds: no meshes, no
    /// pages. Default: taken from `build`.
    fn check(settings: &Self::Settings, seed: u64) -> ViewerCheck {
        ViewerCheck::of(&Self::build(settings, seed))
    }
}

/// What a viewer shows. Lengths are metres. 3D space is right-handed with
/// +y up. The editor draws a floor grid at y = 0 and looks with an orbit
/// camera whose eye is
/// `target + distance * (sin yaw * cos pitch, sin pitch, cos yaw * cos pitch)`:
/// yaw 0 looks from +z towards -z, a positive yaw moves the eye towards
/// +x, a positive pitch looks down from above. It starts at yaw 35 and
/// pitch 25 degrees: something whose front faces +z shows its front and
/// its +x side.
#[derive(Default, Debug, Clone)]
pub struct ViewerOutput {
    /// The layers the user can switch, in the order listed (for a house:
    /// from the roof down). Names are unique.
    pub layers: Vec<ViewerLayer>,
    /// Triangle meshes. `name` is unique within the output.
    pub parts: Vec<ViewerPart>,
    pub lines: Vec<ViewerLines>,
    /// 2D drawings, one tab each. Names are unique; "3d" (in any case) is
    /// the 3D tab's name and not allowed.
    pub pages: Vec<ViewerPage>,
    /// Rows of the Numbers section, in order.
    pub stats: Vec<ViewerStat>,
    pub problems: Vec<ViewerProblem>,
    /// Longer plain text (a plan written out). Not drawn; tools read it.
    pub texts: Vec<ViewerText>,
    /// Box round everything, `[min, max]`: what Fit frames. `None`: the
    /// box round all parts' positions.
    pub bounds: Option<[[f32; 3]; 2]>,
}

#[derive(Debug, Clone)]
pub struct ViewerLayer {
    pub name: String,
    /// Shown until the user switches it. The user's switch is kept by
    /// layer name across builds and seeds.
    pub shown: bool,
}

#[derive(Debug, Clone)]
pub struct ViewerPart {
    /// The mesh's and its material's name in the editor's model.
    pub name: String,
    /// The layer (by name) it is drawn with. A name that is not in
    /// `layers` is always drawn.
    pub layer: String,
    /// Positions in metres, counter-clockwise triangles seen from where
    /// they face. Drawn single-sided (back faces are culled): what is seen
    /// from both sides has a triangle for each. Every index must lie
    /// within `positions` and every position be finite, or the editor
    /// leaves the part out and reports it.
    pub mesh: MeshPart,
    /// sRGB.
    pub colour: [u8; 3],
    /// 255: opaque. Less: see-through (glass), drawn after every opaque
    /// part, showing what lies behind it. Use few different values: the
    /// editor draws the parts of each value together.
    pub opacity: u8,
    /// A material asset to draw it with: its source path, project relative
    /// (`assets/materials/brick.material.ron`). `None`, or a path that is
    /// not a material asset (or cannot be read): `colour` alone, and the
    /// editor adds a Warning with code "material". The mesh's UVs are in
    /// metres, so a material's texture repeats as its own UV scale says.
    /// The editor draws a material saved again at once (docs/viewers.md).
    pub material: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ViewerLines {
    pub layer: String,
    pub colour: [u8; 3],
    /// Drawn over the meshes (no depth test).
    pub on_top: bool,
    /// `[from, to]` in the parts' space.
    pub segments: Vec<[[f32; 3]; 2]>,
}

/// A 2D drawing in metres: x to the right, y down the screen. Drawn in
/// this order: rects in the order listed (a later one covers an earlier
/// one), then lines, then labels.
#[derive(Default, Debug, Clone)]
pub struct ViewerPage {
    pub name: String,
    /// The rectangle Fit shows.
    pub min: [f32; 2],
    pub max: [f32; 2],
    pub rects: Vec<PageRect>,
    pub lines: Vec<PageLine>,
    pub labels: Vec<PageLabel>,
}

#[derive(Debug, Clone)]
pub struct PageRect {
    pub min: [f32; 2],
    pub max: [f32; 2],
    /// sRGB and opacity.
    pub colour: [u8; 4],
}

#[derive(Debug, Clone)]
pub struct PageLine {
    pub from: [f32; 2],
    pub to: [f32; 2],
    pub colour: [u8; 3],
    /// Pixels: 1, 2 or 3.
    pub width: u8,
}

#[derive(Debug, Clone)]
pub struct PageLabel {
    /// Its centre.
    pub at: [f32; 2],
    /// One line.
    pub text: String,
    pub colour: [u8; 3],
    /// In the editor's small font. A label wider on screen than `fits`
    /// metres is hidden (0: always shown).
    pub small: bool,
    pub fits: f32,
}

#[derive(Debug, Clone)]
pub struct ViewerStat {
    pub name: String,
    /// As shown ("21 us", "StairToStreet").
    pub text: String,
    /// Its value, if it is a number: the sweep keeps min, mean and max.
    pub number: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProblemLevel {
    /// The thing shown is wrong. A seed with an Error fails the sweep.
    Error,
    Warning,
    Note,
}

#[derive(Debug, Clone)]
pub struct ViewerProblem {
    pub level: ProblemLevel,
    /// A short stable key ("door_edge"): the sweep counts problems by it.
    pub code: String,
    /// One line for the user.
    pub text: String,
    /// Where it is: the page (index into `pages`) with a point on it, and
    /// a point in 3D. The editor marks both.
    pub page: Option<(usize, [f32; 2])>,
    pub point: Option<[f32; 3]>,
}

#[derive(Debug, Clone)]
pub struct ViewerText {
    pub name: String,
    pub text: String,
}

/// What the sweep keeps of one seed.
#[derive(Default, Debug, Clone)]
pub struct ViewerCheck {
    /// Level and code of every problem found.
    pub problems: Vec<(ProblemLevel, String)>,
    /// The first Error's text, shown beside the failing seed.
    pub first_error: Option<String>,
    /// Counted per value ("archetype" = "ThroughHall").
    pub tags: Vec<(String, String)>,
    /// Kept as min, mean and max ("plan us" = 21.0).
    pub numbers: Vec<(String, f64)>,
}

impl ViewerCheck {
    /// Whether the seed fails: any problem is an Error.
    pub fn failed(&self) -> bool {
        self.problems.iter().any(|(level, _)| *level == ProblemLevel::Error)
    }

    /// From a full output: its problems, its stats with a number as
    /// `numbers`, no tags.
    pub fn of(output: &ViewerOutput) -> Self {
        Self {
            problems: output
                .problems
                .iter()
                .map(|p| (p.level, p.code.clone()))
                .collect(),
            first_error: output
                .problems
                .iter()
                .find(|p| p.level == ProblemLevel::Error)
                .map(|p| p.text.clone()),
            tags: Vec::new(),
            numbers: output
                .stats
                .iter()
                .filter_map(|s| Some((s.name.clone(), s.number?)))
                .collect(),
        }
    }
}

/// The code of the problem a panicking script is reported with.
pub const PANIC_CODE: &str = "panic";

/// A registered viewer: its functions, over settings as RON text.
#[derive(Clone)]
pub struct ViewerEntry {
    pub name: &'static str,
    defaults: fn() -> String,
    accepts: fn(&str) -> bool,
    properties: fn(&str) -> Vec<Property>,
    set_property: fn(&str, &str, PropertyValue) -> Option<String>,
    build: fn(&str, u64) -> ViewerOutput,
    check: fn(&str, u64) -> ViewerCheck,
}

/// `text` as `V`'s settings: "" and "()" are the defaults; `None` when it
/// does not parse.
fn parse<V: Viewer>(text: &str) -> Option<V::Settings> {
    if matches!(text.trim(), "" | "()") {
        return Some(V::Settings::default());
    }
    ron::from_str(text).ok()
}

/// `text` as `V`'s settings, the defaults where it does not parse.
fn settings<V: Viewer>(text: &str) -> V::Settings {
    parse::<V>(text).unwrap_or_default()
}

impl ViewerEntry {
    pub fn of<V: Viewer>() -> Self {
        fn defaults<V: Viewer>() -> String {
            ron::to_string(&V::Settings::default()).unwrap_or_default()
        }
        fn accepts<V: Viewer>(text: &str) -> bool {
            parse::<V>(text).is_some()
        }
        fn properties<V: Viewer>(text: &str) -> Vec<Property> {
            V::properties(&settings::<V>(text))
        }
        fn set_property<V: Viewer>(text: &str, name: &str, value: PropertyValue) -> Option<String> {
            let mut typed = settings::<V>(text);
            if !V::set_property(&mut typed, name, value) {
                return None;
            }
            ron::to_string(&typed).ok()
        }
        fn build<V: Viewer>(text: &str, seed: u64) -> ViewerOutput {
            V::build(&settings::<V>(text), seed)
        }
        fn check<V: Viewer>(text: &str, seed: u64) -> ViewerCheck {
            V::check(&settings::<V>(text), seed)
        }
        Self {
            name: V::NAME,
            defaults: defaults::<V>,
            accepts: accepts::<V>,
            properties: properties::<V>,
            set_property: set_property::<V>,
            build: build::<V>,
            check: check::<V>,
        }
    }

    /// Its default settings as RON text.
    pub fn defaults(&self) -> String {
        (self.defaults)()
    }

    /// Whether `settings` reads as its settings: "" and "()" do (the
    /// defaults, as `ScriptData::is_unit`), and so does text that parses
    /// as `V::Settings`. Anything else does not (after a reload that
    /// changed a field's type) and is treated as the defaults by the
    /// other functions.
    pub fn accepts(&self, settings: &str) -> bool {
        (self.accepts)(settings)
    }

    /// Its rows for `settings`; none when the script panicked (the editor
    /// asks for them every frame, so a panic must not reach it).
    pub fn properties(&self, settings: &str) -> Vec<Property> {
        self.try_properties(settings).unwrap_or_default()
    }

    /// Its rows for `settings`, or the panic's message and source line.
    pub fn try_properties(&self, settings: &str) -> Result<Vec<Property>, String> {
        diagnostics::quiet_panics(|| (self.properties)(settings))
    }

    /// The settings with the row `name` set; `None` if the viewer refused
    /// or panicked.
    pub fn set_property(&self, settings: &str, name: &str, value: PropertyValue) -> Option<String> {
        diagnostics::quiet_panics(|| (self.set_property)(settings, name, value)).ok().flatten()
    }

    /// A panic in the script comes back as an output with one Error
    /// problem (code "panic", its text the panic's message and source
    /// line) and nothing else.
    pub fn build(&self, settings: &str, seed: u64) -> ViewerOutput {
        diagnostics::quiet_panics(|| (self.build)(settings, seed)).unwrap_or_else(|text| ViewerOutput {
            problems: vec![ViewerProblem {
                level: ProblemLevel::Error,
                code: PANIC_CODE.to_string(),
                text,
                page: None,
                point: None,
            }],
            ..Default::default()
        })
    }

    /// A panic comes back as a check with one Error (code "panic") and
    /// the same text as `first_error`.
    pub fn check(&self, settings: &str, seed: u64) -> ViewerCheck {
        diagnostics::quiet_panics(|| (self.check)(settings, seed)).unwrap_or_else(|text| ViewerCheck {
            problems: vec![(ProblemLevel::Error, PANIC_CODE.to_string())],
            first_error: Some(text),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    /// A box whose size the user sets; it panics when told to.
    #[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
    #[serde(default)]
    struct BoxSettings {
        size: f32,
        label: String,
        explode: bool,
    }

    struct BoxViewer;

    impl Viewer for BoxViewer {
        const NAME: &'static str = "Box";
        type Settings = BoxSettings;

        fn properties(settings: &BoxSettings) -> Vec<Property> {
            if settings.label == "broken" {
                panic!("no rows for a broken box");
            }
            vec![
                Property::ranged("size", settings.size, 0.0, 10.0),
                Property::text("label", settings.label.clone()),
                Property::bool("explode", settings.explode),
            ]
        }

        fn set_property(settings: &mut BoxSettings, name: &str, value: PropertyValue) -> bool {
            match (name, value) {
                ("size", PropertyValue::Float(v)) if (0.0..=10.0).contains(&v) => settings.size = v,
                ("label", PropertyValue::Text(v)) if v == "panic" => panic!("label refused loudly"),
                ("label", PropertyValue::Text(v)) => settings.label = v,
                ("explode", PropertyValue::Bool(v)) => settings.explode = v,
                _ => return false,
            }
            true
        }

        fn build(settings: &BoxSettings, seed: u64) -> ViewerOutput {
            if settings.explode {
                panic!("the box blew up at seed {seed}");
            }
            let mut problems = Vec::new();
            if seed % 2 == 1 {
                problems.push(ViewerProblem {
                    level: ProblemLevel::Warning,
                    code: "odd".into(),
                    text: "an odd seed".into(),
                    page: None,
                    point: None,
                });
            }
            ViewerOutput {
                stats: vec![
                    ViewerStat { name: "size".into(), text: format!("{} m", settings.size), number: Some(settings.size as f64) },
                    ViewerStat { name: "label".into(), text: settings.label.clone(), number: None },
                ],
                problems,
                ..Default::default()
            }
        }
    }

    fn value(properties: &[Property], name: &str) -> PropertyValue {
        properties.iter().find(|p| p.name == name).unwrap().value.clone()
    }

    #[test]
    fn the_defaults_give_the_properties_and_a_set_value_is_built_with() {
        let entry = ViewerEntry::of::<BoxViewer>();
        assert_eq!(entry.name, "Box");
        let defaults = entry.defaults();
        let properties = entry.properties(&defaults);
        assert_eq!(value(&properties, "size"), PropertyValue::Float(0.0));
        assert_eq!(value(&properties, "label"), PropertyValue::Text(String::new()));

        let set = entry.set_property(&defaults, "size", PropertyValue::Float(2.5)).unwrap();
        let set = entry.set_property(&set, "label", PropertyValue::Text("a \"big\" one".into())).unwrap();
        assert!(entry.accepts(&set));
        assert_eq!(value(&entry.properties(&set), "size"), PropertyValue::Float(2.5));
        let output = entry.build(&set, 4);
        assert_eq!(output.stats[0].number, Some(2.5));
        assert_eq!(output.stats[1].text, "a \"big\" one");
        // Refused: an unknown row, a value that does not fit.
        assert_eq!(entry.set_property(&set, "colour", PropertyValue::Float(1.0)), None);
        assert_eq!(entry.set_property(&set, "size", PropertyValue::Float(11.0)), None);
        assert_eq!(entry.set_property(&set, "size", PropertyValue::Text("x".into())), None);
    }

    #[test]
    fn settings_that_do_not_parse_are_not_accepted_and_build_as_the_defaults() {
        let entry = ViewerEntry::of::<BoxViewer>();
        assert!(entry.accepts(""));
        assert!(entry.accepts("()"));
        assert!(entry.accepts(" () "));
        // A field whose type changed.
        let changed = "(size: \"big\")";
        assert!(!entry.accepts(changed));
        assert_eq!(entry.build(changed, 0).stats[0].number, Some(0.0));
        assert_eq!(value(&entry.properties(changed), "size"), PropertyValue::Float(0.0));
        // Garbled.
        assert!(!entry.accepts("(size: 2.0"));
        assert_eq!(entry.build("(size: 2.0", 0).stats[0].number, Some(0.0));
        // A field the settings no longer have is dropped (serde ignores it).
        let removed = "(size: 3.0, colour: 2)";
        assert!(entry.accepts(removed));
        assert_eq!(entry.build(removed, 0).stats[0].number, Some(3.0));
        // A field missing keeps its default (`#[serde(default)]`).
        assert!(entry.accepts("(label: \"x\")"));
    }

    #[test]
    fn a_panicking_build_is_one_error_with_its_message_and_line() {
        let entry = ViewerEntry::of::<BoxViewer>();
        let settings = entry.set_property("", "explode", PropertyValue::Bool(true)).unwrap();
        let output = entry.build(&settings, 7);
        assert_eq!(output.problems.len(), 1);
        let problem = &output.problems[0];
        assert_eq!((problem.level, problem.code.as_str()), (ProblemLevel::Error, "panic"));
        assert!(problem.text.contains("the box blew up at seed 7"), "{}", problem.text);
        assert!(problem.text.contains("viewer.rs:"), "{}", problem.text);
        assert!(output.stats.is_empty() && output.parts.is_empty() && output.pages.is_empty());

        // The check (here taken from `build`) the same.
        let check = entry.check(&settings, 7);
        assert_eq!(check.problems, [(ProblemLevel::Error, "panic".to_string())]);
        assert_eq!(check.first_error.as_deref(), Some(problem.text.as_str()));
        assert!(check.failed());
    }

    #[test]
    fn panicking_rows_and_setters_are_caught() {
        let entry = ViewerEntry::of::<BoxViewer>();
        let broken = entry.set_property("", "label", PropertyValue::Text("broken".into())).unwrap();
        assert!(entry.properties(&broken).is_empty());
        let error = entry.try_properties(&broken).err().unwrap();
        assert!(error.contains("no rows for a broken box"), "{error}");
        assert!(entry.try_properties("").is_ok());
        assert_eq!(entry.set_property("", "label", PropertyValue::Text("panic".into())), None);
    }

    #[test]
    fn a_check_fails_exactly_when_the_output_has_an_error_and_takes_numbers_from_stats() {
        let entry = ViewerEntry::of::<BoxViewer>();
        let settings = entry.set_property("", "size", PropertyValue::Float(4.0)).unwrap();
        // A warning does not fail.
        let check = entry.check(&settings, 1);
        assert_eq!(check.problems, [(ProblemLevel::Warning, "odd".to_string())]);
        assert!(!check.failed());
        assert_eq!(check.first_error, None);
        assert_eq!(check.numbers, [("size".to_string(), 4.0)]);
        assert!(check.tags.is_empty());

        let error = |code: &str, text: &str| ViewerProblem {
            level: ProblemLevel::Error,
            code: code.into(),
            text: text.into(),
            page: None,
            point: None,
        };
        let mut output = entry.build(&settings, 1);
        output.problems.push(error("door_edge", "the first"));
        output.problems.push(error("door_edge", "the second"));
        let check = ViewerCheck::of(&output);
        assert!(check.failed());
        assert_eq!(check.first_error.as_deref(), Some("the first"));
        assert_eq!(check.problems.len(), 3);
        assert!(!ViewerCheck::of(&ViewerOutput::default()).failed());
    }
}
