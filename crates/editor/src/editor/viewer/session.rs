//! What the user was looking at in the viewer, kept per machine in
//! `<project>/.ferrite-cache/editor/viewer.ron`: the seed, the tab, the
//! layer switches, which problems are marked and the 3D camera.
//!
//! None of this goes into the project file: that file is tracked in git and
//! compared every 2 s, and a seed step or a camera drag must not rewrite
//! it. The project file keeps only which viewer was open and each viewer's
//! settings (`project_settings::ViewerSaved`). The cache folder is ignored
//! by git; when it is deleted, the viewer starts at seed 0 with the camera
//! fitted.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use ferrite::serde::{Deserialize, Serialize};

use super::{Orbit, ProblemMarks, Tab, ViewerState, TAB_3D};

/// Below the project folder.
const FILE: &str = ".ferrite-cache/editor/viewer.ron";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(crate = "ferrite::serde", default)]
pub struct Session {
    /// Decimal: a `u64` does not survive every text format as a number.
    pub seed: String,
    /// "3d" or a page's name.
    pub tab: String,
    /// The user's layer switches, per viewer name, by layer name.
    pub layers: BTreeMap<String, BTreeMap<String, bool>>,
    /// Which problems get crosses: "all", "warnings" or "off".
    pub problem_marks: String,
    /// Yaw, pitch, distance and target of the 3D camera.
    pub orbit: [f32; 6],
}

impl Default for Session {
    fn default() -> Self {
        Self {
            seed: "0".into(),
            tab: TAB_3D.into(),
            layers: BTreeMap::new(),
            problem_marks: ProblemMarks::All.name().into(),
            orbit: orbit_array(Orbit::start()),
        }
    }
}

fn orbit_array(o: Orbit) -> [f32; 6] {
    [o.yaw_deg, o.pitch_deg, o.distance, o.target[0], o.target[1], o.target[2]]
}

fn array_orbit(a: [f32; 6]) -> Orbit {
    Orbit { yaw_deg: a[0], pitch_deg: a[1], distance: a[2], target: [a[3], a[4], a[5]] }.sanitized()
}

impl Session {
    /// What `viewer` shows now. The orbit is sanitised: a value that is not
    /// finite would compare unequal to itself and be written every time.
    pub fn capture(viewer: &ViewerState) -> Self {
        Self {
            seed: viewer.seed.to_string(),
            tab: viewer.tab.name().to_string(),
            layers: viewer.layers.clone(),
            problem_marks: viewer.problem_marks.name().into(),
            orbit: orbit_array(viewer.orbit.sanitized()),
        }
    }

    /// Show this in `viewer`. Nothing is built; the camera is kept by the
    /// first build instead of being fitted.
    pub fn apply(&self, viewer: &mut ViewerState) {
        if let Ok(seed) = self.seed.trim().parse() {
            viewer.seed = seed;
        }
        viewer.tab = if self.tab.is_empty() || self.tab.eq_ignore_ascii_case(TAB_3D) {
            Tab::View3d
        } else {
            Tab::Page(self.tab.clone())
        };
        viewer.layers = self.layers.clone();
        viewer.problem_marks = ProblemMarks::from_name(&self.problem_marks).unwrap_or_default();
        viewer.restore_orbit(array_orbit(self.orbit));
    }

    /// The file of the project in `project_dir`.
    pub fn path(project_dir: &Path) -> PathBuf {
        project_dir.join(FILE)
    }

    /// The session kept for the project in `project_dir`; `None` when
    /// there is none or it cannot be read. Then nothing is applied, and the
    /// first build fits the camera instead of keeping a camera that was
    /// never the user's.
    pub fn load(project_dir: &Path) -> Option<Self> {
        Self::from_text(&std::fs::read_to_string(Self::path(project_dir)).ok()?)
    }

    /// `text` as a session; `None` when it does not read as one.
    pub fn from_text(text: &str) -> Option<Self> {
        ferrite::ron::from_str(text).ok()
    }

    pub fn to_text(&self) -> String {
        ferrite::ron::ser::to_string_pretty(self, ferrite::ron::ser::PrettyConfig::default()).unwrap_or_default()
    }

    /// Keep this for the project in `project_dir`.
    pub fn save(&self, project_dir: &Path) -> Result<(), String> {
        let path = Self::path(project_dir);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::write(&path, self.to_text()).map_err(|e| format!("{}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::source;
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferrite-viewer-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn seed_tab_layers_and_orbit_survive_writing_and_reading() {
        let mut v = ViewerState::new(source());
        v.seed = u64::MAX - 3;
        v.tab = Tab::Page("Storey 1".into());
        v.layers.entry("Houses".into()).or_default().insert("Roof".into(), false);
        v.problem_marks = ProblemMarks::Warnings;
        v.orbit = Orbit { yaw_deg: -20.0, pitch_deg: 60.0, distance: 0.5, target: [1.0, 2.5, -3.0] };
        let dir = scratch("roundtrip");
        Session::capture(&v).save(&dir).unwrap();
        assert!(dir.join(".ferrite-cache/editor/viewer.ron").exists());
        let loaded = Session::load(&dir).unwrap();
        assert_eq!(loaded, Session::capture(&v));
        let mut w = ViewerState::new(source());
        loaded.apply(&mut w);
        assert_eq!(w.seed, u64::MAX - 3);
        assert_eq!(w.tab, Tab::Page("Storey 1".into()));
        assert_eq!(w.layers, v.layers);
        assert_eq!(w.problem_marks, ProblemMarks::Warnings);
        assert_eq!(w.orbit, v.orbit);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_orbit_that_is_not_finite_is_sanitised_when_captured_and_applied() {
        let mut v = ViewerState::new(source());
        v.orbit.distance = f32::NAN;
        let captured = Session::capture(&v);
        assert_eq!(captured.orbit[2], Orbit::start().distance);
        // Equal to itself, so it is not written again and again.
        assert_eq!(captured, Session::capture(&v));
        let broken = Session { orbit: [f32::INFINITY, 120.0, 0.0, f32::NAN, 0.0, 0.0], ..Session::default() };
        let mut w = ViewerState::new(source());
        broken.apply(&mut w);
        assert_eq!(w.orbit, Orbit { yaw_deg: 35.0, pitch_deg: 89.0, distance: 0.3, target: [0.0; 3] });
    }

    #[test]
    fn a_broken_or_missing_file_gives_none() {
        assert_eq!(Session::from_text("(seed: 12, tab: ["), None);
        assert_eq!(Session::from_text("(seed: \"12\")").unwrap().seed, "12");
        assert_eq!(Session::load(&scratch("missing")), None);
        let dir = scratch("broken");
        std::fs::create_dir_all(dir.join(".ferrite-cache/editor")).unwrap();
        std::fs::write(Session::path(&dir), "not ron at all {").unwrap();
        assert_eq!(Session::load(&dir), None);
        // A seed that is not a number keeps the viewer's.
        let mut v = ViewerState::new(source());
        v.seed = 7;
        Session { seed: "x".into(), ..Session::default() }.apply(&mut v);
        assert_eq!(v.seed, 7);
        // An older file without problem marks, or an unknown name: all.
        assert_eq!(Session::from_text("(seed: \"12\")").unwrap().problem_marks, "all");
        v.problem_marks = ProblemMarks::Off;
        Session { problem_marks: "some".into(), ..Session::default() }.apply(&mut v);
        assert_eq!(v.problem_marks, ProblemMarks::All);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_session_file_the_first_viewer_opened_is_fitted() {
        // As the editor starts: load, apply only what was read, open.
        let dir = scratch("first-start");
        let mut v = ViewerState::new(source());
        if let Some(session) = Session::load(&dir) {
            session.apply(&mut v);
        }
        v.open("Boxes");
        // A 1 m cube: 3.2 times its radius, not the start's 10 m.
        assert!((v.orbit.distance - 3.2 * 3f32.sqrt() * 0.5).abs() < 1e-4, "{:?}", v.orbit);
    }

    #[test]
    fn a_restored_camera_is_kept_by_the_first_build() {
        let mut v = ViewerState::new(source());
        let orbit = Orbit { yaw_deg: 10.0, pitch_deg: 5.0, distance: 42.0, target: [3.0, 0.0, 1.0] };
        Session { orbit: orbit_array(orbit), ..Session::default() }.apply(&mut v);
        v.open("Boxes");
        assert_eq!(v.orbit, orbit);
        // Later builds fit as usual: seed 2 is three times the size.
        v.step_seed(super::super::SeedStep::To(2));
        v.build_now();
        assert_ne!(v.orbit.distance, 42.0);
    }
}
